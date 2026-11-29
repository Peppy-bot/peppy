//! The actions that change a stack: the goal a caller sends, the admission it
//! passes through, and the context the change it asked for runs under.

use super::ActiveLaunch;
use super::ChangeEnd;
use super::copies::join::join;
use super::copies::remove::remove;
use super::launch::feedback::publish_node_logs;
use super::launch::process_launch;
use crate::Result;
use crate::services::action_loop::{
    GoalEnding, GoalHandler, WorkStop, accept_goal, cancel_reason, expose_daemon_action,
    invalid_payload, refuse_goal, run_action_loop, under_goal_cancel,
};
use crate::services::federation::SliceOwnership;
use crate::services::fleet::{ClientRef, Refusal};
use crate::services::node::common::{encode_response_or_err, panic_message};
use crate::services::node::gate::{
    Admission, ConcurrencyGate, finish_on_reset, reset_drain_budget,
};
use crate::services::node::{
    DaemonDefaults, HealthMonitorPolicy, RelationshipCoordinators, TopicMonitoring,
};
use crate::services::raw_calls::RawCallGate;
use config::failure_kind::PeppyFailureKind;
use core_node_api::ActionId;
use core_node_api::DaemonFailureKind;
use core_node_api::encoding::{
    CopyAction, CopyChange, DEFAULT_IDLE_TIMEOUT_SECS, LaunchGoal, LaunchGoalResponse,
    StackBudgets, StackBuildGoal, StackJoinGoal, StackRemoveGoal,
};
use daemon_config::consts::PeppyDirs;
use futures::FutureExt;
use node_stack::{ActionLog, NodeStack};
use peppylib::messaging::{ActionFeedbackPublisher, Failure, PendingGoal};
use peppylib::types::Payload;
use peppylib::{MessengerHandle, PeppyResult};
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// The actions that change a stack, each answered by one listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::services::stack) enum StackAction {
    Launch,
    Build,
    Join,
    Remove,
}

impl TryFrom<ActionId> for StackAction {
    type Error = String;

    fn try_from(id: ActionId) -> std::result::Result<Self, String> {
        match id {
            ActionId::StackLaunch => Ok(Self::Launch),
            ActionId::StackBuild => Ok(Self::Build),
            ActionId::StackJoin => Ok(Self::Join),
            ActionId::StackRemove => Ok(Self::Remove),
            other => Err(format!("`{}` is not a stack action", other.name())),
        }
    }
}

impl StackAction {
    fn id(self) -> ActionId {
        match self {
            Self::Launch => ActionId::StackLaunch,
            Self::Build => ActionId::StackBuild,
            Self::Join => ActionId::StackJoin,
            Self::Remove => ActionId::StackRemove,
        }
    }

    /// The action as its launch log records it.
    fn logged_as(self) -> log_export::StackAction {
        match self {
            Self::Launch => log_export::StackAction::Launch,
            Self::Build => log_export::StackAction::Build,
            Self::Join => log_export::StackAction::Join,
            Self::Remove => log_export::StackAction::Remove,
        }
    }

    /// How the operator's feedback and the daemon's log name the action.
    pub(super) fn label(self) -> &'static str {
        self.logged_as().name()
    }
}

/// The action at the start of a sentence: "Build failed".
impl std::fmt::Display for StackAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Launch => "Launch",
            Self::Build => "Build",
            Self::Join => "Join",
            Self::Remove => "Remove",
        })
    }
}

/// One caller's decoded goal, of whichever action received it.
enum StackRequest {
    Launch(LaunchGoal),
    Build(StackBuildGoal),
    Join(StackJoinGoal),
    Remove(StackRemoveGoal),
}

impl StackRequest {
    fn decode(action: StackAction, data: &[u8]) -> core_node_api::Result<Self> {
        match action {
            StackAction::Launch => LaunchGoal::decode(data).map(Self::Launch),
            StackAction::Build => StackBuildGoal::decode(data).map(Self::Build),
            StackAction::Join => StackJoinGoal::decode(data).map(Self::Join),
            StackAction::Remove => StackRemoveGoal::decode(data).map(Self::Remove),
        }
    }

    /// The budgets the request runs under: the ones its goal carries, or
    /// [`REMOVAL_BUDGETS`] for a removal, whose goal carries none.
    fn budgets(&self) -> StackBudgets {
        match self {
            Self::Launch(goal) => goal.budgets.clone(),
            Self::Build(goal) => goal.launch().budgets.clone(),
            Self::Join(goal) => goal.budgets.clone(),
            Self::Remove(_) => REMOVAL_BUDGETS,
        }
    }

    /// The launch the request belongs to: the one a launch or a build starts,
    /// or the active one a join or a removal changes.
    fn launch_id(&self, active: Option<&ActiveLaunch>) -> Option<String> {
        match self {
            Self::Launch(goal) => Some(goal.launch_id.clone()),
            Self::Build(goal) => Some(goal.launch().launch_id.clone()),
            Self::Join(_) | Self::Remove(_) => active.map(|active| active.launch_id.clone()),
        }
    }

    /// The change of one copy the request makes, which `stack list` reports
    /// while the request holds the stack: the join of a copy, or the removal
    /// of a copy that `active` holds. A launch and a build change no single
    /// copy.
    fn copy_change(&self, active: Option<&ActiveLaunch>) -> Option<CopyChange> {
        match self {
            Self::Join(goal) => Some(CopyChange {
                action: CopyAction::Join,
                name: goal.copy.name.clone(),
                option: goal.copy.option.to_string(),
            }),
            Self::Remove(goal) => Some(CopyChange {
                action: CopyAction::Remove,
                name: goal.name.clone(),
                option: active?.copy_option(&goal.name)?.to_owned(),
            }),
            Self::Launch(_) | Self::Build(_) => None,
        }
    }

    /// The client the request acts for: the client that the goal names when
    /// `daemon`, this daemon, sent it (its provider of `robot_membership:v1`
    /// sends each join and removal for the client of its own goal), else
    /// `sender`. A goal of any other sender that names a client is refused:
    /// a sender acts for itself.
    fn client(
        &self,
        sender: ClientRef,
        daemon: &ClientRef,
    ) -> std::result::Result<ClientRef, Failure> {
        let sent_for = match self {
            Self::Join(goal) => goal.client.as_ref(),
            Self::Remove(goal) => goal.client.as_ref(),
            Self::Launch(_) | Self::Build(_) => None,
        };
        let Some(client) = sent_for else {
            return Ok(sender);
        };
        if sender != *daemon {
            return Err(Failure::new(
                PeppyFailureKind::Rejected,
                format!(
                    "{sender} names the client `{}` on `{}` of its stack goal; only the daemon \
                     names the client of a stack goal, and a goal of any other sender acts for \
                     its sender",
                    client.instance_id, client.core_node
                ),
            ));
        }
        Ok(ClientRef::new(
            client.core_node.clone(),
            client.instance_id.clone(),
        ))
    }

    /// Admits the request by the leases of the robots, for `client`: refused
    /// for a join under the name of a robot that another client leases, a
    /// join by a lease holder during a halt, and the removal of a robot that
    /// another client leases. An admitted removal holds its robot until the
    /// returned hold drops: no client takes the lease of the robot while the
    /// removal runs.
    fn admit_by_leases(
        &self,
        ownership: &Arc<SliceOwnership>,
        client: &ClientRef,
    ) -> std::result::Result<Option<RemovalHold>, Failure> {
        ownership
            .fleet
            .with(|book| match self {
                Self::Join(goal) => book
                    .check_join(Some(client), goal.copy.name.as_str())
                    .map(|()| None),
                Self::Remove(goal) => {
                    book.begin_removal(Some(client), goal.name.as_str())
                        .map(|()| {
                            Some(RemovalHold {
                                ownership: Arc::clone(ownership),
                                robot: goal.name.as_str().to_owned(),
                            })
                        })
                }
                Self::Launch(_) | Self::Build(_) => Ok(None),
            })
            .map_err(Refusal::into_daemon_failure)
    }

    fn process(self, ctx: StackChangeContext) -> futures::future::BoxFuture<'static, ChangeEnd> {
        match self {
            Self::Launch(goal) => process_launch(goal, ctx).boxed(),
            Self::Build(goal) => process_launch(goal.into_launch(), ctx).boxed(),
            Self::Join(goal) => join(goal, ctx).boxed(),
            Self::Remove(goal) => remove(goal, ctx).boxed(),
        }
    }
}

/// The removal of a robot in the book of the fleet, until it drops: no
/// client takes the lease of the robot meanwhile.
struct RemovalHold {
    ownership: Arc<SliceOwnership>,
    robot: String,
}

impl Drop for RemovalHold {
    fn drop(&mut self) {
        self.ownership
            .fleet
            .with(|book| book.end_removal(&self.robot));
    }
}

/// What a removal runs under. A removal adds, builds and starts no node, so
/// it reads none of these phase budgets; it has no overall deadline and
/// forwards no environment.
const REMOVAL_BUDGETS: StackBudgets = StackBudgets {
    env_vars: Vec::new(),
    node_add_idle_timeout_secs: DEFAULT_IDLE_TIMEOUT_SECS,
    node_build_idle_timeout_secs: DEFAULT_IDLE_TIMEOUT_SECS,
    node_run_idle_timeout_secs: DEFAULT_IDLE_TIMEOUT_SECS,
    max_timeout_secs: None,
};

/// Per-phase idle timeouts, sourced from the goal's budgets. Each phase's clock resets
/// only on genuine subprocess/git/http activity (see `spawn_feedback_forwarder`).
#[derive(Clone, Copy)]
pub(super) struct IdleTimeouts {
    pub(super) add: Duration,
    pub(super) build: Duration,
    pub(super) run: Duration,
}

impl IdleTimeouts {
    fn of(budgets: &StackBudgets) -> Self {
        Self {
            add: Duration::from_secs(budgets.node_add_idle_timeout_secs),
            build: Duration::from_secs(budgets.node_build_idle_timeout_secs),
            run: Duration::from_secs(budgets.node_run_idle_timeout_secs),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct StackChangeTimeouts {
    pub node_startup: Duration,
    /// The setup budget of an instance whose node declares none.
    pub default_setup: config::node::SetupTimeout,
    pub health_monitor: HealthMonitorPolicy,
    pub restart_backoff: crate::RestartBackoff,
}

/// Daemon-wide defaults the stack launcher applies to every spawned
/// instance. Pairs with launcher overrides (`FrameworkOverrides`) and the
/// per-instance resolved values (`ResolvedFramework`); this struct is the
/// "what the daemon would pick when the instance omits the override" half.
pub(crate) struct StackChangeDefaults {
    pub timeouts: StackChangeTimeouts,
    /// Daemon-resolved defaults (messaging mode, subscriber buffers and
    /// liveness grace) injected into every launched node. Whichever daemon
    /// spawns the node resolves them, because a launch can place a node on a
    /// machine whose defaults differ.
    pub daemon_defaults: DaemonDefaults,
    /// Daemon-shutdown signal, forwarded to each launched node's health monitor
    /// so it stops probing the instant a clean shutdown begins.
    pub shutdown_token: CancellationToken,
    /// The topic monitors of the daemon, which each launched instance gets
    /// one of.
    pub topic_monitoring: TopicMonitoring,
    /// Which launch this daemon's slice belongs to. Shared with the federation
    /// endpoints so a reservation and the slice it produces are one authority.
    pub slice_ownership: Arc<SliceOwnership>,
    /// This daemon's peppy version, compared against each participant's during
    /// a federated preflight.
    pub peppy_version: String,
}

#[expect(
    clippy::too_many_arguments,
    reason = "a listener takes the identity of the daemon and the handles that the listeners share"
)]
pub(crate) async fn listen_for_stack_action(
    action_id: ActionId,
    messenger: &MessengerHandle,
    core_node_name: &str,
    instance_id: &str,
    node_name: &str,
    node_stack: Arc<NodeStack>,
    peppy_dirs: PeppyDirs,
    defaults: StackChangeDefaults,
    relationships: RelationshipCoordinators,
    raw_calls: RawCallGate,
) -> Result<JoinHandle<Result<()>>> {
    let stack_action = StackAction::try_from(action_id).map_err(|reason| {
        peppylib::PeppyError::InvalidServiceRequest {
            identifier: action_id.name().to_string(),
            reason,
        }
    })?;
    let action =
        expose_daemon_action(messenger, core_node_name, instance_id, node_name, action_id).await?;

    let StackChangeDefaults {
        timeouts,
        daemon_defaults,
        shutdown_token,
        topic_monitoring,
        slice_ownership,
        peppy_version,
    } = defaults;
    let handler = StackActionHandler {
        action: stack_action,
        context: StackActionContext {
            node_stack,
            messenger: messenger.clone(),
            bound_core_node: core_node_name.to_string(),
            core_instance_id: instance_id.to_string(),
            peppy_dirs,
            timeouts,
            slice_ownership,
            peppy_version,
            daemon_defaults,
            shutdown_token,
            topic_monitoring,
            relationships,
        },
        gate: ConcurrencyGate::new(),
    };

    let handle =
        tokio::spawn(async move { run_action_loop(action, action_id, raw_calls, handler).await });

    Ok(handle)
}

/// What one stack action's listener holds between goals.
#[derive(Clone)]
struct StackActionContext {
    node_stack: Arc<NodeStack>,
    messenger: MessengerHandle,
    bound_core_node: String,
    core_instance_id: String,
    peppy_dirs: PeppyDirs,
    timeouts: StackChangeTimeouts,
    daemon_defaults: DaemonDefaults,
    shutdown_token: CancellationToken,
    topic_monitoring: TopicMonitoring,
    relationships: RelationshipCoordinators,
    slice_ownership: Arc<SliceOwnership>,
    peppy_version: String,
}

#[derive(Clone)]
struct StackActionHandler {
    action: StackAction,
    context: StackActionContext,
    gate: ConcurrencyGate,
}

impl GoalHandler for StackActionHandler {
    async fn handle_goal(&self, pending: PendingGoal) {
        handle_stack_request(
            pending,
            self.context.clone(),
            self.gate.clone(),
            self.action,
        )
        .await;
    }
}

fn encode_accepted(action: StackAction, log_path: &Path) -> PeppyResult<Payload> {
    encode_response_or_err(
        action.id().name(),
        LaunchGoalResponse::new(log_path).encode(),
    )
}

/// The context every stack change runs under: who asked, where it writes, and
/// the budgets and daemon authorities its phases work within.
pub(super) struct StackChangeContext {
    /// Which action the change answers, so its feedback names itself.
    pub(super) action: StackAction,
    /// The client the change acts for: the client of a daemon interface that
    /// a daemon sent the goal for, else the sender of the goal. The leases
    /// of the robots read it.
    pub(super) client: ClientRef,
    /// Cancelled by a stack reset, by the goal's caller, and by the engine
    /// when the goal's sender is gone. Each phase stops at it as it stops at
    /// a failure of its own, with the same rollback.
    pub(super) cancellation: CancellationToken,
    pub(super) messenger: MessengerHandle,
    pub(super) bound_core_node: String,
    pub(super) core_instance_id: String,
    pub(super) node_stack: Arc<NodeStack>,
    pub(super) peppy_dirs: PeppyDirs,
    pub(super) feedback_publisher: ActionFeedbackPublisher,
    pub(super) log: ActionLog,
    /// The caller's forwarded environment. It describes the machine the change
    /// was typed on, so it reaches goals executed on this daemon and stays off
    /// every goal dispatched to a peer. A launch and a join parse it against
    /// the launch variables of the stack into the `environment` of their
    /// phase goal, which is what their nodes get.
    pub(super) env_vars: Vec<(String, String)>,
    pub(super) timeouts: StackChangeTimeouts,
    /// Whole-change deadline. `None` means the user did not opt into a max; only idle timeouts
    /// are enforced.
    pub(super) change_deadline: Option<Instant>,
    pub(super) idle_timeouts: IdleTimeouts,
    /// Daemon-resolved defaults (messaging mode, subscriber buffers, liveness grace)
    /// injected into every launched node.
    pub(super) daemon_defaults: DaemonDefaults,
    /// Daemon-shutdown signal, forwarded to each launched node's health monitor.
    pub(super) shutdown_token: CancellationToken,
    /// The topic monitors of the daemon, forwarded to each launched node.
    pub(super) topic_monitoring: TopicMonitoring,
    /// The daemon authorities forwarded into each instance's relationship
    /// lifecycle work.
    pub(super) relationships: RelationshipCoordinators,
    /// Which launch this daemon's slice belongs to. Recorded once the launch
    /// commits, so `stack list` reports it and a coordinator can rediscover
    /// every participant by query.
    pub(super) slice_ownership: Arc<SliceOwnership>,
    /// This daemon's peppy version, compared against each participant's during
    /// preflight so a mixed-version federation is refused before any stack is
    /// touched.
    pub(super) peppy_version: String,
}

impl StackChangeContext {
    /// Stops the change at the step it reached when a cancel arrived: the
    /// cancel ends the change as a failure of that step does, with the same
    /// rollback, and its goal then ends cancelled.
    pub(super) fn stop_if_cancelled(&self) -> super::ChangeResult<()> {
        if self.cancellation.is_cancelled() {
            return Err(super::launch::phases::phase_cancelled());
        }
        Ok(())
    }
}

async fn handle_stack_request(
    pending: PendingGoal,
    action_context: StackActionContext,
    gate: ConcurrencyGate,
    action: StackAction,
) {
    let sender_instance_id = pending.instance_id().to_string();

    // Decode the goal before admission so we can capture the user-supplied timeouts.
    let goal = match StackRequest::decode(action, pending.request_bytes()) {
        Ok(g) => g,
        Err(e) => {
            refuse_goal(pending, invalid_payload(e)).await;
            return;
        }
    };
    let daemon = ClientRef::new(
        action_context.bound_core_node.as_str(),
        action_context.core_instance_id.as_str(),
    );
    let client = match goal.client(
        ClientRef::new(pending.core_node(), pending.instance_id()),
        &daemon,
    ) {
        Ok(client) => client,
        Err(refusal) => {
            refuse_goal(pending, refusal).await;
            return;
        }
    };

    let mutation = match action_context.slice_ownership.try_begin_change() {
        Ok(mutation) => mutation,
        Err(refusal) => {
            refuse_goal(pending, refusal).await;
            return;
        }
    };
    if let Some((launch_id, coordinator)) = action_context.slice_ownership.held_reservation() {
        refuse_goal(
            pending,
            Failure::new(
                DaemonFailureKind::Busy,
                format!(
                    "this daemon is reserved for launch `{launch_id}` by `{coordinator}`; wait \
                     for that operation to finish, or clear the reservation with `peppy stack \
                     reset --core-node {}`",
                    action_context.bound_core_node
                ),
            ),
        )
        .await;
        return;
    }

    let removal = match goal.admit_by_leases(&action_context.slice_ownership, &client) {
        Ok(removal) => removal,
        Err(refusal) => {
            refuse_goal(pending, refusal).await;
            return;
        }
    };

    let budgets = goal.budgets();

    // `timeout_secs` is gate-reporting only; 0 indicates "no enforced budget"
    // (when --max-timeout-secs is unset).
    let generation = match gate.try_admit(budgets.max_timeout_secs.unwrap_or(0), false) {
        // A stack action never forces, so nothing is ever superseded here.
        Admission::Admitted { generation, .. } => generation,
        Admission::AlreadyRunning { .. } => {
            refuse_goal(
                pending,
                Failure::new(DaemonFailureKind::Busy, "action already in progress"),
            )
            .await;
            return;
        }
    };

    debug!(
        "Received `{}` goal from {sender_instance_id}",
        action.id().name()
    );

    let (launch_id, copy_change) = {
        let active = action_context.slice_ownership.active.lock();
        (
            goal.launch_id(active.as_ref()),
            goal.copy_change(active.as_ref()),
        )
    };
    let log = match ActionLog::for_stack_action(
        &action_context.peppy_dirs,
        action_context.node_stack.log_exporter().clone(),
        action.logged_as(),
        launch_id.as_deref(),
    ) {
        Ok(log) => log,
        Err(error_msg) => {
            debug!("{error_msg}");
            gate.clear_running();
            refuse_goal(
                pending,
                Failure::new(PeppyFailureKind::AttemptFailed, error_msg),
            )
            .await;
            return;
        }
    };
    let log_path = log.path();

    debug!(
        "Created log file for stack {}: {}",
        action.label(),
        log_path.display()
    );

    // Reported before the reply, so a client that hears the acceptance finds
    // the change in `stack list`. A goal that is not accepted drops the hold,
    // which clears it.
    if let Some(change) = copy_change {
        mutation.report(change);
    }
    // `accept` registers the per-goal context before replying accepted.
    let Some(goal_ctx) = accept_goal(pending, encode_accepted(action, &log_path)).await else {
        gate.clear_running();
        return;
    };

    // Process the change in a separate task to not block the loop.
    let feedback_publisher = goal_ctx
        .feedback_publisher()
        .expect("every stack action declares a feedback topic");
    let gate_for_task = gate.clone();
    // A stack reset cancels `reset`; the goal's caller, or the engine when
    // the goal's sender is gone, cancels the change's own token, which
    // descends from it.
    let reset = action_context.slice_ownership.stack.cancellation();
    let cancellation = reset.child_token();
    tokio::spawn(async move {
        let held_mutation = mutation;
        let held_removal = removal;
        // Frees the gate slot on every exit: explicitly before the end on the
        // normal path (via `release_then_end` below), or on unwind for a
        // panic. A no-op if a later goal already took over.
        let slot = gate_for_task.into_slot_guard(generation);
        let StackActionContext {
            messenger,
            bound_core_node,
            core_instance_id,
            node_stack,
            peppy_dirs,
            timeouts,
            slice_ownership,
            peppy_version,
            daemon_defaults,
            shutdown_token,
            topic_monitoring,
            relationships,
        } = action_context;
        // Compute the deadline once. `None` => no overall deadline (idle-only).
        let change_deadline = budgets
            .max_timeout_secs
            .map(|n| Instant::now() + Duration::from_secs(n));
        let idle_timeouts = IdleTimeouts::of(&budgets);
        let ctx = StackChangeContext {
            action,
            client,
            cancellation: cancellation.clone(),
            messenger,
            bound_core_node,
            core_instance_id,
            node_stack,
            peppy_dirs,
            feedback_publisher,
            log,
            env_vars: budgets.env_vars,
            timeouts,
            change_deadline,
            idle_timeouts,
            daemon_defaults,
            shutdown_token,
            topic_monitoring,
            relationships,
            slice_ownership,
            peppy_version,
        };
        // Catch panics so a panic inside the change still ends the goal
        // failed, rather than leaving the client to wait out the SDK's
        // retention window for an ending that never arrives. Releasing the
        // gate on panic is handled by `slot` above. Mirrors the panic handling
        // in `run_node_run` / `run_node_add` / `run_node_build`.
        // A change starts instances, and a reset that cancels one of their
        // starts waits for its cooperative stop; a cancel of the goal does
        // not drop the change, which ends through the rollback of the step
        // it stopped at.
        let drain_budget = reset_drain_budget(ctx.node_stack.shutdown_grace());
        let log = ctx.log.clone();
        let publisher = ctx.feedback_publisher.clone();
        let work = finish_on_reset(goal.process(ctx), &reset, drain_budget, || {
            ChangeEnd::stopped(WorkStop::Cancelled(Failure::new(
                PeppyFailureKind::AttemptFailed,
                "stack operation cancelled by stack reset",
            )))
        });
        let work = under_goal_cancel(&goal_ctx, &cancellation, work);
        let end = match AssertUnwindSafe(work).catch_unwind().await {
            Ok(end) => end,
            Err(panic_payload) => {
                let msg = format!(
                    "stack {} task panicked: {}",
                    action.label(),
                    panic_message(&*panic_payload)
                );
                tracing::error!("{}", msg);
                ChangeEnd::stopped(Failure::new(PeppyFailureKind::AttemptFailed, msg))
            }
        };
        drop(held_mutation);
        drop(held_removal);
        let ending =
            stack_goal_ending(end, &log, &publisher, cancel_reason(&goal_ctx, &reset)).await;
        slot.release_then_end(&goal_ctx, ending).await;
    });
}

/// How the goal of a stack change that ended with `end` ends: completed
/// with its result, failed, or, when a cancel stopped the change, cancelled
/// with the reason of the cancel (`cancel_reason`). The node logs
/// of the change reach its caller first, as the last feedback of the goal,
/// and the log records how a failed or cancelled change ended.
async fn stack_goal_ending(
    end: ChangeEnd,
    log: &ActionLog,
    publisher: &ActionFeedbackPublisher,
    cancel_reason: Option<String>,
) -> GoalEnding {
    publish_node_logs(publisher, end.node_logs).await;
    let ending = GoalEnding::of(end.outcome.map(|result| result.encode()), cancel_reason);
    match &ending {
        GoalEnding::Completed(_) => {}
        GoalEnding::Failed(failure) => log.error(&format!(
            "failed ({}): {}",
            failure.kind(),
            failure.message()
        )),
        GoalEnding::Cancelled(reason) => log.error(&format!("cancelled: {reason}")),
    }
    ending
}
