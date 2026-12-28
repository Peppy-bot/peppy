use super::feedback::{publish_error, publish_stdout, spawn_feedback_forwarder};
use super::phases::{DrainOnCancel, run_phase};
use super::{NodeKey, PhaseGoal, PlannedDeployment};
use crate::services::action_loop::WorkStop;
use crate::services::node::{
    NodeAddActionContext, NodeBuildActionContext, NodeRunActionContext, calls_of, create_add_log,
    dispatch_node_add, find_call_circle, run_node_build_for_entity, run_node_run,
};
use crate::services::stack::action::StackChangeContext;
use crate::services::stack::{ChangeResult, attempt_failed, rejected};
use config::runtime::{ProducerRef, SlotBindings};
use core_node_api::encoding::{
    CallLink, LaunchFeedbackStep, NodeAddGoal, NodeAddResult, NodeBuildResult, NodeRunGoal,
    NodeRunResult,
};
use futures::FutureExt;
use node_stack::{ActionLog, Announcer};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Notify;

/// Adds one node on this machine, in process, answering with the add's
/// outcome and its log path: its result, or its failure.
pub(in crate::services::stack) async fn add_node_directly(
    ctx: &StackChangeContext,
    node_add_goal: NodeAddGoal,
) -> (ChangeResult<NodeAddResult>, Option<PathBuf>) {
    let log = match create_add_log(&ctx.peppy_dirs, &ctx.node_stack, &node_add_goal) {
        Ok(log) => log,
        Err(e) => return (Err(attempt_failed(e).into()), None),
    };

    let activity_notify = Arc::new(Notify::new());
    let (feedback_tx, forwarder_handle) = spawn_feedback_forwarder(
        &ctx.feedback_publisher,
        LaunchFeedbackStep::AddingNode,
        &ctx.log,
        Some(Arc::clone(&activity_notify)),
        None,
    );

    let action_context = NodeAddActionContext {
        node_stack: Arc::clone(&ctx.node_stack),
        messenger: ctx.messenger.clone(),
        bound_core_node: ctx.bound_core_node.clone(),
        core_instance_id: ctx.core_instance_id.clone(),
        peppy_dirs: ctx.peppy_dirs.clone(),
        relationships: ctx.relationships.clone(),
    };

    let log_for_timeout = log.clone();

    // Pinned here, at the one place the add's future is produced, so the
    // whole add pipeline lives on the heap and the phase wrappers below (and
    // this future) carry a pointer to it rather than its state. See
    // `run_phase_with_timeouts`.
    let result = run_phase(
        Box::pin(
            dispatch_node_add(
                node_add_goal,
                action_context,
                Announcer::new(log, feedback_tx),
            )
            .map(|added| added.map_err(WorkStop::Failed)),
        ),
        activity_notify,
        ctx.idle_timeouts.add,
        ctx.change_deadline,
        &ctx.cancellation,
        &log_for_timeout,
        LaunchFeedbackStep::AddingNode,
        Err,
        None,
    )
    .await;

    // Wait for feedback forwarder to drain.
    let _ = forwarder_handle.await;

    (result, Some(log_for_timeout.path()))
}

/// Builds one node the change added on this machine. Each line of its
/// output reaches the launch feedback as `[<name>:<tag>] <line>`: a machine
/// builds several nodes at once, and their lines interleave.
pub(in crate::services::stack) async fn build_node_directly(
    ctx: &StackChangeContext,
    phase: &PhaseGoal,
    node_name: String,
    node_tag: String,
    publish: Option<core_node_api::encoding::NodePublishRequest>,
) -> (ChangeResult<NodeBuildResult>, Option<PathBuf>) {
    let log = match ActionLog::for_build(
        &ctx.peppy_dirs,
        ctx.node_stack.log_exporter().clone(),
        &node_name,
        &node_tag,
        Some(&phase.launch_id),
    ) {
        Ok(log) => log,
        Err(e) => return (Err(attempt_failed(e).into()), None),
    };
    let log_path = log.path();

    let activity_notify = Arc::new(Notify::new());
    let (feedback_tx, forwarder_handle) = spawn_feedback_forwarder(
        &ctx.feedback_publisher,
        LaunchFeedbackStep::BuildingNode,
        &ctx.log,
        Some(Arc::clone(&activity_notify)),
        Some(format!("{node_name}:{node_tag}")),
    );

    let action_context = NodeBuildActionContext {
        node_stack: Arc::clone(&ctx.node_stack),
        peppy_dirs: ctx.peppy_dirs.clone(),
    };

    // The checks of a publish that need no network: the coordinator checked
    // the repository and the version for the whole change, so what they can
    // refuse here is the node itself.
    let publish = match publish {
        Some(request) => {
            let entity = ctx.node_stack.find(&node_name, &node_tag);
            let checked = entity
                .ok_or_else(|| format!("node `{node_name}:{node_tag}` is not in the node stack"));
            match checked.and_then(|entity| {
                let entity = entity.read();
                crate::services::node::publish::check_target(
                    &request,
                    ctx.node_stack.publish_settings(),
                    entity.config(),
                    entity.pulled_from(),
                )
                .map_err(|failure| failure.message().to_owned())
            }) {
                Ok(target) => Some(target),
                Err(reason) => return (Err(attempt_failed(reason).into()), Some(log.path())),
            }
        }
        None => None,
    };

    let log_for_timeout = log.clone();

    let result = run_phase(
        Box::pin(run_node_build_for_entity(
            node_name.clone(),
            node_tag.clone(),
            phase.rebuild,
            publish,
            action_context,
            Announcer::new(log, feedback_tx),
        )),
        activity_notify,
        ctx.idle_timeouts.build,
        ctx.change_deadline,
        &ctx.cancellation,
        &log_for_timeout,
        LaunchFeedbackStep::BuildingNode,
        Err,
        None,
    )
    .await;

    let _ = forwarder_handle.await;

    (result, Some(log_path))
}

/// Starts one instance on this machine, in process, answering with the
/// start's outcome and its log path: its result, or its failure.
pub(in crate::services::stack) async fn start_node_directly(
    ctx: &StackChangeContext,
    node_run_goal: NodeRunGoal,
    log: ActionLog,
) -> (ChangeResult<NodeRunResult>, Option<PathBuf>) {
    let log_path = log.path();
    let activity_notify = Arc::new(Notify::new());
    let (feedback_tx, _forwarder_handle) = spawn_feedback_forwarder(
        &ctx.feedback_publisher,
        LaunchFeedbackStep::RunningNode,
        &ctx.log,
        Some(Arc::clone(&activity_notify)),
        None,
    );

    let action_context = NodeRunActionContext {
        node_stack: Arc::clone(&ctx.node_stack),
        messenger: ctx.messenger.clone(),
        core_node_name: ctx.bound_core_node.clone(),
        caller_instance_id: ctx.core_instance_id.clone(),
        node_startup_timeout: ctx.timeouts.node_startup,
        default_setup_timeout: ctx.timeouts.default_setup,
        peppy_dirs: ctx.peppy_dirs.clone(),
        health_monitor: ctx.timeouts.health_monitor,
        restart_backoff: ctx.timeouts.restart_backoff,
        daemon_defaults: ctx.daemon_defaults.clone(),
        shutdown_token: ctx.shutdown_token.clone(),
        topic_monitoring: ctx.topic_monitoring.clone(),
        relationships: ctx.relationships.clone(),
        slice_ownership: Arc::clone(&ctx.slice_ownership),
    };

    let log_for_timeout = log.clone();

    // Token triggered by `run_phase_with_timeouts` on idle/max timeout and by
    // a cancel of the change; observed inside `run_node_run` to give up a half-started
    // node instance (its cooperative stop after the ready signal, else a kill
    // of its process group, then the removal of its `Starting` entry) before
    // we return the failure.
    let run_cancel_token = ctx.cancellation.child_token();
    let give_up = DrainOnCancel {
        token: run_cancel_token.clone(),
        budget: crate::services::node::start_give_up_budget(ctx.node_stack.shutdown_grace()),
    };

    // Assemble here, from the daemon's own state, exactly as the action-server
    // path does. The launch never builds a config it hands to something else.
    let runtime_config =
        match crate::services::node::assemble_runtime_config(&node_run_goal, &action_context).await
        {
            Ok(config) => config,
            Err(reason) => return (Err(rejected(reason).into()), Some(log_path)),
        };

    let result = run_phase(
        Box::pin(run_node_run(
            node_run_goal,
            runtime_config,
            action_context,
            feedback_tx,
            log,
            ctx.core_instance_id.clone(),
            run_cancel_token.clone(),
        )),
        activity_notify,
        ctx.idle_timeouts.run,
        ctx.change_deadline,
        &ctx.cancellation,
        &log_for_timeout,
        LaunchFeedbackStep::RunningNode,
        Err,
        Some(give_up),
    )
    .await;

    // Don't await _forwarder_handle: the node process is still running and
    // output readers keep the internal channel alive.

    (result, Some(log_path))
}

/// Launch failure path: tear down whatever partial stack got started and clear
/// it, then return the stop. A launch replaces the previous stack by tearing
/// it down at the clear step, so on a failure or a cancel there is nothing to
/// roll back to; the honest end state is an empty stack rather than orphaned
/// half-started instances.
pub(in crate::services::stack) async fn fail_and_clear_stack(
    ctx: &StackChangeContext,
    stop: WorkStop,
    participants: &[String],
) -> WorkStop {
    let line = match &stop {
        WorkStop::Failed(failure) => format!("{} failed: {}", ctx.action, failure.message()),
        WorkStop::Cancelled(failure) => {
            format!("{} stopped at a cancel: {}", ctx.action, failure.message())
        }
    };
    publish_error(ctx, line.clone(), LaunchFeedbackStep::LauncherStep).await;

    teardown_and_reset_stack(ctx, &line).await;
    // Every machine this launch touched gets the same treatment, and is named
    // while it happens. A federated failure that cleaned up only the
    // coordinator would leave half a topology running on machines the operator
    // never typed the name of.
    super::federated::clear_participant_slices(ctx, participants).await;

    stop
}

/// The bound producers of every consumer instance's slots, keyed by
/// `consumer_instance_id` and then by the consumer's manifest `link_id`, as
/// the launcher's binding validator resolves them. Every declared slot of an
/// instance appears: a `zero_or_more` slot with no binding and a vacant
/// `zero_or_one` slot appear with an empty set.
type ResolvedSlotBindings = BTreeMap<String, SlotBindings>;

/// A plan whose dependencies, slot bindings, pairings and observations the
/// launcher's validators accepted, with the order its nodes start in.
pub(in crate::services::stack) struct ValidatedPlan {
    /// Every planned node in a stable dependency order: producers before
    /// their consumers, and the nodes that are ready together in plan order.
    pub(in crate::services::stack) ordered: Vec<NodeKey>,
    pub(in crate::services::stack) slot_bindings: ResolvedSlotBindings,
    pub(in crate::services::stack) pairings: Vec<daemon_config::launcher::PlannedPairing>,
    pub(in crate::services::stack) observations: Vec<daemon_config::launcher::PlannedObservation>,
}

/// Validates dependencies and computes a stable topological order.
pub(in crate::services::stack) async fn validate_and_order_dependencies(
    ctx: &StackChangeContext,
    planned: &[PlannedDeployment],
    placements: &daemon_config::launcher::Placements,
    copies: &daemon_config::launcher::CopyMembership,
    clocks: &daemon_config::launcher::ResolvedClocks,
) -> Result<ValidatedPlan, String> {
    let root_config = ctx.node_stack.root().read().config().clone();
    publish_stdout(
        ctx,
        "Validating dependencies",
        LaunchFeedbackStep::LauncherStep,
    )
    .await;

    let root_key = NodeKey::new(
        root_config.manifest.name.as_str(),
        root_config.manifest.tag.as_str(),
    );

    let mut configs_by_key: HashMap<NodeKey, &config::node::NodeConfig> = HashMap::new();
    configs_by_key.insert(root_key.clone(), &root_config);
    for item in planned {
        configs_by_key.insert(item.key(), &item.config);
    }

    let planned_keys: HashSet<NodeKey> = planned.iter().map(PlannedDeployment::key).collect();

    // Validate all dependencies exist and expose the required interfaces.
    // An empty-admitting slot's dependency may be missing from the plan
    // entirely; the binding validation below still decides slot coverage.
    let dependency_errors: Vec<config::ParsingError> = planned
        .iter()
        .flat_map(|item| {
            config::node::validate_dependency_specs(
                &item.config.manifest,
                &item.config.interfaces,
                &item.node_name,
                &item.node_tag,
                config::node::MissingDependencyPolicy::AllowAbsentWhenSlotAdmitsEmpty,
                |name, tag| {
                    configs_by_key
                        .get(&NodeKey::new(name, tag))
                        .map(|config| (*config).clone())
                },
            )
        })
        .collect();

    if !dependency_errors.is_empty() {
        let msg = daemon_config::format_bulleted(&dependency_errors);
        publish_error(ctx, msg.clone(), LaunchFeedbackStep::LauncherStep).await;
        return Err(msg);
    }

    // The root entity stays in the stack across launches (teardown_and_reset_stack
    // preserves it), so its instance_id must participate in stack-wide uniqueness
    // checks. Synthesize a single-instance DeploymentInstance for it, but pass
    // `depends_on: None` in the binding item below so the per-instance binding
    // rules treat the root as inert (no declared slots, so the every-slot-bound
    // rule never fires on it) and only
    // check_stack_wide_instance_id_uniqueness (which reads name/tag/instance_id)
    // acts on it. Forwarding the root's real depends_on would pit rule 5 against
    // the synthesized instance's empty bindings and reject a launch whose root
    // already resolved its slots at its own spawn. The root's real `implements`
    // IS forwarded: it only says which contract slots of other nodes the root
    // can satisfy, so it never makes the root itself less inert.
    let root_instance_id_str = ctx
        .node_stack
        .root()
        .read()
        .instances()
        .first()
        .map(|inst| inst.instance_id().as_str().to_owned());
    let root_instances: Vec<daemon_config::launcher::DeploymentInstance> = root_instance_id_str
        .and_then(|id_str| config::runtime::Name::new(id_str).ok())
        .map(daemon_config::launcher::DeploymentInstance::empty)
        .into_iter()
        .collect();

    let mut binding_items: Vec<daemon_config::launcher::BindingValidationItem<'_>> = planned
        .iter()
        .map(|p| daemon_config::launcher::BindingValidationItem {
            node_name: &p.node_name,
            node_tag: &p.node_tag,
            instances: &p.deployment.instances,
            depends_on: p.config.manifest.depends_on.as_ref(),
            implements: &p.config.manifest.implements,
            emitted_topics: p.config.interfaces.emitted_topics(),
            addressing: &p.addressing,
        })
        .collect();
    if !root_instances.is_empty() {
        binding_items.push(daemon_config::launcher::BindingValidationItem {
            node_name: root_config.manifest.name.as_str(),
            node_tag: root_config.manifest.tag.as_str(),
            instances: &root_instances,
            depends_on: None,
            implements: &root_config.manifest.implements,
            emitted_topics: root_config.interfaces.emitted_topics(),
            addressing: daemon_config::launcher::SETS_READ_WHOLE,
        });
    }
    // Pairing and observation share one item list, each reading its own slot
    // list off it. Every instance of the plan is validated as one stack,
    // the ones already running included; a join keeps the pairs and
    // observations that involve its new instances.
    let pairing_items: Vec<daemon_config::launcher::PairingValidationItem<'_>> = planned
        .iter()
        .map(|p| daemon_config::launcher::PairingValidationItem {
            node_name: &p.node_name,
            node_tag: &p.node_tag,
            instances: &p.deployment.instances,
            pairing_deps: p
                .config
                .manifest
                .depends_on
                .as_ref()
                .map_or_default(|d| d.pairings.as_slice()),
            observer_deps: p
                .config
                .manifest
                .depends_on
                .as_ref()
                .map_or_default(|d| d.pairing_observers.as_slice()),
            preexisting: false,
        })
        .collect();
    let validated = daemon_config::launcher::validate_link_plan(
        &binding_items,
        &pairing_items,
        &daemon_config::launcher::AlreadyPairedSlots::new(),
        // The plan holds every endpoint of the stack, so nothing is covered
        // outside the validator's view.
        &daemon_config::launcher::ExternallyCoveredSlots::new(),
        placements,
        copies,
        clocks,
    );
    if !validated.errors.is_empty() {
        let msg = daemon_config::format_bulleted(&validated.errors);
        publish_error(ctx, msg.clone(), LaunchFeedbackStep::LauncherStep).await;
        return Err(msg);
    }
    let calls = planned_calls(planned, placements, &validated.slot_bindings);
    if let Some(circle) = find_call_circle(&calls) {
        let msg = circle.to_string();
        publish_error(ctx, msg.clone(), LaunchFeedbackStep::LauncherStep).await;
        return Err(msg);
    }

    // Build the dependency graph for topological ordering.
    let mut deps_for: HashMap<NodeKey, HashSet<NodeKey>> = HashMap::new();
    for item in planned {
        let dependant_key = item.key();
        let mut deps = HashSet::new();
        for spec in config::node::collect_dependency_specs(&item.config) {
            let dep_key = NodeKey::new(&spec.node_name, &spec.node_tag);
            if dep_key != root_key && planned_keys.contains(&dep_key) {
                deps.insert(dep_key);
            }
        }
        deps_for.insert(dependant_key, deps);
    }

    // Stable topological sort using original plan order as tie-breaker.
    let ordered = topological_sort(planned, &deps_for)?;

    publish_stdout(
        ctx,
        format!(
            "Dependency order: {}",
            ordered
                .iter()
                .map(NodeKey::label)
                .collect::<Vec<_>>()
                .join(" -> ")
        ),
        LaunchFeedbackStep::LauncherStep,
    )
    .await;

    Ok(ValidatedPlan {
        ordered,
        slot_bindings: validated.slot_bindings,
        pairings: validated.planned_pairings,
        observations: validated.planned_observations,
    })
}

/// The calls that the instances of `planned` make over `bindings`, each on the
/// machine where `placements` puts it.
fn planned_calls(
    planned: &[PlannedDeployment],
    placements: &daemon_config::launcher::Placements,
    bindings: &ResolvedSlotBindings,
) -> Vec<CallLink> {
    planned
        .iter()
        .flat_map(|item| {
            let instances = item.deployment.instances.iter();
            instances.map(move |instance| (item, instance.instance_id.as_str()))
        })
        .filter_map(|(item, id)| Some((item, id, bindings.get(id)?)))
        .flat_map(|(item, id, bindings)| {
            let caller = ProducerRef::new(placements.of(id), id);
            calls_of(&caller, &item.config, bindings)
        })
        .collect()
}

/// Perform a stable topological sort.
fn topological_sort(
    planned: &[PlannedDeployment],
    deps_for: &HashMap<NodeKey, HashSet<NodeKey>>,
) -> Result<Vec<NodeKey>, String> {
    let mut in_degree: HashMap<NodeKey, usize> = HashMap::new();
    let mut dependents: HashMap<NodeKey, Vec<NodeKey>> = HashMap::new();

    for key in planned.iter().map(PlannedDeployment::key) {
        in_degree.entry(key.clone()).or_insert(0);
        dependents.entry(key).or_default();
    }

    for (dependant, deps) in deps_for {
        in_degree.insert(dependant.clone(), deps.len());
        for dep in deps {
            dependents
                .entry(dep.clone())
                .or_default()
                .push(dependant.clone());
        }
    }

    let order_index: HashMap<NodeKey, usize> = planned
        .iter()
        .enumerate()
        .map(|(idx, p)| (p.key(), idx))
        .collect();

    let mut ready: Vec<NodeKey> = in_degree
        .iter()
        .filter(|(_, deg)| **deg == 0)
        .map(|(k, _)| k.clone())
        .collect();
    ready.sort_by_key(|k| order_index.get(k).copied().unwrap_or(usize::MAX));

    let mut queue: VecDeque<NodeKey> = ready.into();
    let mut ordered: Vec<NodeKey> = Vec::new();

    while let Some(node) = queue.pop_front() {
        ordered.push(node.clone());
        let Some(children) = dependents.get(&node) else {
            continue;
        };
        for child in children {
            if let Some(deg) = in_degree.get_mut(child) {
                *deg = deg.saturating_sub(1);
                if *deg == 0 {
                    queue.push_back(child.clone());
                }
            }
        }
        // Keep stable ordering when multiple nodes become ready at once.
        let mut drained: Vec<NodeKey> = queue.drain(..).collect();
        drained.sort_by_key(|k| order_index.get(k).copied().unwrap_or(usize::MAX));
        queue = drained.into();
    }

    if ordered.len() != planned.len() {
        let mut remaining: Vec<String> = in_degree
            .into_iter()
            .filter(|(_, deg)| *deg > 0)
            .map(|(k, _)| k.label())
            .collect();
        remaining.sort();
        let msg = format!(
            "unable to resolve dependency order (cycle suspected). Remaining nodes: {}",
            remaining.join(", ")
        );
        return Err(msg);
    }

    Ok(ordered)
}

/// Stops the currently-running stack and clears it, and drops the record of
/// its launch for `cause`, which ends every lease.
///
/// Cooperatively shuts down every running instance, force-killing the process
/// group of any straggler, before dropping them from the stack, so a relaunch
/// never orphans the previous stack's processes. Also reused by the launch
/// failure path to tear down a partial new stack. Infallible.
pub(in crate::services::stack) async fn teardown_and_reset_stack(
    ctx: &StackChangeContext,
    cause: &str,
) {
    crate::services::stack::state::drop_active_launch(&ctx.slice_ownership, cause);
    publish_stdout(
        ctx,
        "Stopping current node stack",
        LaunchFeedbackStep::LauncherStep,
    )
    .await;
    crate::services::stack::clear_stack_slice(
        &ctx.messenger,
        &ctx.bound_core_node,
        &ctx.core_instance_id,
        &ctx.node_stack,
        &ctx.relationships,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::stack::fixtures::planned_deployment;

    /// The size of the future a function returns, from the function item
    /// alone: nothing is constructed or run.
    fn future_size<'a, F>(_: impl FnOnce(&'a StackChangeContext, NodeAddGoal) -> F) -> usize
    where
        F: Future,
    {
        size_of::<F>()
    }

    /// The most the per-node add future of a launch or a join may occupy.
    /// The add pipeline it drives (`dispatch_node_add` and everything
    /// beneath) is boxed at the call site, so this future holds the log
    /// handles, the feedback forwarder and a pointer to that pipeline, and
    /// its size is a property of `add_node_directly` alone. A future over the
    /// budget means the pipeline, or another large future, is inlined into
    /// it again, which is what the guard refuses: a launch or join task polls
    /// this future nested inside the stack change, the group and the phase
    /// wrappers, on one worker thread's stack.
    const ADD_NODE_DIRECTLY_FUTURE_BUDGET: usize = 32 * 1024;

    #[test]
    fn add_node_directly_future_stays_within_budget() {
        let size = future_size(add_node_directly);
        // Visible under `--nocapture`, so the budget can be calibrated against
        // the number a given toolchain produces.
        eprintln!("add_node_directly future: {size} bytes");
        assert!(
            size <= ADD_NODE_DIRECTLY_FUTURE_BUDGET,
            "add_node_directly's future is {size} bytes, over the {ADD_NODE_DIRECTLY_FUTURE_BUDGET} byte budget: \
             the add pipeline must be pinned on the heap before it enters the phase wrappers"
        );
    }

    /// The start order of a plan that lists `plan` in that order, where each
    /// `(node, deps)` pair makes `node` wait for every node of `deps`.
    fn start_order(plan: &[&str], deps: &[(&str, &[&str])]) -> Result<Vec<String>, String> {
        let planned: Vec<PlannedDeployment> = plan
            .iter()
            .map(|name| planned_deployment(name, &[]))
            .collect();
        let mut deps_for: HashMap<NodeKey, HashSet<NodeKey>> = planned
            .iter()
            .map(|item| (item.key(), HashSet::new()))
            .collect();
        for (node, node_deps) in deps {
            deps_for.insert(
                NodeKey::new(*node, "v1"),
                node_deps
                    .iter()
                    .map(|dep| NodeKey::new(*dep, "v1"))
                    .collect(),
            );
        }
        topological_sort(&planned, &deps_for)
            .map(|ordered| ordered.iter().map(NodeKey::label).collect())
    }

    /// A node starts after every node it depends on, and the nodes that are
    /// ready together start in the order the plan lists them, whatever order
    /// that is.
    #[test]
    fn a_node_starts_after_its_dependencies_and_ready_nodes_follow_the_plan() {
        let order = start_order(
            &["dashboard", "planner", "camera", "driver"],
            &[
                ("dashboard", &["planner", "camera"]),
                ("planner", &["driver"]),
                ("camera", &["driver"]),
            ],
        );

        assert_eq!(
            order.unwrap(),
            ["driver:v1", "planner:v1", "camera:v1", "dashboard:v1"]
        );
    }

    /// A node that becomes ready starts before a ready node the plan lists
    /// after it, even when that node was ready first.
    #[test]
    fn a_node_that_becomes_ready_takes_its_plan_place_among_the_ready_nodes() {
        let order = start_order(
            &["arm_controller", "camera", "arm_driver", "viewer"],
            &[("arm_controller", &["arm_driver"]), ("viewer", &["camera"])],
        );

        assert_eq!(
            order.unwrap(),
            [
                "camera:v1",
                "arm_driver:v1",
                "arm_controller:v1",
                "viewer:v1"
            ]
        );
    }

    /// Nodes that wait for each other never become ready, and the refusal
    /// names each of them in sorted order, leaving out the nodes that
    /// started.
    #[test]
    fn a_dependency_cycle_is_refused_naming_the_nodes_left_waiting() {
        let order = start_order(
            &["planner", "driver", "camera"],
            &[("planner", &["driver"]), ("driver", &["planner"])],
        );

        assert_eq!(
            order.unwrap_err(),
            "unable to resolve dependency order (cycle suspected). Remaining nodes: driver:v1, \
             planner:v1"
        );
    }
}
