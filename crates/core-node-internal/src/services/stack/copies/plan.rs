//! Composing one join against the running stack: the flat launcher with the
//! copy in it, every deployment planned, and which instances are new. A
//! source the launch already resolved keeps the node and pins the launch
//! ran, so only what the copy brings is resolved here.

use super::super::action::StackChangeContext;
use super::super::launch::PlannedDeployment;
use super::super::launch::resolve::{self, resolve_deployments};
use super::super::launch::variables as launch_variables;
use super::super::state::ActiveLaunch;
use super::super::{ChangeResult, attempt_failed, rejected};
use config::runtime::{CoreNodeName, Name};
use core_node_api::encoding::StackJoinGoal;
use daemon_config::launcher::{
    CopyRecord, ForwardedEnv, JoinRequest, PeppyLauncher, Placements, RunningStack, Selection,
};
use std::collections::{BTreeMap, HashSet};

/// A join composed and planned: the stack's flat document with the copy,
/// every deployment planned, and what is new.
pub(super) struct ResolvedJoin {
    pub combined: PeppyLauncher,
    pub planned: Vec<PlannedDeployment>,
    pub placements: Placements,
    pub new_ids: HashSet<String>,
    /// The copy's machine, which runs its base.
    pub copy_core_node: CoreNodeName,
    pub copy: CopyRecord,
    /// The sources this join resolved for the first time, as the launch's
    /// record keeps them.
    pub resolved: Vec<PlannedDeployment>,
    /// The forwarded environment of the join, parsed against the launch
    /// variables of the stack's launcher.
    pub environment: ForwardedEnv,
}

impl ResolvedJoin {
    pub(super) async fn resolve(
        ctx: &StackChangeContext,
        active: &ActiveLaunch,
        goal: &StackJoinGoal,
    ) -> ChangeResult<Self> {
        active.check_name(&goal.copy.name)?;
        let coordinator = CoreNodeName::new(&ctx.bound_core_node).map_err(attempt_failed)?;
        let copy_core_node = goal.copy.core_node.resolve(&coordinator);
        let composed = active
            .prepared
            .join(
                JoinRequest {
                    option: &goal.copy.option,
                    name: &goal.copy.name,
                    words: &goal.selections,
                    arguments: &goal.arguments,
                },
                RunningStack {
                    selection: &active.selection,
                    launcher: &active.flat,
                },
            )
            .map_err(rejected)?;
        // Each instance of a placed part runs on its word's machine, every
        // other new instance on the copy's machine.
        let part_machines: BTreeMap<String, CoreNodeName> = composed
            .part_machines()
            .iter()
            .flat_map(|(axis, target)| {
                let machine = target.resolve(&coordinator);
                composed
                    .copy
                    .instances_of_own_axis(axis.as_str())
                    .map(move |instance| (instance.instance_id.to_string(), machine.clone()))
            })
            .collect();
        let daemon_config::launcher::ComposedJoin {
            launcher: combined,
            copy,
            ..
        } = composed;
        let old_ids = instance_ids(&active.flat);
        let new_ids: HashSet<_> = instance_ids(&combined)
            .difference(&old_ids)
            .cloned()
            .collect();
        let placements = Placements::new(
            coordinator,
            combined
                .deployments
                .iter()
                .flat_map(|d| &d.instances)
                .map(|instance| {
                    let id = instance.instance_id.as_str();
                    let placement = if new_ids.contains(id) {
                        part_machines
                            .get(id)
                            .cloned()
                            .unwrap_or_else(|| copy_core_node.clone())
                    } else {
                        active
                            .placements
                            .core_node_of(instance.instance_id.as_str())
                            .clone()
                    };
                    (instance.instance_id.to_string(), placement)
                })
                .collect(),
        );
        // Each instance the join starts runs on the coordinator when it
        // takes launch variables, and gets a value for each one that it
        // requires, from the join's forwarded environment or the values the
        // launch kept. Checked before anything is resolved, so a refusal
        // costs nothing.
        let environment = ForwardedEnv::parse(
            ctx.env_vars.clone(),
            &active.prepared.launch_variable_names(),
        );
        launch_variables::check_join(
            combined
                .deployments
                .iter()
                .flat_map(|deployment| &deployment.instances)
                .filter(|instance| new_ids.contains(instance.instance_id.as_str())),
            &placements,
            &environment,
            &active.launch_values,
        )
        .map_err(rejected)?;
        // A source the launch resolved runs the launch's node, with its
        // pins, however many joins and removals came between.
        let missing: Vec<_> = combined
            .deployments
            .iter()
            .filter(|deployment| {
                !active
                    .resolved
                    .iter()
                    .any(|item| item.deployment.source == deployment.source)
            })
            .cloned()
            .collect();
        let mut resolved = resolve_deployments(ctx, missing, &placements)
            .await
            .map_err(rejected)?;
        resolve::mint_doc_pins(ctx, &mut resolved, &placements)
            .await
            .map_err(rejected)?;
        let planned = planned_from(&combined, &active.resolved.iter().chain(&resolved));

        Ok(Self {
            combined,
            planned,
            placements,
            new_ids,
            copy_core_node,
            copy,
            resolved,
            environment,
        })
    }
}

/// The deployments the launcher holds, each carrying the pins the launch or
/// a join resolved for its source. A join and a removal plan the stack they
/// leave through this one rule, so the pins a removal plans are the ones the
/// joins before it planned.
pub(super) fn planned_from<'a>(
    launcher: &PeppyLauncher,
    resolved: &(impl Iterator<Item = &'a PlannedDeployment> + Clone),
) -> Vec<PlannedDeployment> {
    launcher
        .deployments
        .iter()
        .map(|deployment| {
            let item = resolved
                .clone()
                .find(|item| item.deployment.source == deployment.source)
                .expect("every deployment on the stack was resolved by the launch or by a join");
            PlannedDeployment {
                deployment: deployment.clone(),
                ..item.clone()
            }
        })
        .collect()
}

fn instance_ids(flat: &PeppyLauncher) -> HashSet<String> {
    flat.deployments
        .iter()
        .flat_map(|d| &d.instances)
        .map(|i| i.instance_id.to_string())
        .collect()
}

/// New instances, their direct providers, and the instances supplying the
/// clocks they read all take part in a join: a copy cannot bind to a domain
/// whose publisher is not there to supply it.
pub(super) fn join_dependencies(
    planned: &[PlannedDeployment],
    new_ids: &HashSet<String>,
    clock_publishers: &[Name],
) -> HashSet<String> {
    let providers = planned
        .iter()
        .flat_map(|item| &item.deployment.instances)
        .filter(|instance| new_ids.contains(instance.instance_id.as_str()))
        .flat_map(|instance| instance.links.values())
        .filter_map(|link| link.selection())
        .flat_map(Selection::targets)
        .map(|target| {
            daemon_config::launcher::split_link_target(target)
                .0
                .to_owned()
        });
    new_ids
        .iter()
        .cloned()
        .chain(providers)
        .chain(clock_publishers.iter().map(Name::to_string))
        .collect()
}

/// The plan cut down to the instances `keep` accepts, deployments with none
/// left dropped.
pub(super) fn selected_instances(
    planned: &[PlannedDeployment],
    keep: impl Fn(&daemon_config::launcher::DeploymentInstance) -> bool,
) -> Vec<PlannedDeployment> {
    planned
        .iter()
        .filter_map(|item| {
            let instances: Vec<_> = item
                .deployment
                .instances
                .iter()
                .filter(|instance| keep(instance))
                .cloned()
                .collect();
            if instances.is_empty() {
                return None;
            }
            let mut selected = item.clone();
            selected.deployment.instances = instances;
            Some(selected)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::stack::fixtures::planned_deployment;
    use daemon_config::launcher::LinkValue;

    /// A join takes part with every instance it brings, whatever those name
    /// as a producer, and with the instances supplying the clocks it reads. An
    /// instance already running that the copy names nowhere stays out of it.
    #[test]
    fn a_join_depends_on_its_new_instances_their_producers_and_its_clock_publishers() {
        let mut arm = planned_deployment("arm", &[("alpha_arm_inst", None)]);
        arm.deployment.instances[0].links.insert(
            "controller".to_owned(),
            LinkValue::Bound(Selection::Scalar("shared_inst/controller".to_owned())),
        );
        let planned = vec![
            planned_deployment("shared", &[("shared_inst", None), ("idle_inst", None)]),
            arm,
        ];
        let new_ids = HashSet::from(["alpha_arm_inst".to_owned()]);
        let sim = Name::new("sim_inst").unwrap();

        assert_eq!(
            join_dependencies(&planned, &new_ids, std::slice::from_ref(&sim)),
            HashSet::from([
                "alpha_arm_inst".to_owned(),
                "shared_inst".to_owned(),
                "sim_inst".to_owned(),
            ])
        );
        assert_eq!(
            join_dependencies(&planned, &new_ids, &[]),
            HashSet::from(["alpha_arm_inst".to_owned(), "shared_inst".to_owned()]),
            "a join onto wall time depends on no clock publisher"
        );
        assert!(join_dependencies(&planned, &HashSet::new(), &[]).is_empty());
    }
}
