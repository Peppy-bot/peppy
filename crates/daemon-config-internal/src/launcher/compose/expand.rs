//! Expanding one unit of a launch, the stack or one copy: its deployments
//! collected and merged by source, its adjustments planned and applied in
//! order, and the report of what they did.

use super::super::composition::OriginatedAdjustment;
use super::super::launch_variables::{VariableGivenTwoValues, VariablesGivenTwoValues};
use super::super::types::{
    ClockDeclaration, CoreNodeLink, Deployment, DeploymentInstance, LauncherFramework, LinkTargets,
    LinkValue, Selection, WALL_CLOCK,
};
use super::constraints::{guard_holds, render_guard};
use super::error::{ClockDomainConflict, CompositionError};
use super::load::LoadedFragment;
use super::report::{AppliedAdjustment, AppliedChange, SkipReason, SkippedAdjustment};
use super::select::UnitSelection;
use config::runtime::{LinkTarget, Name};
use std::collections::{BTreeMap, HashMap};

/// One deployment with the label of the document it came from.
#[derive(Clone)]
pub(super) struct OriginatedDeployment<'a> {
    pub deployment: &'a Deployment,
    pub origin: String,
}

/// What one unit expands: the deployments already in its scope, the
/// fragments the selection pulled in, and the launcher's adjustments that
/// speak about it.
pub(super) struct Unit<'a> {
    /// Deployments in scope before any fragment: the launcher's own for the
    /// stack, the composed stack's for a copy.
    pub base: Vec<OriginatedDeployment<'a>>,
    pub fragments: Vec<&'a LoadedFragment>,
    /// The launcher's adjustments reaching this unit, in the order the
    /// launcher applies them.
    pub launcher_adjustments: Vec<OriginatedAdjustment<'a>>,
    /// A copy's own adjustments; they run after the launcher's.
    pub copy_adjustments: Vec<OriginatedAdjustment<'a>>,
    pub selection: UnitSelection,
}

/// One unit expanded: its deployments merged by source with every adjustment
/// applied, ids as written.
#[derive(Debug, Clone)]
pub(super) struct Expanded {
    pub deployments: Vec<Deployment>,
    pub core_nodes: Vec<CoreNodeLink>,
    pub applied: Vec<AppliedAdjustment>,
    pub skipped: Vec<SkippedAdjustment>,
}

/// Collects the unit's deployments, base first, then each fragment's in
/// order, and applies the adjustments: each fragment's own in collection
/// order, the launcher's in list order, then a copy's own. An adjustment
/// runs only if its guard holds and its target is in this unit; each skip
/// is recorded.
pub(super) fn expand_unit(
    unit: &Unit<'_>,
    base_origin: &str,
    core_nodes: &[CoreNodeLink],
) -> Result<Expanded, CompositionError> {
    let collected = collect_deployments(unit);
    let defined = defined_once(&collected)?;
    let mut merged = merge_by_source(&collected);
    let links = union_core_nodes(unit, base_origin, core_nodes)?;
    let (running, skipped) = plan_adjustments(unit, &defined);
    let mut applied = Vec::new();
    for step in &running {
        let instance = instance_named(&mut merged, step.adjustment.target.as_str());
        apply_adjustment(instance, step, &mut applied)?;
    }
    refuse_variables_given_two_values(&merged, &defined, &applied)?;
    Ok(Expanded {
        deployments: merged,
        core_nodes: links,
        applied,
        skipped,
    })
}

/// The domains `base` and every selected fragment declare, merged. Each
/// domain is held with the document it came from, so a refusal names the
/// document that declared what it quotes.
///
/// Two documents may declare one domain, and identical declarations agree:
/// a robot fragment and the simulation it runs in can both name the same
/// timeline. Declarations that differ are refused naming both documents,
/// because nothing about composition order makes one of them right.
///
/// `framework.restart` is the launcher root's alone: a fragment that writes
/// it is refused naming it, and the merged block carries the base's.
pub(super) fn merge_framework(
    base_origin: &str,
    base: &LauncherFramework,
    fragments: &[&LoadedFragment],
) -> Result<LauncherFramework, CompositionError> {
    refuse_fragment_restart(fragments)?;
    let mut declared: BTreeMap<Name, (String, ClockDeclaration)> = BTreeMap::new();
    let contributions = std::iter::once((base_origin, base)).chain(
        fragments
            .iter()
            .map(|fragment| (fragment.origin.as_str(), &fragment.body.framework)),
    );
    for (origin, framework) in contributions {
        for (domain, declaration) in &framework.clocks {
            match declared.get(domain) {
                Some((_, existing)) if existing == declaration => {}
                Some((first_origin, existing)) => {
                    return Err(CompositionError::ClockDomainConflict(Box::new(
                        ClockDomainConflict {
                            domain: domain.to_string(),
                            first_origin: first_origin.clone(),
                            first: render_clock(existing),
                            second_origin: origin.to_owned(),
                            second: render_clock(declaration),
                        },
                    )));
                }
                None => {
                    declared.insert(domain.clone(), (origin.to_owned(), declaration.clone()));
                }
            }
        }
    }
    Ok(LauncherFramework {
        clocks: declared
            .into_iter()
            .map(|(domain, (_, declaration))| (domain, declaration))
            .collect(),
        restart: base.restart,
    })
}

/// Refuses the first document among `fragments` that writes
/// `framework.restart` at its root, which only the launcher's own root takes.
pub(super) fn refuse_fragment_restart(
    fragments: &[&LoadedFragment],
) -> Result<(), CompositionError> {
    match fragments
        .iter()
        .find(|fragment| fragment.body.framework.restart.is_some())
    {
        Some(fragment) => Err(CompositionError::FragmentDeclaresRestart {
            origin: fragment.origin.clone(),
        }),
        None => Ok(()),
    }
}

/// One declaration as a refusal quotes it back.
fn render_clock(declaration: &ClockDeclaration) -> String {
    match declaration {
        ClockDeclaration::Wall => format!("\"{WALL_CLOCK}\""),
        ClockDeclaration::Sim { publisher } => format!("{{ publisher: \"{publisher}\" }}"),
    }
}

/// The unit's deployments in collection order, each with the label of the
/// document it came from.
fn collect_deployments<'a>(unit: &Unit<'a>) -> Vec<OriginatedDeployment<'a>> {
    let from_fragments = unit.fragments.iter().flat_map(|fragment| {
        fragment
            .body
            .deployments
            .iter()
            .map(|deployment| OriginatedDeployment {
                deployment,
                origin: fragment.origin.clone(),
            })
    });
    unit.base.iter().cloned().chain(from_fragments).collect()
}

/// Every instance id once across the collected set, with the document
/// defining it.
fn defined_once<'a>(
    collected: &'a [OriginatedDeployment<'_>],
) -> Result<HashMap<&'a str, &'a str>, CompositionError> {
    let mut first_origin: HashMap<&str, &str> = HashMap::new();
    for entry in collected {
        for instance in &entry.deployment.instances {
            let id = instance.instance_id.as_str();
            if let Some(first) = first_origin.insert(id, &entry.origin) {
                return Err(CompositionError::DuplicateInstanceId {
                    id: id.to_owned(),
                    first: first.to_owned(),
                    second: entry.origin.clone(),
                });
            }
        }
    }
    Ok(first_origin)
}

/// Entries sharing a source merge into one whose instance list is the
/// union, in collection order.
fn merge_by_source(collected: &[OriginatedDeployment<'_>]) -> Vec<Deployment> {
    let mut merged: Vec<Deployment> = Vec::with_capacity(collected.len());
    for &OriginatedDeployment { deployment, .. } in collected {
        merge_deployment(&mut merged, deployment);
    }
    merged
}

/// Adds `deployment`'s instances to the entry of `deployments` that shares
/// its source, or adds the deployment when no entry does. The daemon
/// resolves one deployment per name:tag, so this merge is what lets a base
/// and a fragment both deploy `uvc_camera_linux`, and a copy deploy a
/// source the stack already runs.
pub(super) fn merge_deployment(deployments: &mut Vec<Deployment>, deployment: &Deployment) {
    match deployments
        .iter_mut()
        .find(|entry| entry.source == deployment.source)
    {
        Some(entry) => entry.instances.extend(deployment.instances.iter().cloned()),
        None => deployments.push(deployment.clone()),
    }
}

fn union_core_nodes(
    unit: &Unit<'_>,
    base_origin: &str,
    core_nodes: &[CoreNodeLink],
) -> Result<Vec<CoreNodeLink>, CompositionError> {
    let documents =
        std::iter::once((base_origin, core_nodes)).chain(unit.fragments.iter().map(|fragment| {
            (
                fragment.origin.as_str(),
                fragment.body.core_nodes.as_slice(),
            )
        }));
    let mut links = Vec::new();
    let mut origins = HashMap::new();
    for (origin, declarations) in documents {
        for link in declarations {
            let Some(&(previous, other)) = origins.get(link.name()) else {
                origins.insert(link.name(), (origin, link));
                links.push(link.clone());
                continue;
            };
            if link != other {
                let (required, optional) = if link.is_optional() {
                    (previous, origin)
                } else {
                    (origin, previous)
                };
                return Err(CompositionError::CoreNodeLinkConflict {
                    name: link.name().to_owned(),
                    required: required.to_owned(),
                    optional: optional.to_owned(),
                });
            }
        }
    }
    Ok(links)
}

/// The adjustments that run, in order, and the ones skipped with their
/// reason. The order is what decides a field two entries both write, the
/// later one winning: each fragment's own entries in collection order, then
/// the launcher's, its options' in the order `components` declares their
/// axes and then its top-level list, then the copy's own.
fn plan_adjustments<'a>(
    unit: &'a Unit<'a>,
    defined: &HashMap<&str, &str>,
) -> (Vec<OriginatedAdjustment<'a>>, Vec<SkippedAdjustment>) {
    let planned = unit
        .fragments
        .iter()
        .flat_map(|fragment| {
            fragment
                .body
                .adjustments
                .iter()
                .map(|adjustment| OriginatedAdjustment {
                    adjustment,
                    origin: fragment.origin.clone(),
                })
        })
        .chain(
            unit.launcher_adjustments
                .iter()
                .chain(&unit.copy_adjustments)
                .cloned(),
        );
    let mut running = Vec::new();
    let mut skipped = Vec::new();
    for step in planned {
        if let Some(when) = &step.adjustment.when
            && !guard_holds(&unit.selection, when)
        {
            skipped.push(SkippedAdjustment {
                target: step.adjustment.target.to_string(),
                reason: SkipReason::GuardNotMet(render_guard(when)),
                origin: step.origin,
            });
            continue;
        }
        if !defined.contains_key(step.adjustment.target.as_str()) {
            skipped.push(SkippedAdjustment {
                target: step.adjustment.target.to_string(),
                reason: SkipReason::TargetAbsent,
                origin: step.origin,
            });
            continue;
        }
        running.push(step);
    }
    (running, skipped)
}

fn instance_named<'a>(merged: &'a mut [Deployment], target: &str) -> &'a mut DeploymentInstance {
    instance_named_mut(merged, target)
        .expect("a running adjustment targets an instance the unit defines")
}

pub(super) fn instance_named_mut<'a>(
    deployments: &'a mut [Deployment],
    id: &str,
) -> Option<&'a mut DeploymentInstance> {
    deployments
        .iter_mut()
        .flat_map(|deployment| deployment.instances.iter_mut())
        .find(|instance| instance.instance_id.as_str() == id)
}

/// Applies one adjustment's verbs to its target, in the order the grammar
/// lists them, recording each field written.
fn apply_adjustment(
    instance: &mut DeploymentInstance,
    step: &OriginatedAdjustment<'_>,
    applied: &mut Vec<AppliedAdjustment>,
) -> Result<(), CompositionError> {
    let target = step.adjustment.target.to_string();
    let origin = step.origin.clone();
    let mut record = |change: AppliedChange| {
        applied.push(AppliedAdjustment {
            target: target.clone(),
            change,
            origin: origin.clone(),
        });
    };
    if let Some(arguments) = &step.adjustment.set_arguments {
        for (key, value) in arguments {
            record(AppliedChange::Argument {
                key: key.clone(),
                old: instance.arguments.get(key).cloned(),
                new: value.clone(),
            });
            instance.arguments.insert(key.clone(), value.clone());
        }
    }
    if let Some(framework) = &step.adjustment.set_framework
        && let Some(clock) = &framework.clock
    {
        record(AppliedChange::Clock {
            old: instance.framework.clock.clone(),
            new: clock.clone(),
        });
        instance.framework.clock = Some(clock.clone());
    }
    if let Some(framework) = &step.adjustment.set_framework
        && let Some(restart) = framework.restart
    {
        record(AppliedChange::Restart {
            old: instance.framework.restart,
            new: restart,
        });
        instance.framework.restart = Some(restart);
    }
    if let Some(framework) = &step.adjustment.set_framework
        && let Some(topic_rates) = &framework.topic_rates
    {
        record(AppliedChange::TopicRates {
            old: instance.framework.topic_rates.clone(),
            new: topic_rates.clone(),
        });
        instance.framework.topic_rates = Some(topic_rates.clone());
    }
    if let Some(links) = &step.adjustment.set_links {
        for (slot, value) in links {
            record(AppliedChange::LinkSet {
                slot: slot.clone(),
                old: instance.links.get(slot).cloned(),
                new: value.clone(),
            });
            instance.links.insert(slot.clone(), value.clone());
        }
    }
    if let Some(links) = &step.adjustment.add_links {
        for (slot, additions) in links {
            let additions = additions.as_slice();
            let bound = append_links(instance, slot, additions, &target, &origin)?;
            for addition in additions {
                record(AppliedChange::LinkAdded {
                    slot: slot.clone(),
                    target: addition.clone(),
                });
            }
            instance
                .links
                .insert(slot.clone(), LinkValue::Bound(Selection::Array(bound)));
        }
    }
    if let Some(slots) = &step.adjustment.unset_links {
        for slot in slots {
            if let Some(old) = instance.links.remove(slot) {
                record(AppliedChange::LinkRemoved {
                    slot: slot.clone(),
                    old,
                });
            }
        }
    }
    if let Some(variables) = &step.adjustment.set_env_from_launch {
        record(AppliedChange::EnvFromLaunch {
            old: instance.env_from_launch.clone(),
            new: variables.clone(),
        });
        instance.env_from_launch = variables.clone();
    }
    if let Some(scopes) = &step.adjustment.set_daemon_scopes {
        for (daemon_target, scope) in scopes {
            record(AppliedChange::DaemonScope {
                daemon_target: daemon_target.clone(),
                old: instance.daemon_scopes.get(daemon_target).cloned(),
                new: scope.clone(),
            });
            instance
                .daemon_scopes
                .insert(daemon_target.clone(), scope.clone());
        }
    }
    Ok(())
}

/// Refuses the instances that take a variable from the launch and also give
/// it a value in their `env_vars`, once every adjustment has run: an
/// adjustment can set or clear the list. One refusal names every such
/// instance and variable, each with the adjustment that wrote its list last,
/// or the document that defines the instance when none did.
fn refuse_variables_given_two_values(
    deployments: &[Deployment],
    defined: &HashMap<&str, &str>,
    applied: &[AppliedAdjustment],
) -> Result<(), CompositionError> {
    let list_origin = |id: &str| {
        applied
            .iter()
            .rev()
            .find(|entry| {
                entry.target == id && matches!(entry.change, AppliedChange::EnvFromLaunch { .. })
            })
            .map_or_else(
                || {
                    let document = defined
                        .get(id)
                        .expect("every instance of the unit is defined once");
                    format!("its entry in {document}")
                },
                |entry| format!("the adjustment in {}", entry.origin),
            )
    };
    let mut found = Vec::new();
    for instance in deployments
        .iter()
        .flat_map(|deployment| &deployment.instances)
    {
        let given_two_values = instance.env_from_launch.given_in(&instance.env_vars);
        if given_two_values.count() == 0 {
            continue;
        }
        let origin = list_origin(instance.instance_id.as_str());
        found.extend(VariableGivenTwoValues::each_of(instance, Some(&origin)));
    }
    VariablesGivenTwoValues::refuse(found).map_err(CompositionError::VariablesGivenTwoValues)
}

/// Appending is for array bindings: an absent slot starts one, an existing
/// array extends, anything else is refused, as is a producer already bound.
pub(super) fn append_links(
    instance: &DeploymentInstance,
    slot: &str,
    additions: &[LinkTarget],
    target: &str,
    origin: &str,
) -> Result<LinkTargets, CompositionError> {
    let refuse = |holds: &'static str| CompositionError::AddLinksOnNonArray {
        origin: origin.to_owned(),
        target: target.to_owned(),
        slot: slot.to_owned(),
        holds,
    };
    let mut targets = match instance.links.get(slot) {
        None => Vec::new(),
        Some(LinkValue::Bound(Selection::Array(existing))) => existing.as_slice().to_vec(),
        Some(LinkValue::Bound(Selection::Scalar(_))) => return Err(refuse("a scalar binding")),
        Some(LinkValue::Bound(Selection::Flags(_))) => {
            return Err(refuse("a flag-accumulated binding"));
        }
        Some(LinkValue::Vacant(_)) => return Err(refuse("a vacancy")),
    };
    // The existing targets come from a `LinkTargets` and hold no repeat, so
    // the repeat `LinkTargets::new` reports is always one of the additions.
    targets.extend(additions.iter().cloned());
    LinkTargets::new(targets).map_err(|err| CompositionError::AddLinksDuplicateTarget {
        origin: origin.to_owned(),
        target: target.to_owned(),
        slot: slot.to_owned(),
        added: Box::new(err.target),
    })
}
