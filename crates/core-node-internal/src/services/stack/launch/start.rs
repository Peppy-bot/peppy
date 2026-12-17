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
use daemon_config::launcher::{DeploymentInstance, ForwardedEnv, LaunchValues};
use node_stack::ActionLog;
use std::collections::{BTreeMap, HashMap};

/// The environment one launched instance is started with: the forwarded
/// caller environment without its launch variables, when the instance runs
/// on the coordinator's own machine, then the value of each launch variable
/// the instance takes, then the instance's own `env_vars`, so a deployment
/// can pin what differs per instance (a device path, a board id) without
/// depending on whoever ran the launch. The instance takes each required and
/// each optional variable that has a value, or the first set of its `any_of`
/// that the forwarded environment holds complete, else the first set that the
/// kept values hold complete
/// ([`daemon_config::launcher::LaunchVariables::values_taken`]). A launch
/// variable that the instance does not take does not reach it, a variable of
/// another set of its `any_of` included: the launcher states which instances
/// take each one. An instance placed on a peer starts from an empty forwarded
/// set and no kept value, because the caller's environment describes the
/// caller's machine and no other; a launch and a join refuse to place an
/// instance with launch variables there.
///
/// The forwarded value of a launch variable wins over the kept one, for a
/// required or optional variable and for a set of an `any_of`: the caller of a
/// join gives the newer value, and every value of a set comes from the one
/// source that holds the set complete. A key declared by the instance
/// replaces the forwarded one rather than appearing twice: the spawn paths
/// differ on duplicates (a process node's `Command::env` keeps the last,
/// apptainer's `--env` flags are order-dependent in their own way), so the
/// ambiguity is resolved here, once. Forwarded order is preserved, the launch
/// variables follow in name order, and the instance's own entries follow in
/// name order, which keeps the resulting command line stable for a given
/// launcher file.
///
/// Only `node_run` takes this: `env_vars` and launch variables belong to an
/// instance, while adding and building a node happen once for every instance
/// that deploys it.
fn instance_environment(
    forwarded: &ForwardedEnv,
    kept: &LaunchValues,
    instance: &DeploymentInstance,
) -> Vec<(String, String)> {
    let from_launch = instance
        .env_from_launch
        .values_taken(forwarded.launch_values(), kept)
        .into_iter()
        .map(|(variable, value)| (variable.as_str().to_owned(), value.to_owned()));
    forwarded
        .common()
        .iter()
        .filter(|(key, _)| !instance.env_vars.contains_key(key))
        .cloned()
        .chain(from_launch)
        .chain(
            instance
                .env_vars
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        )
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
    // The values of the launch variables the launch kept, which an instance
    // on this machine takes when the forwarded environment does not hold
    // them.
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
            // The caller's forwarded environment and the kept launch values
            // apply to instances started on this machine, which they
            // describe. An instance on a peer gets only the env_vars its
            // launcher file declares for it.
            let (no_environment, no_launch_values) =
                (ForwardedEnv::default(), LaunchValues::default());
            let (forwarded_env, kept) = if local {
                (&phase.environment, launch_values)
            } else {
                (&no_environment, &no_launch_values)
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
            .with_env_vars(instance_environment(forwarded_env, kept, instance))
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

    /// An instance with `env_vars` and the launch variables `variables`.
    fn instance(env_vars: &[(&str, &str)], variables: &[&str]) -> DeploymentInstance {
        let mut instance = DeploymentInstance::empty(Name::new("brain_inst").unwrap());
        instance.env_vars = env_vars
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        instance.env_from_launch = LaunchVariables::try_from(
            variables
                .iter()
                .map(|name| variable(name))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        instance
    }

    fn entries(entries: &[(&str, &str)]) -> Vec<(String, String)> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    /// `entries` as the forwarded environment of a launcher whose launch
    /// variables are `GEMINI_API_KEY` and `OTHER_KEY`.
    fn forwarded(forwarded: &[(&str, &str)]) -> ForwardedEnv {
        ForwardedEnv::parse(
            entries(forwarded),
            &BTreeSet::from([variable("GEMINI_API_KEY"), variable("OTHER_KEY")]),
        )
    }

    /// An instance's `env_vars` are added to the forwarded caller environment
    /// and win on a shared key, leaving exactly one entry per key so the spawn
    /// path has nothing to disambiguate.
    #[test]
    fn instance_env_vars_override_the_forwarded_caller_environment() {
        let caller = forwarded(&[("PATH", "/usr/bin"), ("ESP32_DEVICE", "/dev/from_caller")]);
        let declared = instance(&[("ESP32_DEVICE", "/dev/ttyUSB0"), ("BOARD_ID", "3")], &[]);

        let merged = instance_environment(&caller, &LaunchValues::default(), &declared);

        assert_eq!(
            merged,
            entries(&[
                ("PATH", "/usr/bin"),
                ("BOARD_ID", "3"),
                ("ESP32_DEVICE", "/dev/ttyUSB0"),
            ])
        );
    }

    /// An instance on a peer starts from no forwarded environment, so the
    /// `env_vars` its launcher file declares are the whole environment its run
    /// goal carries.
    #[test]
    fn a_peer_instance_carries_only_its_declared_env_vars() {
        let declared = instance(&[("ESP32_DEVICE", "/dev/ttyUSB0")], &[]);

        assert_eq!(
            instance_environment(
                &ForwardedEnv::default(),
                &LaunchValues::default(),
                &declared
            ),
            entries(&[("ESP32_DEVICE", "/dev/ttyUSB0")])
        );
    }

    /// An instance that declares nothing is started with the forwarded
    /// environment unchanged, in the order it arrived.
    #[test]
    fn instance_without_env_vars_keeps_the_forwarded_environment() {
        let caller = [("PATH", "/usr/bin"), ("HOME", "/home/user")];

        assert_eq!(
            instance_environment(
                &forwarded(&caller),
                &LaunchValues::default(),
                &instance(&[], &[])
            ),
            entries(&caller)
        );
    }

    /// A launch variable of the forwarded environment reaches the instance
    /// that names it, and no instance that does not; every other entry
    /// reaches both.
    #[test]
    fn a_forwarded_launch_variable_reaches_only_the_instances_that_name_it() {
        let caller = forwarded(&[
            ("PATH", "/usr/bin"),
            ("GEMINI_API_KEY", "launch-key"),
            ("OTHER_KEY", "other"),
        ]);

        assert_eq!(
            instance_environment(
                &caller,
                &LaunchValues::default(),
                &instance(&[], &["GEMINI_API_KEY"])
            ),
            entries(&[("PATH", "/usr/bin"), ("GEMINI_API_KEY", "launch-key")])
        );
        assert_eq!(
            instance_environment(&caller, &LaunchValues::default(), &instance(&[], &[])),
            entries(&[("PATH", "/usr/bin")])
        );
    }

    /// A join through `robot_membership:v1` forwards nothing: the instance
    /// gets the kept value of each variable it names, and no other kept
    /// value.
    #[test]
    fn an_instance_takes_the_kept_values_of_the_variables_it_names() {
        let kept = forwarded(&[("GEMINI_API_KEY", "kept-key"), ("OTHER_KEY", "other")])
            .launch_values()
            .clone();
        let brain = instance(&[("MODE", "fast")], &["GEMINI_API_KEY"]);

        assert_eq!(
            instance_environment(&ForwardedEnv::default(), &kept, &brain),
            entries(&[("GEMINI_API_KEY", "kept-key"), ("MODE", "fast")])
        );
    }

    /// The value a CLI join forwards wins over the kept one, and an empty
    /// value it forwards is no value, so the kept one applies.
    #[test]
    fn the_forwarded_value_of_a_launch_variable_wins_over_the_kept_one() {
        let kept = forwarded(&[("GEMINI_API_KEY", "kept-key")])
            .launch_values()
            .clone();
        let brain = instance(&[], &["GEMINI_API_KEY"]);

        assert_eq!(
            instance_environment(
                &forwarded(&[("GEMINI_API_KEY", "joined-key")]),
                &kept,
                &brain
            ),
            entries(&[("GEMINI_API_KEY", "joined-key")])
        );
        assert_eq!(
            instance_environment(&forwarded(&[("GEMINI_API_KEY", "")]), &kept, &brain),
            entries(&[("GEMINI_API_KEY", "kept-key")])
        );
    }

    /// An instance gets each optional variable that has a value, forwarded or
    /// kept, and starts without one that has none or an empty one. An
    /// instance that does not name it never gets it.
    #[test]
    fn an_instance_takes_each_optional_variable_that_has_a_value() {
        let mut tool = instance(&[], &[]);
        tool.env_from_launch = LaunchVariables::required_and_optional(
            Vec::new(),
            vec![variable("GEMINI_API_KEY"), variable("OTHER_KEY")],
        )
        .unwrap();
        let both = [("GEMINI_API_KEY", "key"), ("OTHER_KEY", "other")];
        let kept = forwarded(&both).launch_values().clone();
        let none = LaunchValues::default();

        for (environment, kept, expected) in [
            (forwarded(&both), &none, &both[..]),
            (ForwardedEnv::default(), &kept, &both[..]),
            (
                forwarded(&[("OTHER_KEY", "joined")]),
                &kept,
                &[("GEMINI_API_KEY", "key"), ("OTHER_KEY", "joined")][..],
            ),
            (
                forwarded(&[("GEMINI_API_KEY", ""), ("OTHER_KEY", "other")]),
                &none,
                &[("OTHER_KEY", "other")][..],
            ),
            (ForwardedEnv::default(), &none, &[][..]),
        ] {
            assert_eq!(
                instance_environment(&environment, kept, &tool),
                entries(expected),
                "{environment:?}, {kept:?}"
            );
        }
        assert_eq!(
            instance_environment(&forwarded(&both), &kept, &instance(&[], &[])),
            entries(&[])
        );
    }

    /// With both sets in the shell of the launch, the brain takes the first
    /// set alone: the key of the provider reaches neither the brain nor an
    /// instance that names no launch variable.
    #[test]
    fn an_instance_takes_the_first_complete_set_of_its_any_of_alone() {
        let launch = hosted_brain::forwarded(&[
            ("PATH", "/usr/bin"),
            (BASE, "http://127.0.0.1:8000/v1"),
            (API_KEY, "api-key"),
            (PROVIDER_KEY, "provider-key"),
        ]);
        let kept = launch.launch_values().clone();

        assert_eq!(
            instance_environment(&launch, &kept, &hosted_brain::brain("brain_inst")),
            entries(&[
                ("PATH", "/usr/bin"),
                (BASE, "http://127.0.0.1:8000/v1"),
                (API_KEY, "api-key"),
            ])
        );
        assert_eq!(
            instance_environment(&launch, &kept, &instance(&[], &[])),
            entries(&[("PATH", "/usr/bin")])
        );
    }

    /// With the second set alone in the shell of the launch, the brain takes
    /// the second set.
    #[test]
    fn an_instance_takes_the_second_set_when_it_is_the_one_complete() {
        let launch =
            hosted_brain::forwarded(&[("PATH", "/usr/bin"), (PROVIDER_KEY, "provider-key")]);

        assert_eq!(
            instance_environment(
                &launch,
                launch.launch_values(),
                &hosted_brain::brain("brain_inst")
            ),
            entries(&[("PATH", "/usr/bin"), (PROVIDER_KEY, "provider-key")])
        );
    }

    /// A join through `robot_membership:v1` forwards nothing, so the brain
    /// it starts takes the set that the kept values complete: the set that
    /// the launch took.
    #[test]
    fn a_join_through_a_scope_takes_the_set_of_the_kept_values() {
        for (launch_shell, expected) in [
            (
                &[
                    (BASE, "base"),
                    (API_KEY, "api-key"),
                    (PROVIDER_KEY, "provider-key"),
                ][..],
                &[(BASE, "base"), (API_KEY, "api-key")][..],
            ),
            (
                &[(PROVIDER_KEY, "provider-key")][..],
                &[(PROVIDER_KEY, "provider-key")][..],
            ),
        ] {
            let kept = hosted_brain::values(launch_shell);
            assert_eq!(
                instance_environment(
                    &ForwardedEnv::default(),
                    &kept,
                    &hosted_brain::brain("brain_inst")
                ),
                entries(expected)
            );
        }
    }

    /// A CLI join takes the first set that its own shell holds complete,
    /// before a set of the kept values, also an earlier one: a join shell
    /// with the key of the provider alone gives the brain that key, and not
    /// the API that the launch kept.
    #[test]
    fn a_cli_join_takes_a_complete_set_of_its_own_shell_before_the_kept_values() {
        let kept_api = hosted_brain::values(&[(BASE, "kept-base"), (API_KEY, "kept-key")]);
        assert_eq!(
            instance_environment(
                &hosted_brain::forwarded(&[(PROVIDER_KEY, "joined-provider-key")]),
                &kept_api,
                &hosted_brain::brain("brain_inst")
            ),
            entries(&[(PROVIDER_KEY, "joined-provider-key")])
        );

        let kept_provider_key = hosted_brain::values(&[(PROVIDER_KEY, "kept-provider-key")]);
        assert_eq!(
            instance_environment(
                &hosted_brain::forwarded(&[(BASE, "joined-base"), (API_KEY, "joined-key")]),
                &kept_provider_key,
                &hosted_brain::brain("brain_inst")
            ),
            entries(&[(BASE, "joined-base"), (API_KEY, "joined-key")])
        );
    }

    /// Every value of a set comes from one source: a join shell that holds
    /// one variable of the set of the kept values adds nothing to it, so a
    /// key never reaches a base address that it was not given with. The
    /// join check refuses such a join shell before anything starts.
    #[test]
    fn a_set_never_takes_its_values_from_two_sources() {
        let kept_api = hosted_brain::values(&[(BASE, "kept-base"), (API_KEY, "kept-key")]);
        assert_eq!(
            instance_environment(
                &hosted_brain::forwarded(&[(API_KEY, "joined-key")]),
                &kept_api,
                &hosted_brain::brain("brain_inst")
            ),
            entries(&[(BASE, "kept-base"), (API_KEY, "kept-key")])
        );

        let kept_base = hosted_brain::values(&[(BASE, "kept-base")]);
        assert_eq!(
            instance_environment(
                &hosted_brain::forwarded(&[(API_KEY, "joined-key")]),
                &kept_base,
                &hosted_brain::brain("brain_inst")
            ),
            entries(&[])
        );
    }

    /// The plan of an instance carries what the launcher states for it: its
    /// arguments, and the rates of its topics, none when it states none.
    #[test]
    fn the_plan_of_an_instance_carries_the_rates_its_launcher_states() {
        let stated: config::rate::TopicRateOverrides =
            serde_json5::from_str(r#"[{ link_id: "arm", name: "joint_state", rate_hz: 250 }]"#)
                .expect("the rates of the launcher");
        let mut with_rates = instance(&[], &[]);
        with_rates.framework.topic_rates = Some(stated.clone());
        with_rates.arguments = serde_json5::from_str("{ fps: 30 }").expect("arguments");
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
            &instance(&[], &[]),
            None,
            config::runtime::ClockBinding::default(),
            config::runtime::SlotBindings::default(),
        );
        assert!(plain.topic_rates.is_empty());
    }
}
