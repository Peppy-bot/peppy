//! The part of the fleet listing of `robot_leases:v1` that the record of the
//! launch gives ([`launch_listing`]): each robot of the launch this daemon
//! coordinates with its kind, its clock, its robot commander, its instances
//! and its contracts; the contracts of each option and feature that a
//! `robot_membership` scope of the launch names, with their pinned documents
//! as the nodes of the stack hold them; and each node with the endpoints it
//! serves and the manifest and the commit that each machine runs.
//!
//! The daemon reads it each time it writes the record of the launch, and
//! gives it to the book of the fleet, which adds the halt, the leases and
//! the software of each robot ([`crate::services::fleet::FleetBook::listing`]).
//! So a listing costs no trial join and no read of the stack, and each change
//! of the fleet carries the listing after it.

use super::state::ActiveLaunch;
use config::runtime::ClockBinding;
use daemon_config::consts::peppy_build;
use daemon_config::daemon_interface::robot_leases::{
    ContractPin, FleetDocument, FleetFeature, FleetInstance, FleetListing, FleetNode, FleetOption,
    FleetRobot, NodeEndpoint, NodeInstance, NodeMachine, RobotContract, RobotKind, SoftwareState,
};
use daemon_config::daemon_interface::{DaemonInterface, DaemonScope, ScopedOption, TargetScope};
use daemon_config::launcher::Deployment;
use daemon_config::repository::{DeploymentRoot, PinKind};
use node_stack::NodeStack;
use std::collections::{BTreeMap, BTreeSet};

/// The release tag of this peppy, or `unknown` for a build that is no
/// release: a dev build, a release candidate, a build with no tag.
pub(crate) fn release_version() -> String {
    match peppy_build() {
        core_node_api::encoding::PeppyBuild::Release(version) => version,
        core_node_api::encoding::PeppyBuild::Unreleased => "unknown".to_owned(),
    }
}

/// The part of the fleet listing that `active`, the record of the launch,
/// gives, with the documents that the nodes of `node_stack` hold: the
/// launcher, the robots, the options, the documents and the nodes.
pub(crate) fn launch_listing(active: &ActiveLaunch, node_stack: &NodeStack) -> FleetListing {
    let options = scoped_options(active);
    FleetListing {
        launcher: active.launcher.clone(),
        robots: active
            .copies
            .values()
            .map(|copy| robot_entry(active, copy))
            .collect(),
        documents: documents_of(&options, node_stack),
        options,
        nodes: nodes_of(active),
        ..FleetListing::default()
    }
}

/// One robot of the listing, its software state for the book to read.
fn robot_entry(active: &ActiveLaunch, copy: &super::state::StackCopy) -> FleetRobot {
    let record = &copy.record;
    let mut listed = Vec::new();
    let mut contracts: BTreeMap<ContractPin, Vec<String>> = BTreeMap::new();
    let mut clocks: BTreeSet<String> = BTreeSet::new();
    let mut every_simulated = true;
    for owned in &record.instances {
        let id = owned.instance_id.as_str();
        let machine = active.placements.of(id).to_owned();
        let planned = active.planned.iter().find(|planned| {
            planned
                .deployment
                .instances
                .iter()
                .any(|i| i.instance_id.as_str() == id)
        });
        let (node, node_tag) =
            planned.map_or_default(|planned| (planned.node_name.clone(), planned.node_tag.clone()));
        if let Some(planned) = planned {
            for pin in implemented_contracts(planned) {
                contracts
                    .entry(pin)
                    .or_default()
                    .push(owned.in_copy.as_str().to_owned());
            }
        }
        match active.resolved_clocks.of(id) {
            ClockBinding::Wall => {
                every_simulated = false;
                clocks.insert("wall".to_owned());
            }
            binding @ ClockBinding::Sim { .. } => {
                if let Some(domain) = binding.domain() {
                    clocks.insert(domain.to_string());
                }
            }
        }
        listed.push(FleetInstance {
            name: owned.in_copy.as_str().to_owned(),
            instance: id.to_owned(),
            core_node: machine,
            node,
            node_tag,
        });
    }
    let clock = if clocks.len() == 1 {
        clocks.into_iter().next().unwrap_or_default()
    } else if clocks.contains("wall") {
        "wall".to_owned()
    } else {
        clocks.into_iter().collect::<Vec<_>>().join(",")
    };
    let robot_commander = active
        .prepared
        .robot_commander_axis_of(&record.option)
        .and_then(|axis| {
            record
                .selection
                .entries
                .iter()
                .find(|entry| entry.axis == axis)
                .and_then(|entry| entry.option.clone())
        })
        .filter(|option| option != "none")
        .unwrap_or_default();
    FleetRobot {
        name: record.name.as_str().to_owned(),
        option: record.option.clone(),
        core_node: copy.core_node.as_str().to_owned(),
        kind: if every_simulated && !record.instances.is_empty() {
            RobotKind::Simulated
        } else {
            RobotKind::Physical
        },
        clock,
        software: SoftwareState::Stopped,
        robot_commander,
        instances: listed,
        contracts: contracts
            .into_iter()
            .map(|(pin, instances)| RobotContract {
                name: pin.name,
                tag: pin.tag,
                sha256: pin.sha256,
                instances,
            })
            .collect(),
    }
}

/// The contracts that the node of `planned` implements, each with the
/// sha256 of the document the launch pinned for it.
fn implemented_contracts(planned: &super::launch::PlannedDeployment) -> BTreeSet<ContractPin> {
    planned
        .config
        .manifest
        .implements
        .iter()
        .map(|entry| {
            let sha256 = planned
                .closure_pins
                .iter()
                .find(|pin| {
                    pin.kind == PinKind::Contract
                        && pin.name.as_str() == entry.name.as_str()
                        && pin.tag.as_str() == entry.tag
                })
                .map(|pin| pin.sha256.to_string())
                .or_else(|| entry.sha256.clone())
                .unwrap_or_default();
            ContractPin {
                name: entry.name.as_str().to_owned(),
                tag: entry.tag.clone(),
                sha256,
            }
        })
        .collect()
}

/// The options of every `robot_membership` scope that the launch gives, each
/// once, in the order the scopes list them.
pub(crate) fn scopes_of_launch(active: &ActiveLaunch) -> Vec<ScopedOption> {
    let mut options: Vec<ScopedOption> = Vec::new();
    for planned in &active.planned {
        for (target, interface) in &planned.targets.daemon {
            if *interface != DaemonInterface::RobotMembership {
                continue;
            }
            for instance in &planned.deployment.instances {
                let Some(value) = instance.daemon_scopes.get(target) else {
                    continue;
                };
                let Ok(TargetScope::Scoped(DaemonScope::RobotMembership(scope))) =
                    interface.parse_target_scope(value)
                else {
                    continue;
                };
                for option in scope.options() {
                    if !options.iter().any(|held| held.option() == option.option()) {
                        options.push(option.clone());
                    }
                }
            }
        }
    }
    options
}

/// The contracts and the kind of each option of a `robot_membership` scope of
/// the launch, with the contracts that each of its features adds.
fn scoped_options(active: &ActiveLaunch) -> Vec<FleetOption> {
    let Ok(trials) = active.prepared.trial_stack(&active.selection) else {
        return Vec::new();
    };
    scopes_of_launch(active)
        .iter()
        .filter_map(|entry| {
            let base = trials.join(entry.option(), &[]).ok()?;
            let base_contracts = contracts_of_deployments(active, &base.deployments);
            let every_feature: Vec<_> = entry
                .features()
                .iter()
                .map(|feature| feature.word(None))
                .collect();
            let kind = trials
                .join(entry.option(), &every_feature)
                .map_or(RobotKind::Physical, |trial| {
                    kind_of_deployments(&trial.deployments)
                });
            let features = entry
                .features()
                .iter()
                .map(|feature| {
                    let with = trials
                        .join(entry.option(), &[feature.word(None)])
                        .map_or_default(|trial| {
                            contracts_of_deployments(active, &trial.deployments)
                        });
                    FleetFeature {
                        feature: feature.feature().as_str().to_owned(),
                        contracts: with.difference(&base_contracts).cloned().collect(),
                    }
                })
                .collect();
            Some(FleetOption {
                option: entry.option().as_str().to_owned(),
                kind,
                contracts: base_contracts.into_iter().collect(),
                features,
            })
        })
        .collect()
}

/// Simulated when every instance of `deployments` reads the clock of a
/// simulation: a clock that names a domain, not wall time.
pub(crate) fn kind_of_deployments(deployments: &[Deployment]) -> RobotKind {
    let mut instances = deployments
        .iter()
        .flat_map(|deployment| &deployment.instances)
        .peekable();
    if instances.peek().is_none() {
        return RobotKind::Physical;
    }
    let every_simulated = instances.all(|instance| {
        instance
            .framework
            .clock
            .as_ref()
            .is_some_and(|clock| clock.as_str() != daemon_config::launcher::WALL_CLOCK)
    });
    if every_simulated {
        RobotKind::Simulated
    } else {
        RobotKind::Physical
    }
}

/// The contracts that the nodes of `deployments` implement, with the sha256
/// of the documents that the launch resolved for them.
fn contracts_of_deployments(
    active: &ActiveLaunch,
    deployments: &[Deployment],
) -> BTreeSet<ContractPin> {
    deployments
        .iter()
        .filter_map(|deployment| {
            active
                .resolved
                .iter()
                .find(|planned| planned.deployment.source == deployment.source)
        })
        .flat_map(implemented_contracts)
        .collect()
}

/// The pinned document of each contract that `options` names, as an entity
/// of the stack keeps it.
fn documents_of(options: &[FleetOption], node_stack: &NodeStack) -> Vec<FleetDocument> {
    let wanted: BTreeSet<&ContractPin> = options
        .iter()
        .flat_map(|option| {
            option.contracts.iter().chain(
                option
                    .features
                    .iter()
                    .flat_map(|feature| &feature.contracts),
            )
        })
        .collect();
    wanted
        .into_iter()
        .filter_map(|pin| {
            pinned_document(node_stack, &pin.name, &pin.tag, &pin.sha256).map(|document| {
                FleetDocument {
                    name: pin.name.clone(),
                    tag: pin.tag.clone(),
                    sha256: pin.sha256.clone(),
                    document,
                }
            })
        })
        .collect()
}

/// The content of the contract document `name:tag` pinned at `sha256`, as
/// an entity of the stack keeps it.
pub(crate) fn pinned_document(
    node_stack: &NodeStack,
    name: &str,
    tag: &str,
    sha256: &str,
) -> Option<String> {
    node_stack.snapshot().iter().find_map(|entity| {
        let entity = entity.read();
        entity
            .documents()
            .iter()
            .find(|document| {
                document.pin.kind == PinKind::Contract
                    && document.pin.name.as_str() == name
                    && document.pin.tag.as_str() == tag
                    && document.pin.sha256 == sha256
            })
            .map(|document| document.content.clone())
    })
}

/// Each node of the launch, with the endpoints that each of its instances
/// serves, the manifest and the commit that each machine runs, and its
/// instances.
fn nodes_of(active: &ActiveLaunch) -> Vec<FleetNode> {
    active
        .planned
        .iter()
        .map(|planned| {
            let commit = match &planned.root {
                DeploymentRoot::Node(pin) => {
                    pin.origin.commit().map_or_default(ToString::to_string)
                }
                DeploymentRoot::Exposures(_) => String::new(),
            };
            let instances: Vec<NodeInstance> = planned
                .deployment
                .instances
                .iter()
                .map(|instance| {
                    let id = instance.instance_id.as_str();
                    NodeInstance {
                        instance: id.to_owned(),
                        core_node: active.placements.of(id).to_owned(),
                        robot: active
                            .robot_of(id)
                            .map_or_default(|copy| copy.as_str().to_owned()),
                    }
                })
                .collect();
            let machines: BTreeSet<&str> = instances
                .iter()
                .map(|instance| instance.core_node.as_str())
                .collect();
            FleetNode {
                name: planned.node_name.clone(),
                tag: planned.node_tag.clone(),
                endpoints: planned
                    .config
                    .manifest
                    .implements
                    .iter()
                    .filter(|slot| !slot.has_members())
                    .map(|slot| NodeEndpoint {
                        slot: slot.link_id.to_string(),
                        contract: slot.name.to_string(),
                        contract_tag: slot.tag.clone(),
                    })
                    .collect(),
                machines: machines
                    .into_iter()
                    .map(|machine| NodeMachine {
                        core_node: machine.to_owned(),
                        manifest_sha256: planned.config_sha256.clone(),
                        commit: commit.clone(),
                    })
                    .collect(),
                instances,
            }
        })
        .collect()
}
