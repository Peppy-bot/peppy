//! The start phase of a stack change: every planned instance spawned in
//! dependency order, with the pairs, observations and watchers its plan gave it.

use super::feedback::publish_stdout;
use super::orchestrate::start_node_directly;
use super::watchers::LifecycleWatchers;
use super::{NodeKey, PhaseChange, PhaseGoal, PlannedDeployment, federated};
use crate::services::action_loop::WorkStop;
use crate::services::stack::action::StackChangeContext;
use crate::services::stack::{ChangeResult, attempt_failed};
use core_node_api::encoding::{
    InstanceEndpoints, LaunchFeedbackStep, NodeRunGoal, NodeRunLogEntry, NodeRunResult,
    ObservationTarget, ObservationTargets, PairTarget, RemotePeerPairing,
};
use daemon_config::launcher::{DeploymentInstance, LaunchValues};
use node_stack::ActionLog;
use std::collections::{BTreeMap, HashMap};

/// The environment variables one instance of a stack is started with,
/// beside the runtime environment of its machine and the variables its
/// daemon sets: the value of each launch variable the instance takes that
/// `values`, the values of the launch of its stack, hold
/// ([`daemon_config::launcher::LaunchVariables::values_taken`]), then the
/// instance's own `env_vars`, so a deployment can pin what differs per
/// instance (a device path, a board id). Nothing else of the launch, of a
/// join or of a shell reaches the instance: a launch variable that the
/// instance does not name does not reach it, and neither does a variable
/// that no instance names.
///
/// An instance placed on a peer takes no value of the launch: the values stay
/// on the coordinator. A launch and a join refuse to place an instance that
/// requires a launch variable there. An instance that takes optional
/// variables alone starts there with the value of each one that the daemon
/// of the peer holds under `launch_variables_from_environment`
/// ([`launch_variable_names`]), and without the others.
///
/// A launcher never gives one key in both `env_from_launch` and `env_vars`,
/// so each key appears once. The launch variables come in name order, then
/// the instance's own entries in name order, which keeps the environment
/// stable for a given launcher file.
///
/// Only `node_run` takes this: `env_vars` and launch variables belong to an
/// instance, while adding and building a node happen once for every instance
/// that deploys it, with no variable of the launch.
fn instance_environment(
    values: &LaunchValues,
    instance: &DeploymentInstance,
) -> Vec<(String, String)> {
    instance
        .env_from_launch
        .values_taken(values)
        .into_iter()
        .map(|(variable, value)| (variable.as_str().to_owned(), value.to_owned()))
        .chain(
            instance
                .env_vars
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        )
        .collect()
}

/// The names of the launch variables `instance` takes, in name order: the
/// daemon that starts it fills each one that its goal leaves out from the
/// values that daemon holds, which reaches an instance on a peer.
fn launch_variable_names(instance: &DeploymentInstance) -> Vec<String> {
    instance
        .env_from_launch
        .names()
        .map(|variable| variable.as_str().to_owned())
        .collect()
}

/// Starts instances in dependency order, awaiting Running before each next start.
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is a distinct input, and a struct of them only moves the list"
)]
pub(in crate::services::stack) async fn start_node_instances(
    ctx: &StackChangeContext,
    phase: &PhaseGoal,
    change: PhaseChange<'_>,
    ordered: &[NodeKey],
    planned_by_key: &HashMap<NodeKey, PlannedDeployment>,
    run_log_paths: &mut Vec<NodeRunLogEntry>,
    // The endpoints of every started instance that serves one, appended in
    // start order beside its run log entry.
    instance_endpoints: &mut Vec<InstanceEndpoints>,
    resolved_slot_bindings: &BTreeMap<String, config::runtime::SlotBindings>,
    planned_pairings: &[daemon_config::launcher::PlannedPairing],
    planned_observations: &[daemon_config::launcher::PlannedObservation],
    // Where each started source's lifecycle transitions go: every machine
    // running an observer of it anywhere in the plan, including observers
    // this change leaves running.
    watchers: &LifecycleWatchers,
    placements: &daemon_config::launcher::Placements,
    // The clock every instance of the change reads, as it was resolved: the
    // plan each one starts with carries its own.
    clocks: &daemon_config::launcher::ResolvedClocks,
    // The launcher root's restart policy, which rides each goal with the
    // instance entry's own say for the spawning daemon to resolve.
    root_restart: Option<config::node::RestartDeclaration>,
    // The values of the launch variables the launch of the stack kept, which
    // each instance on this machine takes its launch variables from.
    launch_values: &LaunchValues,
) -> ChangeResult<()> {
    // Register the planned observations whose OBSERVER runs on this daemon,
    // keyed by observer instance. As each instance reaches Running its
    // `node_run` notifies the coordinator, which delivers the source pin to
    // observers whose source is live (and re-delivers to all observers of a
    // source when that source reaches Running). Registering before any instance
    // starts means a source that comes up first still finds its observers
    // waiting.
    //
    // An observer placed on a peer is registered by THAT daemon instead, from
    // the `planned_observations` riding its own `node_run` goal: an observation
    // is a fact about the observing daemon's subscriptions, so it has to be
    // recorded where the observer actually runs.
    let local_observations: Vec<_> = planned_observations
        .iter()
        .filter(|observation| {
            placements.of(observation.observer_instance_id.as_str()) == ctx.bound_core_node
        })
        .cloned()
        .collect();
    if change.appends() {
        ctx.relationships
            .observation()
            .extend_planned(&local_observations);
    } else {
        ctx.relationships
            .observation()
            .register_planned(&local_observations);
    }

    // Accumulated per observer slot, in plan order: a slot with N members
    // contributes N entries to one list, and that list becomes the slot's
    // `ObservationTargets` below.
    let mut observations_by_instance: HashMap<&str, BTreeMap<String, Vec<ObservationTarget>>> =
        HashMap::new();
    let mut watchers_by_source: HashMap<_, _> = watchers
        .iter()
        .map(|(instance, hosts)| {
            (
                instance.to_string(),
                hosts.iter().map(ToString::to_string).collect(),
            )
        })
        .collect();

    // Every observer's own slots ride its `node_run` goal, wherever the plan
    // placed it. A peer daemon needs them to register the observation at all; a
    // local observer is already registered above, and re-registering it merges
    // the same records back over themselves. Both need them for the goal map's
    // other job: stamping the spawning instance's boot config with each slot's
    // member set, which is what lets a node read its observed membership during
    // setup instead of waiting for the delivery that follows Running.
    for observation in planned_observations {
        observations_by_instance
            .entry(observation.observer_instance_id.as_str())
            .or_default()
            .entry(observation.observer_link_id.clone())
            .or_default()
            .push(observation.target());
    }
    publish_stdout(ctx, "Running nodes...", LaunchFeedbackStep::LauncherStep).await;

    // Each planned pair is established by the LATER-started endpoint's
    // `node_run` (instances start strictly sequentially in `ordered`, so at
    // that point the earlier endpoint is already Running and unpaired). The
    // later endpoint carries the fully-pinned pair request; the earlier
    // endpoint's slot rides `covered_pairs`, naming that future peer, so
    // its own coverage re-check passes and its feedback states the plan.
    // Only slots the launcher declared `{ vacant: "<why>" }` ride
    // `vacant_pairs`.
    let mut start_index: HashMap<&str, usize> = HashMap::new();
    let mut requested_by_instance: HashMap<&str, BTreeMap<String, Vec<PairTarget>>> =
        HashMap::new();
    let mut covered_by_instance: HashMap<&str, BTreeMap<String, Vec<PairTarget>>> = HashMap::new();
    let mut vacant_by_instance: HashMap<&str, BTreeMap<String, String>> = HashMap::new();
    for key in ordered {
        let Some(item) = planned_by_key.get(key) else {
            continue;
        };
        let participant_links: std::collections::BTreeSet<&str> = item
            .config
            .manifest
            .depends_on
            .as_ref()
            .into_iter()
            .flat_map(|depends_on| &depends_on.pairings)
            .map(|dependency| dependency.link_id.as_str())
            .collect();
        for instance in &item.deployment.instances {
            start_index.insert(instance.instance_id.as_str(), start_index.len());
            // Only participant slots ride the pair-specific goal field; an
            // observer vacancy was already validated by its own family and
            // produces no goal state, exactly as an observer link does.
            vacant_by_instance
                .entry(instance.instance_id.as_str())
                .or_default()
                .extend(daemon_config::launcher::participant_vacancies(
                    &instance.links,
                    &participant_links,
                ));
        }
    }
    for pairing in planned_pairings {
        let idx_a = start_index.get(pairing.a.instance_id.as_str()).copied();
        let idx_b = start_index.get(pairing.b.instance_id.as_str()).copied();
        let (earlier, later) = if idx_a <= idx_b {
            (&pairing.a, &pairing.b)
        } else {
            (&pairing.b, &pairing.a)
        };
        // A pair whose two endpoints sit on different machines cannot be
        // validated by either daemon: each holds one manifest. This
        // coordinator holds both and has already checked them against each
        // other, so it sends that verdict along with the request. A
        // same-daemon pair carries none, and the receiver's own manifests
        // decide it. `host` is the endpoint whose instance receives the
        // goal; `peer` is the endpoint on the other end of the pair.
        let pair_target =
            |host: &daemon_config::launcher::PlannedPairEndpoint,
             peer: &daemon_config::launcher::PlannedPairEndpoint| {
                let peer_core_node = placements.of(peer.instance_id.as_str());
                let target = PairTarget::pinned(
                    peer.instance_id.clone(),
                    peer.link_id.clone(),
                    peer_core_node,
                );
                if peer_core_node == placements.of(host.instance_id.as_str()) {
                    return target;
                }
                target.with_remote_peer(RemotePeerPairing {
                    pairing_name: pairing.pairing_name.clone(),
                    pairing_tag: pairing.pairing_tag.clone(),
                    peer_role: peer.role.clone(),
                    peer_cardinality: peer.cardinality,
                    peer_copy: change.copy_of(peer.instance_id.as_str()),
                })
            };

        requested_by_instance
            .entry(later.instance_id.as_str())
            .or_default()
            .entry(later.link_id.clone())
            .or_default()
            .push(pair_target(later, earlier));
        covered_by_instance
            .entry(earlier.instance_id.as_str())
            .or_default()
            .entry(earlier.link_id.clone())
            .or_default()
            .push(pair_target(earlier, later));
    }

    for key in ordered {
        let Some(item) = planned_by_key.get(key) else {
            continue;
        };

        for instance in &item.deployment.instances {
            let instance_id = instance.instance_id.as_str();
            let core_node = placements.of(instance_id).to_owned();
            publish_stdout(
                ctx,
                format!(
                    "Starting {} instance {instance_id} on `{core_node}`",
                    key.label()
                ),
                LaunchFeedbackStep::RunningNode,
            )
            .await;

            let slot_bindings = resolved_slot_bindings
                .get(instance.instance_id.as_str())
                .cloned()
                .unwrap_or_default();
            let instance_plan = instance_plan(
                instance,
                change.copy_of(instance.instance_id.as_str()),
                clocks.binding_for(instance_id),
                slot_bindings,
            );

            let local = core_node == ctx.bound_core_node;
            // The launch values stay on this machine, the coordinator: an
            // instance on a peer gets the env_vars its launcher file declares
            // for it, and the daemon of the peer fills the launch variables it
            // names from what that daemon holds.
            let no_launch_values = LaunchValues::default();
            let values = if local {
                launch_values
            } else {
                &no_launch_values
            };
            let node_run_goal = if local {
                NodeRunGoal::for_internal_execution(
                    instance_plan,
                    item.node_name.as_str(),
                    item.node_tag.as_str(),
                )
            } else {
                // Dispatched goals pass through the peer's concurrency gate,
                // which reports remaining time from this budget.
                NodeRunGoal::new(
                    instance_plan,
                    item.node_name.as_str(),
                    item.node_tag.as_str(),
                    ctx.idle_timeouts.run.as_secs(),
                )
            }
            // Every instance of a launch carries its launch id wherever it
            // runs: the daemon spawning it admits it as part of that launch,
            // and records that launch as the owner of a domain it publishes.
            .with_launch_id(&phase.launch_id)
            .with_env_vars(instance_environment(values, instance))
            .with_launch_variables(launch_variable_names(instance))
            .with_restart(daemon_config::launcher::restart_request_of(
                root_restart,
                instance,
            ))
            .with_requested_pairs(
                requested_by_instance
                    .remove(instance_id)
                    .unwrap_or_default(),
            )
            .with_vacant_pairs(vacant_by_instance.remove(instance_id).unwrap_or_default())
            .with_covered_pairs(covered_by_instance.remove(instance_id).unwrap_or_default())
            .with_planned_observations(ObservationTargets::slots_from_plan(
                observations_by_instance
                    .remove(instance_id)
                    .unwrap_or_default(),
            ))
            .with_lifecycle_watchers(watchers_by_source.remove(instance_id).unwrap_or_default());

            let outcome = if local {
                start_locally(ctx, key, instance_id, node_run_goal, run_log_paths).await
            } else {
                start_remotely(
                    ctx,
                    &core_node,
                    key,
                    instance_id,
                    node_run_goal,
                    &item.config_sha256,
                    run_log_paths,
                )
                .await
            };

            let result = match outcome {
                Ok(result) => result,
                Err(stop) => {
                    let message = format!(
                        "failed to start node {} instance {instance_id} on `{core_node}`: {}",
                        key.label(),
                        stop.failure().message()
                    );
                    return Err(stop.rephrased(message));
                }
            };
            // The daemon hosting the instance expanded the URLs against its
            // own interfaces; the coordinator only forwards them with that
            // daemon's name.
            if !result.endpoints.is_empty() {
                instance_endpoints.push(InstanceEndpoints {
                    instance_id: instance_id.to_string(),
                    node_label: key.label(),
                    core_node: core_node.clone(),
                    endpoints: result.endpoints,
                });
            }
        }
    }

    Ok(())
}

/// Starts one instance on this daemon, in process, recording its log entry
/// and answering with what the start produced.
async fn start_locally(
    ctx: &StackChangeContext,
    key: &NodeKey,
    instance_id: &str,
    node_run_goal: NodeRunGoal,
    run_log_paths: &mut Vec<NodeRunLogEntry>,
) -> ChangeResult<NodeRunResult> {
    let log = ActionLog::for_run(
        &ctx.peppy_dirs,
        ctx.node_stack.log_exporter().clone(),
        &node_run_goal.node_name,
        &node_run_goal.tag,
        instance_id,
        node_run_goal.launch_id.as_deref(),
    )
    .map_err(attempt_failed)?;
    let (result, log_path) = start_node_directly(ctx, node_run_goal, log).await;

    if let Some(path) = log_path {
        run_log_paths.push(NodeRunLogEntry {
            instance_id: instance_id.to_string(),
            node_label: key.label(),
            log_path: path,
            failed: result.is_err(),
            core_node: ctx.bound_core_node.clone(),
        });
    }

    result
}

/// Starts one instance on a peer, pinning the manifest this coordinator
/// resolved for its deployment, recording its log entry stamped with the
/// peer's core node, and answering with what the peer's start produced.
///
/// The hash closes the window between add and start: the peer compares it
/// against the entity now in its stack and refuses if the two no longer
/// hash the same, so an entity replaced out from under the plan fails
/// loudly instead of starting a node the plan was never checked against.
/// Every remote instance carries it, straddling deployments included,
/// because the coordinator resolved every deployment itself.
async fn start_remotely(
    ctx: &StackChangeContext,
    core_node: &str,
    key: &NodeKey,
    instance_id: &str,
    node_run_goal: NodeRunGoal,
    config_sha256: &str,
    run_log_paths: &mut Vec<NodeRunLogEntry>,
) -> ChangeResult<NodeRunResult> {
    let node_run_goal = node_run_goal.with_manifest_sha256(config_sha256);
    match federated::run_remote_goal(ctx, core_node, &node_run_goal, ctx.idle_timeouts.run).await {
        Ok(run) => {
            run_log_paths.push(NodeRunLogEntry {
                instance_id: instance_id.to_string(),
                node_label: key.label(),
                log_path: run.log_path,
                failed: run.outcome.is_err(),
                core_node: core_node.to_owned(),
            });
            run.outcome.map_err(federated::RemoteGoalFailure::into_stop)
        }
        Err(failure) => Err(WorkStop::Failed(failure)),
    }
}

/// The plan of `instance` as `node_run` takes it: what the launcher states
/// for the instance, with the copy it is part of, the clock it reads and the
/// bindings of its slots, which the launch resolved.
///
/// A plan, not an assembled config. `node_run` supplies the messaging
/// endpoint, the bound core node, and the resolved framework values from the
/// daemon that spawns the node, on this path as on every other. One assembly
/// site, and it is what lets a peer start a node this daemon planned.
fn instance_plan(
    instance: &DeploymentInstance,
    copy: Option<config::runtime::Name>,
    clock: config::runtime::ClockBinding,
    slot_bindings: config::runtime::SlotBindings,
) -> config::runtime::NodeInstancePlan {
    config::runtime::NodeInstancePlan {
        copy,
        arguments: instance.arguments.clone(),
        clock,
        slot_bindings,
        daemon_scopes: instance.daemon_scopes.clone(),
        topic_rates: instance.framework.topic_rates.clone().unwrap_or_default(),
        ..config::runtime::NodeInstancePlan::new(instance.instance_id.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::runtime::Name;
    use daemon_config::launcher::hosted_brain::{self, API_KEY, BASE, PROVIDER_KEY};
    use daemon_config::launcher::{LaunchVariable, LaunchVariables};
    use std::collections::BTreeSet;

    fn variable(name: &str) -> LaunchVariable {
        LaunchVariable::try_from(name.to_owned()).unwrap()
    }

    fn variables(names: &[&str]) -> Vec<LaunchVariable> {
        names.iter().map(|name| variable(name)).collect()
    }

    /// An instance with `env_vars` that requires the launch variables
    /// `required` and takes `optional` when the launch holds them.
    fn instance(
        env_vars: &[(&str, &str)],
        required: &[&str],
        optional: &[&str],
    ) -> DeploymentInstance {
        let mut instance = DeploymentInstance::empty(Name::new("brain_inst").unwrap());
        instance.env_vars = env_vars
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        instance.env_from_launch =
            LaunchVariables::new(variables(required), variables(optional)).unwrap();
        instance
    }

    fn entries(entries: &[(&str, &str)]) -> Vec<(String, String)> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    /// The values a launch whose environment is `environment` keeps, for a
    /// launcher whose launch variables are `GEMINI_API_KEY`, `OTHER_KEY` and
    /// `TRACE_KEY`.
    fn kept(environment: &[(&str, &str)]) -> LaunchValues {
        LaunchValues::parse(
            entries(environment),
            &BTreeSet::from([
                variable("GEMINI_API_KEY"),
                variable("OTHER_KEY"),
                variable("TRACE_KEY"),
            ]),
        )
    }

    /// A goal names every launch variable its instance takes, required and
    /// optional, in name order, and none of its `env_vars`: the daemon that
    /// starts it fills only those, whichever machine it runs on.
    #[test]
    fn a_goal_names_the_launch_variables_of_its_instance() {
        let brain = instance(
            &[("MODE", "fast")],
            &["OTHER_KEY"],
            &["TRACE_KEY", "GEMINI_API_KEY"],
        );
        assert_eq!(
            launch_variable_names(&brain),
            ["GEMINI_API_KEY", "OTHER_KEY", "TRACE_KEY"]
        );
        assert!(launch_variable_names(&instance(&[("MODE", "fast")], &[], &[])).is_empty());
    }

    /// An instance that names no launch variable and declares no `env_vars`
    /// gets no variable of the launch: not a launch variable of a sibling,
    /// and not an entry of the launching shell that no instance names.
    #[test]
    fn an_instance_that_declares_nothing_gets_nothing_of_the_launch() {
        let values = kept(&[
            ("PATH", "/sentinel/launch/bin"),
            ("UNDECLARED_KEY", "sentinel-undeclared"),
            ("GEMINI_API_KEY", "sentinel-launch-key"),
        ]);

        assert_eq!(
            instance_environment(&values, &instance(&[], &[], &[])),
            entries(&[])
        );
    }

    /// An instance gets the value of each variable that it requires or
    /// takes as optional and that the launch holds, in name order, then its
    /// `env_vars`, and no launch variable that only a sibling names. An
    /// optional variable that the launch does not hold stays absent.
    #[test]
    fn an_instance_gets_the_launch_variables_it_names_and_its_env_vars() {
        let values = kept(&[
            ("OTHER_KEY", "sentinel-other"),
            ("GEMINI_API_KEY", "sentinel-launch-key"),
        ]);
        let brain = instance(
            &[("MODE", "fast"), ("BOARD_ID", "3")],
            &["GEMINI_API_KEY"],
            &["TRACE_KEY"],
        );

        assert_eq!(
            instance_environment(&values, &brain),
            entries(&[
                ("GEMINI_API_KEY", "sentinel-launch-key"),
                ("BOARD_ID", "3"),
                ("MODE", "fast"),
            ])
        );
        assert_eq!(
            instance_environment(&values, &instance(&[], &[], &["OTHER_KEY", "TRACE_KEY"])),
            entries(&[("OTHER_KEY", "sentinel-other")])
        );
    }

    /// An instance on a peer starts with no launch value, so the `env_vars`
    /// its launcher file declares are the whole environment its run goal
    /// carries.
    #[test]
    fn a_peer_instance_carries_only_its_declared_env_vars() {
        let declared = instance(&[("ESP32_DEVICE", "/dev/ttyUSB0")], &[], &[]);

        assert_eq!(
            instance_environment(&LaunchValues::default(), &declared),
            entries(&[("ESP32_DEVICE", "/dev/ttyUSB0")])
        );
    }

    /// The hosted brain gets what the launch holds of its providers, and the
    /// node decides what it means: a direct provider key, an endpoint with
    /// its key, an endpoint without its key, and no provider at all.
    #[test]
    fn the_hosted_brain_gets_what_the_launch_holds_of_its_providers() {
        let brain = hosted_brain::brain("brain_inst");
        for held in [
            &[(PROVIDER_KEY, "sentinel-provider-key")][..],
            &[
                (BASE, "http://127.0.0.1:8000/v1"),
                (API_KEY, "sentinel-api-key"),
            ][..],
            &[(BASE, "http://127.0.0.1:8000/v1")][..],
            &[][..],
        ] {
            assert_eq!(
                instance_environment(&hosted_brain::values(held), &brain),
                entries(held)
            );
        }
    }

    /// The plan of an instance carries what the launcher states for it: its
    /// arguments, and the rates of its topics, none when it states none.
    #[test]
    fn the_plan_of_an_instance_carries_the_rates_its_launcher_states() {
        let stated: config::rate::TopicRateOverrides =
            json5::from_str(r#"[{ link_id: "arm", name: "joint_state", rate_hz: 250 }]"#)
                .expect("the rates of the launcher");
        let mut with_rates = instance(&[], &[], &[]);
        with_rates.framework.topic_rates = Some(stated.clone());
        with_rates.arguments = json5::from_str("{ fps: 30 }").expect("arguments");
        let plan = instance_plan(
            &with_rates,
            None,
            config::runtime::ClockBinding::default(),
            config::runtime::SlotBindings::default(),
        );
        assert_eq!(plan.instance_id, with_rates.instance_id);
        assert_eq!(plan.topic_rates, stated);
        assert_eq!(plan.arguments, with_rates.arguments);

        let plain = instance_plan(
            &instance(&[], &[], &[]),
            None,
            config::runtime::ClockBinding::default(),
            config::runtime::SlotBindings::default(),
        );
        assert!(plain.topic_rates.is_empty());
    }
}
