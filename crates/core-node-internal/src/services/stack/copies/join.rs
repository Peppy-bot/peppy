//! Adding one copy to the running stack: composing it against the launch,
//! reserving the machines it touches, adding and starting its nodes, and
//! undoing exactly the stages it reached when any of that fails.

use super::super::action::StackChangeContext;
use super::super::container_mounts::{
    LocalMounts, hosts_container_nodes, prepare_local_container_mounts,
};
use super::super::launch::clock::plan_clocks;
use super::super::launch::feedback::publish_stdout;
use super::super::launch::nodes::add_nodes_to_stack;
use super::super::launch::orchestrate::{ValidatedPlan, validate_and_order_dependencies};
use super::super::launch::planned_instance_ids;
use super::super::launch::preflight::preflight_change;
use super::super::launch::start::start_node_instances;
use super::super::launch::watchers::{lifecycle_watchers, watchers_replacing};
use super::super::launch::{
    HostedNode, JoinScope, PhaseChange, PhaseGoal, UnresolvedAdd, check_planned_daemon_scopes,
    federated,
};
use super::super::offered_parts::check_offered_parts;
use super::super::state::{ActiveLaunch, StackCopy, copy_in_start_order};
use super::super::{
    ChangeEnd, ChangeResult, STACK_QUERY_TIMEOUT, attempt_failed, peer_failure, rejected,
};
use super::{
    change_active_launch,
    changed_slots::{
        Change, changed_slots, deliver_sets, grow_or_restore, holds_any, is_added_by, whole_sets,
    },
    live::{LiveCheck, check_hosts_live, check_live_stack, live_machines, node_info_on},
    plan::{ResolvedJoin, join_dependencies, selected_instances},
    remove::stop_copy_on_live_machines,
};
use crate::services::action_loop::WorkStop;
use crate::services::node::common::panic_message;
use crate::services::response::rephrased;
use config::runtime::ProducerRef;
use core_node_api::encoding::{
    InstanceEndpoints, LaunchFeedbackStep, LaunchResult, NodeAddLogEntry, NodeBuildLogEntry,
    NodeLogs, NodeRunLogEntry, StackJoinGoal,
};
use daemon_config::daemon_interface::robot_leases::ChangeKind;
use daemon_config::launcher::{CopyMembership, ScopeCheck};
use futures::FutureExt;
use std::{collections::HashMap, panic::AssertUnwindSafe};

/// Adds the copy `goal` names to the running stack and records it with the
/// launch, whatever the outcome: a failed join, and a join a cancel stopped,
/// roll back to the record it started from.
pub(in crate::services::stack) async fn join(
    goal: StackJoinGoal,
    ctx: StackChangeContext,
) -> ChangeEnd {
    let mut logs = JoinLogs::default();
    let robot = goal.copy.name.as_str();
    let outcome = change_active_launch(
        &ctx,
        async |active| join_inner(&goal, active, &ctx, &mut logs).boxed().await,
        |book| {
            book.note(ChangeKind::Join, robot);
            book.lease_joined(Some(&ctx.client), robot);
        },
    )
    .await;
    ChangeEnd {
        node_logs: NodeLogs {
            node_add_logs: logs.add,
            node_build_logs: logs.build,
            node_run_logs: logs.run,
        },
        outcome: outcome.map(|()| LaunchResult::new(logs.endpoints)),
    }
}

/// What the join's node phases produced: the log of every add, build and
/// run, the endpoints of every started instance that serves one, and the
/// nodes whose add on a peer outlived its budget.
#[derive(Default)]
struct JoinLogs {
    add: Vec<NodeAddLogEntry>,
    build: Vec<NodeBuildLogEntry>,
    run: Vec<NodeRunLogEntry>,
    endpoints: Vec<InstanceEndpoints>,
    unresolved: Vec<UnresolvedAdd>,
}

/// How far a join got, so its rollback undoes what happened and nothing
/// more.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum JoinStage {
    /// No machine has changed.
    Planned,
    /// The participants were asked to hold this launch's slice and every
    /// source points at its new watchers.
    SlicesBegun,
    /// Node entities were being added; the add logs say which landed.
    NodesAdding,
    /// Instances were being started, their observers registered.
    InstancesStarting,
}

/// What a rollback has to undo, given how far the join got. Each step
/// belongs to the stage that did the work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RollbackPlan {
    stops_instances: bool,
    removes_added_nodes: bool,
    clears_slices: bool,
}

impl JoinStage {
    fn rollback_plan(self) -> RollbackPlan {
        RollbackPlan {
            stops_instances: self >= Self::InstancesStarting,
            removes_added_nodes: self >= Self::NodesAdding,
            clears_slices: self >= Self::SlicesBegun,
        }
    }
}

/// Composes the copy, reserves the machines it touches, checks the
/// instances it depends on are live, then adds, builds and starts its nodes.
/// A failure undoes what the stage it reached did and restores the record.
async fn join_inner(
    goal: &StackJoinGoal,
    active: &mut ActiveLaunch,
    ctx: &StackChangeContext,
    logs: &mut JoinLogs,
) -> ChangeResult<()> {
    let ResolvedJoin {
        combined,
        planned,
        placements,
        new_ids,
        copy_core_node,
        copy,
        resolved,
    } = ResolvedJoin::resolve(ctx, active, goal).await?;
    let grown_slots = changed_slots(&copy, &planned, Change::Join).map_err(rejected)?;
    let live = live_machines(ctx, &placements).await?;
    check_hosts_live(&copy.name, &grown_slots, &placements, &live)?;
    // A join follows the domains the stack already publishes: its known
    // lifetimes go in, so a copy binding to a running simulation reads the
    // clock that simulation is already supplying.
    let (clocks, incarnations) =
        plan_clocks(&combined, &placements, &active.clocks).map_err(rejected)?;
    let copies = CopyMembership::of(active.copy_records().chain([&copy]));
    check_planned_daemon_scopes(&active.prepared, &planned, &copies, ScopeCheck::Join)
        .map_err(rejected)?;
    let ValidatedPlan {
        ordered,
        slot_bindings: bindings,
        pairings,
        observations,
    } = validate_and_order_dependencies(ctx, &planned, &placements, &copies, &clocks)
        .await
        .map_err(rejected)?;
    let grown_sets = whole_sets(&grown_slots, &bindings, &observations);
    let watchers = lifecycle_watchers(&observations, &placements, planned_instance_ids(&planned))
        .map_err(rejected)?;
    // The instances supplying the clocks this join reads take part in it: a
    // copy cannot bind to a domain whose publisher is not there to supply it.
    let clock_publishers: Vec<config::runtime::Name> = clocks
        .simulated()
        .filter(|(instance, _)| clocks.of(instance).is_publisher())
        .filter_map(|(instance, _)| config::runtime::Name::new(instance).ok())
        .collect();
    let required_ids = join_dependencies(&planned, &new_ids, &clock_publishers);
    // The machines of the instances whose sets grow are reserved too: the
    // grown sets are delivered there once the copy runs.
    let touched = selected_instances(&planned, |instance| {
        required_ids.contains(instance.instance_id.as_str())
            || holds_any(&grown_slots, &instance.instance_id)
    });
    // A cancel before the reservations stops the join while it has cost
    // nothing.
    ctx.stop_if_cancelled()?;
    let change = preflight_change(
        ctx,
        &active.launch_id,
        &touched,
        &placements,
        Some(&live),
        None,
    )
    .await?;
    let participants = change.reserved.core_nodes();
    let delta: HashMap<_, _> = selected_instances(&planned, |instance| {
        new_ids.contains(instance.instance_id.as_str())
    })
    .into_iter()
    .map(|item| (item.key(), item))
    .collect();
    // `copy` is held past the record's move into the launch: a failed
    // delivery puts the sets this copy's instances joined back the way they
    // were.
    let record = StackCopy {
        record: copy_in_start_order(copy.clone(), &planned, &ordered),
        core_node: copy_core_node,
    };
    let joined = joined_line(&goal.copy.name, &copy.option, &record, &placements);
    let phase = PhaseGoal {
        launch_id: active.launch_id.clone(),
        rebuild: false,
        publish: None,
    };
    let previous = active.clone();
    // Set once the machines start changing: from then on a failure has
    // something to roll back.
    let mut scope: Option<JoinScope> = None;
    let mut stage = JoinStage::Planned;
    let operation = async {
        let found = check_live_stack(
            ctx,
            LiveCheck {
                active,
                touched: &touched,
                placements: &placements,
                participants: &participants,
                new_ids: &new_ids,
                required_ids: &required_ids,
                grown_slots: &grown_slots,
            },
        )
        .await?;
        // The last check before the first step that changes a machine: a
        // cancel here still leaves every stack as it was.
        ctx.stop_if_cancelled()?;
        prepare_local_container_mounts(
            ctx,
            hosts_container_nodes(delta.values(), &placements, &ctx.bound_core_node),
            change
                .mounts
                .get(&ctx.bound_core_node)
                .cloned()
                .unwrap_or_default(),
            if crate::services::stack::holds_nodes(&ctx.node_stack) {
                LocalMounts::AddedToRunningStack
            } else {
                LocalMounts::WholeStack
            },
        )
        .await
        .map_err(attempt_failed)?;
        let planned_nodes = delta
            .values()
            .flat_map(|item| {
                item.deployment.instances.iter().map(|instance| HostedNode {
                    node: item.key(),
                    core_node: placements
                        .core_node_of(instance.instance_id.as_str())
                        .clone(),
                })
            })
            .collect();
        let scope: &mut JoinScope = scope.insert(JoinScope {
            name: goal.copy.name.clone(),
            copy: record.clone(),
            live: live.clone(),
            copies: copies.clone(),
            existing_nodes: found.reusable,
            planned_nodes,
            fresh_hosts: found.fresh_hosts,
            participants: participants.clone(),
            placements: placements.clone(),
            restored_watchers: watchers_replacing(&watchers, &previous.watchers),
        });
        stage = JoinStage::SlicesBegun;
        federated::begin_participant_slices(
            ctx,
            &phase.launch_id,
            &participants,
            &change.mounts,
            &watchers,
            &placements,
            federated::SliceBegin::Append,
        )
        .await
        .map_err(|refusal| {
            // A machine that refused kept its own stack and takes no
            // watchers; the rollback clears the fresh machines that took
            // the slice and re-points the rest.
            scope.fresh_hosts = refusal.holders_among(&scope.fresh_hosts);
            scope.participants = refusal.holders_among(&scope.participants);
            refusal.failure
        })?;
        ctx.stop_if_cancelled()?;
        active.flat = combined;
        active.planned = planned;
        active.resolved.extend(resolved);
        active.placements = placements.clone();
        active.clocks = incarnations;
        active.resolved_clocks = clocks.clone();
        active.watchers = watchers;
        active.copies.insert(goal.copy.name.clone(), record);
        stage = JoinStage::NodesAdding;
        add_nodes_to_stack(
            ctx,
            &phase,
            PhaseChange::Join(scope),
            &ordered,
            &delta,
            &placements,
            &mut logs.add,
            &mut logs.build,
            &mut logs.unresolved,
            &mut Vec::new(),
        )
        .await?;
        let pairings: Vec<_> = pairings
            .into_iter()
            .filter(|pair| {
                new_ids.contains(&pair.a.instance_id) || new_ids.contains(&pair.b.instance_id)
            })
            .collect();
        let observations: Vec<_> = observations
            .into_iter()
            .filter(|observation| new_ids.contains(&observation.observer_instance_id))
            .collect();
        stage = JoinStage::InstancesStarting;
        start_node_instances(
            ctx,
            &phase,
            PhaseChange::Join(scope),
            &ordered,
            &delta,
            &mut logs.run,
            &mut logs.endpoints,
            &bindings,
            &pairings,
            &observations,
            &active.watchers,
            &placements,
            &clocks,
            active.flat.framework.restart,
            &active.launch_values,
        )
        .await?;
        let added = |instance: &str, slot: &str, producer: &ProducerRef| {
            new_ids.contains(instance) || is_added_by(&copy, instance, slot, producer)
        };
        check_offered_parts(
            ctx.relationships.contract_links(),
            &active.planned,
            &bindings,
            added,
        )
        .await
        .map_err(attempt_failed)?;
        // A set that did not reach its instance fails the join, and the sets
        // that did reach theirs go back to what they held before the copy.
        grow_or_restore(
            |sets| deliver_sets(ctx, &phase.launch_id, &placements, sets),
            grown_sets,
            &copy,
        )
        .await
        .map_err(|reason| attempt_failed(reason).into())
    };
    let outcome: ChangeResult<()> = AssertUnwindSafe(operation)
        .catch_unwind()
        .await
        .unwrap_or_else(|panic| {
            Err(attempt_failed(format!("join failed: {}", panic_message(&*panic))).into())
        });
    let outcome = match (outcome, scope) {
        (Err(error), Some(scope)) => {
            match rollback_join(ctx, &scope, stage, logs, previous, active).await {
                Ok(()) => Err(error),
                Err(cleanup) => {
                    let message = format!(
                        "{}; {}",
                        error.failure().message(),
                        cleanup.failure().message()
                    );
                    Err(error.rephrased(message))
                }
            }
        }
        (other, _) => other,
    };
    change.reserved.release().await;
    outcome?;
    publish_stdout(ctx, joined, LaunchFeedbackStep::LauncherStep).await;
    Ok(())
}

/// The line a join ends with: the copy, its option and its machine, then the
/// words that add it again, as `stack list` prints them.
fn joined_line(
    name: &config::runtime::CopyName,
    option: &str,
    record: &StackCopy,
    placements: &daemon_config::launcher::Placements,
) -> String {
    let words = record.words(placements);
    let line = format!(
        "Copy `{name}` of `{option}` joined on `{}`",
        record.core_node
    );
    if words.is_empty() {
        line
    } else {
        format!("{line}: {words}")
    }
}

/// Undoes what the failed join's stage did: stops what it started, removes
/// the nodes it added and the nodes a peer holds for an add that outlived
/// its budget, puts every machine's sources back on their previous
/// watchers, clears the machines that held nothing before it, hands the
/// time source its previous participants, and restores the record it
/// started from. A cleanup that fails leaves the copy recorded, so `stack
/// remove` can retry it.
async fn rollback_join(
    ctx: &StackChangeContext,
    scope: &JoinScope,
    stage: JoinStage,
    logs: &JoinLogs,
    previous: ActiveLaunch,
    active: &mut ActiveLaunch,
) -> ChangeResult<()> {
    let launch_id = &previous.launch_id;
    let plan = stage.rollback_plan();
    let cleanup = async {
        if plan.stops_instances {
            stop_copy_on_live_machines(ctx, launch_id, &scope.copy, &scope.placements, &scope.live)
                .await?;
        }
        if plan.removes_added_nodes {
            for hosted in scope.added_nodes() {
                let is_on_fresh_host = scope
                    .fresh_hosts
                    .iter()
                    .any(|host| host == hosted.core_node.as_str());
                if is_on_fresh_host {
                    continue;
                }
                if holds_added_node(ctx, logs, hosted).await? {
                    remove_node(ctx, launch_id, hosted).await?;
                }
            }
        }
        if plan.clears_slices {
            // Ahead of the clearing: a machine takes watchers for this launch
            // only while it holds its slice.
            federated::set_participant_watchers(
                ctx,
                launch_id,
                &scope.participants,
                &scope.restored_watchers,
                &scope.placements,
            )
            .await;
            federated::clear_participant_slices(ctx, &scope.fresh_hosts).await;
        }
        Ok::<_, WorkStop>(())
    }
    .await;
    cleanup.map_err(|error| {
        error.rephrased(format!(
            "cleanup failed: {}. The copy remains listed; retry peppy stack remove {}",
            error.failure().message(),
            scope.name
        ))
    })?;
    *active = previous;
    Ok(())
}

/// Whether the join left `hosted` on its machine: its add landed, or an add
/// that outlived its budget left the join's entity there. The machine is
/// asked only in the second case.
async fn holds_added_node(
    ctx: &StackChangeContext,
    logs: &JoinLogs,
    hosted: &HostedNode,
) -> ChangeResult<bool> {
    if landed(&logs.add, hosted) {
        return Ok(true);
    }
    let Some(add) = logs.unresolved.iter().find(|add| add.hosted == *hosted) else {
        return Ok(false);
    };
    holds_node(ctx, hosted, &add.config_sha256).await
}

/// Whether `hosted`'s machine holds the node the join added, asked after
/// an add that outlived its budget: an entity of that name with another
/// fingerprint was there before the join.
async fn holds_node(
    ctx: &StackChangeContext,
    hosted: &HostedNode,
    config_sha256: &str,
) -> ChangeResult<bool> {
    let response = node_info_on(ctx, hosted.core_node.as_str(), &hosted.node).await?;
    Ok(matches!(
        response,
        core_node_api::encoding::NodeInfoResponse::Found(info) if info.config_integrity == config_sha256
    ))
}

/// Whether the add phase put `hosted` on its machine.
fn landed(added: &[NodeAddLogEntry], hosted: &HostedNode) -> bool {
    added.iter().any(|entry| {
        !entry.failed
            && entry.node_label == hosted.node.label()
            && entry.core_node == hosted.core_node.as_str()
    })
}

/// Removes one node the join added, from this daemon or from the peer
/// that hosts it, after its instances stopped. The peer admits the
/// removal by the launch it is reserved for.
async fn remove_node(
    ctx: &StackChangeContext,
    launch_id: &str,
    hosted: &HostedNode,
) -> ChangeResult<()> {
    if hosted.core_node.as_str() == ctx.bound_core_node {
        ctx.node_stack
            .remove_config(&hosted.node.name, &hosted.node.tag)
            .map_err(|error| {
                attempt_failed(format!("cannot remove {}: {error}", hosted.node.label()))
            })?;
        return Ok(());
    }
    let response = peppylib::core_node::transport::poll(
        &core_node_api::encoding::NodeRemoveRequest::new(&hosted.node.name, &hosted.node.tag)
            .with_launch_id(launch_id),
        &ctx.messenger,
        &ctx.bound_core_node,
        &ctx.core_instance_id,
        hosted.core_node.as_str(),
        STACK_QUERY_TIMEOUT,
    )
    .await;
    let Err(error) = response else {
        return Ok(());
    };
    let failure = match error.failure() {
        Some(refusal) => rephrased(
            refusal,
            format!(
                "`{}` refused to remove {}: {}",
                hosted.core_node,
                hosted.node.label(),
                refusal.message()
            ),
        ),
        None => peer_failure(
            &error,
            format!(
                "cannot remove {} from `{}`: {error}",
                hosted.node.label(),
                hosted.core_node
            ),
        ),
    };
    Err(failure.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::stack::launch::NodeKey;
    use config::runtime::CoreNodeName;
    use std::path::PathBuf;

    fn hosted(node: &str, core_node: &str) -> HostedNode {
        HostedNode {
            node: NodeKey::new(node, "v1"),
            core_node: CoreNodeName::new(core_node).expect("valid core node name"),
        }
    }

    fn add_log(node_label: &str, core_node: &str, failed: bool) -> NodeAddLogEntry {
        NodeAddLogEntry {
            node_label: node_label.to_owned(),
            log_path: PathBuf::from("/tmp/add.log"),
            failed,
            core_node: core_node.to_owned(),
        }
    }

    /// Only an add that succeeded on the node's own machine put it there, so
    /// only that one is the rollback's to remove. Every other node on that
    /// machine belongs to the stack the join found running.
    #[test]
    fn a_node_landed_only_where_its_add_succeeded() {
        let recorder = hosted("recorder", "cn-cloud");

        assert!(landed(
            &[add_log("recorder:v1", "cn-cloud", false)],
            &recorder
        ));
        assert!(!landed(&[], &recorder), "nothing was added");
        assert!(
            !landed(&[add_log("recorder:v1", "cn-cloud", true)], &recorder),
            "a failed add left nothing behind"
        );
        assert!(
            !landed(&[add_log("recorder:v1", "cn-edge", false)], &recorder),
            "the add succeeded on another machine"
        );
        assert!(
            !landed(&[add_log("camera:v1", "cn-cloud", false)], &recorder),
            "another node was added there"
        );
        assert!(
            landed(
                &[
                    add_log("camera:v1", "cn-cloud", false),
                    add_log("recorder:v1", "cn-cloud", false),
                ],
                &recorder
            ),
            "the machine's other adds do not hide this one"
        );
    }

    /// Each stage undoes its own work and every earlier stage's, so a join
    /// that failed before a step never has that step undone.
    #[test]
    fn a_rollback_undoes_every_stage_the_join_reached() {
        let nothing = RollbackPlan {
            stops_instances: false,
            removes_added_nodes: false,
            clears_slices: false,
        };
        assert_eq!(JoinStage::Planned.rollback_plan(), nothing);
        assert_eq!(
            JoinStage::SlicesBegun.rollback_plan(),
            RollbackPlan {
                clears_slices: true,
                ..nothing
            }
        );
        assert_eq!(
            JoinStage::NodesAdding.rollback_plan(),
            RollbackPlan {
                removes_added_nodes: true,
                clears_slices: true,
                ..nothing
            }
        );
        assert_eq!(
            JoinStage::InstancesStarting.rollback_plan(),
            RollbackPlan {
                stops_instances: true,
                removes_added_nodes: true,
                clears_slices: true,
            }
        );
    }
}
