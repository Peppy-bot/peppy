use super::super::action_loop::{
    GoalEnding, GoalHandler, WorkStop, accept_goal, cancel_reason, expose_daemon_action,
    invalid_payload, refuse_goal, run_action_loop, under_goal_cancel,
};
use super::endpoints::{HostAddressSource, expand_announcements, host_addresses};
use super::gate::ConcurrencyGate;
use super::health_monitor::{HealthMonitorParams, HealthMonitorPolicy, spawn_health_monitor};
use super::pairing::{PairFailure, plan_requested_pairs};
use super::stack_log::{StackLog, StackLogEvent};
use super::stop::{DoomedInstance, StopOutcome};
use super::supervisor::{RestartTarget, RunOutcome, log_next_attempt, spawn_next_attempt};
use super::topic_monitor::{
    MeasuredNode, TopicMonitorParams, TopicMonitoring, spawn_topic_monitor,
};
use super::topic_watch::{ClockHost, DocumentRates, InstanceTopics, InstanceWatch};
use super::{FeedbackLine, RelationshipCoordinators};
use crate::Result;
use crate::services::credentials::DaemonKeys;
use crate::services::raw_calls::RawCallGate;
use config::consts::{DEFAULT_MESSAGING_HOST, DEFAULT_MESSAGING_PORT};
use config::failure_kind::PeppyFailureKind;
use config::node::SetupTimeout;
use config::peppy_config::SubscriberBufferConfig;
use config::runtime::Name;
use config::runtime::RuntimeConfig;
use config::{AnyType, apply_parameter_defaults, resolve_argument_path};
use core_node_api::ActionId;
use core_node_api::DaemonFailureKind;
use core_node_api::ExitCause;
use core_node_api::InstanceState;
use core_node_api::encoding::{
    InstanceEnd, NodeRunFeedback, NodeRunGoal, NodeRunGoalResponse, NodeRunResult,
};
use daemon_config::consts::PeppyDirs;
use daemon_config::launcher::{LaunchValues, VacantReason};
use daemon_config::peppy_config::PeppyConfig;
use futures::FutureExt;
use node_stack::{
    self, ActionLog, Announcer, CommittedProcess, EntityHandle, FirstStart, NodeEntity, NodeStack,
    PlannedPair, ProcessGroup, RestartBackoff, SpawnTarget, StartRun, StartedInstanceCtx,
};
use peppylib::encoding::endpoints::{NodeEndpointsRequest, NodeEndpointsResponse};
use peppylib::encoding::health::NodeHealthRequest;
use peppylib::encoding::ready::NodeReadyRequest;
use peppylib::messaging::SenderTarget;
use peppylib::messaging::{
    ActionFeedbackPublisher, Failure, NODE_ENDPOINTS_SERVICE, NODE_HEALTH_SERVICE,
    NODE_READY_SERVICE, PendingGoal, ServiceTarget,
};
use peppylib::types::Payload;
use peppylib::{MessengerHandle, PeppyError, ServiceMessenger};
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::process::Child;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// Quiet window the drain waits after the readers report they are caught up,
/// to absorb a brief second burst of startup output before closing the feedback
/// stream. A process emits its startup output as one burst, so a short window
/// suffices; a container prints intermittently during image conversion and
/// needs a longer one.
const PROCESS_DRAIN_QUIET_WINDOW: Duration = Duration::from_millis(10);
const CONTAINER_DRAIN_QUIET_WINDOW: Duration = Duration::from_millis(100);
/// Liveness backstop for the drain. It is not reached on the normal path: a
/// process drains as soon as its readers go idle, and a container that produces
/// stdout drains shortly after. It only bounds a wedged reader or a container
/// that never produces the stdout the drain was told to wait for.
const DRAIN_MAX_WAIT: Duration = Duration::from_secs(2);

/// How long the daemon waits for a healthy instance to report the endpoints it
/// bound during its setup.
const NODE_ENDPOINTS_TIMEOUT: Duration = Duration::from_secs(15);

/// The longest [`process_node_run`] takes to give up a start once it decides
/// to: the cooperative stop of the instance ([`super::teardown_timeout`]), the
/// join of its output readers and the drain of its feedback. A stack reset and
/// the run idle limit of a launch wait this long for a start they cancel, so
/// the instance's shutdown hooks run to their end.
pub(crate) fn start_give_up_budget(shutdown_grace: Duration) -> Duration {
    super::teardown_timeout(shutdown_grace) + node_stack::OUTPUT_READER_JOIN_BUDGET + DRAIN_MAX_WAIT
}

// The ready signal restarts the run idle budget of a launch, and the largest
// setup budget stays below its default, so a setup that prints nothing runs out
// its setup budget and not the idle one.
const _: () = assert!(SetupTimeout::MAX_SECS < core_node_api::encoding::DEFAULT_IDLE_TIMEOUT_SECS);

/// The setup budget of one start: how long the daemon waits for the setup of
/// the instance to end (its health signal) once it answers ready, and where
/// the budget comes from, which the daemon's messages name.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SetupBudget {
    timeout: SetupTimeout,
    source: SetupBudgetSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SetupBudgetSource {
    /// The `execution.setup_timeout_secs` of the node `name:tag`.
    Declared { node: String },
    /// The daemon's default setup budget.
    Default,
}

impl SetupBudget {
    /// The budget the node `node_name:tag` declares, else the daemon's
    /// default setup budget.
    fn resolve(
        node_name: &str,
        tag: &str,
        declared: Option<SetupTimeout>,
        default_setup_timeout: SetupTimeout,
    ) -> Self {
        match declared {
            Some(timeout) => Self {
                timeout,
                source: SetupBudgetSource::Declared {
                    node: format!("{node_name}:{tag}"),
                },
            },
            None => Self {
                timeout: default_setup_timeout,
                source: SetupBudgetSource::Default,
            },
        }
    }

    fn duration(&self) -> Duration {
        self.timeout.as_duration()
    }

    /// The budget and its source, as the messages of a start name them.
    fn described(&self) -> String {
        let secs = self.timeout.as_secs();
        match &self.source {
            SetupBudgetSource::Declared { node } => format!(
                "{secs} s, the setup budget `{node}` declares in `execution.setup_timeout_secs`"
            ),
            SetupBudgetSource::Default => format!("{secs} s, the default setup budget"),
        }
    }

    /// The progress line of a start once the instance answers ready.
    fn ready_line(&self, instance_id: &str) -> String {
        format!(
            "`{instance_id}` is ready; waiting for its setup up to {}",
            self.described()
        )
    }

    /// The failure of a start whose setup outlasts the budget. A setup that
    /// ran out the default setup budget is told how to declare its own.
    fn timed_out(&self) -> String {
        let failure = format!("the setup did not end within {}", self.described());
        match self.source {
            SetupBudgetSource::Declared { .. } => failure,
            SetupBudgetSource::Default => format!(
                "{failure}; a node whose setup takes longer declares its setup budget in \
                 `execution.setup_timeout_secs` of its manifest, from {} to {} s",
                SetupTimeout::MIN_SECS,
                SetupTimeout::MAX_SECS
            ),
        }
    }
}

/// Quiet window to use for the given node kind. See the constants above.
fn drain_quiet_window(is_container: bool) -> Duration {
    if is_container {
        CONTAINER_DRAIN_QUIET_WINDOW
    } else {
        PROCESS_DRAIN_QUIET_WINDOW
    }
}

/// Whether a router dial host names this machine. A Lima container must replace
/// such a host with the VM's host gateway; a genuinely remote external-router
/// host must be kept verbatim so the container dials that router directly.
fn is_host_local_router(host: &str) -> bool {
    let host = host.trim();
    let ip_host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || host.eq_ignore_ascii_case("localhost.")
        || ip_host.parse::<IpAddr>().is_ok_and(|ip| {
            let ip = ip.to_canonical();
            ip.is_loopback() || ip.is_unspecified()
        })
}

/// Defaults the peppy daemon resolves from its `peppy_config` and ships to
/// every spawned node's launch config: messaging gossip and subscriber buffer
/// sizes, plus the daemon-liveness grace period for the node's watchdog.
/// Threaded as one unit (rather than parallel scalars) from the service
/// constructors through the run/launch context chains down to
/// [`apply_daemon_defaults`], so the next daemon-global knob touches this
/// struct and that function, not every context in between.
#[derive(Clone)]
pub(crate) struct DaemonDefaults {
    /// Whether local-node gossip is enabled, injected into every spawned node.
    pub gossip: bool,
    /// Daemon-global subscriber buffer sizes, injected into every spawned node.
    pub subscriber_buffers: SubscriberBufferConfig,
    /// Daemon-liveness grace period (seconds), injected into every spawned node
    /// so its watchdog knows how long to tolerate a silent daemon.
    pub daemon_grace_secs: u64,
    /// Cooperative-shutdown grace period (seconds), injected into every spawned
    /// node so its runtime bounds registered shutdown hooks by the same window
    /// the daemon waits before force-killing a stopping node.
    pub shutdown_grace_secs: u64,
    /// The daemon's workspace namespace (`local` when logged out, else the
    /// workspace id), stamped onto every spawned node's `discovery.namespace` so
    /// the node opens its session under exactly the daemon's namespace and stays
    /// routing-isolated across the federation. Resolved per daemon generation
    /// from the cached credentials, not from `peppy_config`, so it is threaded in
    /// rather than derived in `from_peppy_config`.
    pub namespace: config::namespace::Namespace,
    /// Where the daemon reads the addresses of the machine it runs on, which
    /// a started instance's endpoints expand against: the system's interfaces
    /// in production, a fixed list under test.
    pub host_addresses: HostAddressSource,
    /// The keys of this daemon, which give each start of an instance the key
    /// file that the instance signs its calls to a daemon with.
    pub(crate) keys: Arc<DaemonKeys>,
    /// The launch variables this daemon holds by name, which fill each one
    /// that a started instance takes and that its goal leaves out.
    pub(crate) held_launch_values: Arc<LaunchValues>,
}

impl DaemonDefaults {
    /// Resolves the per-node defaults from the daemon's loaded `peppy_config`
    /// (the single place that knows which of its fields are shipped to
    /// spawned nodes) plus the daemon's resolved `namespace`, which comes
    /// from the credentials rather than from `peppy_config`, and the source
    /// of the host addresses its instances' endpoints expand against.
    pub(crate) fn from_peppy_config(
        config: &PeppyConfig,
        namespace: config::namespace::Namespace,
        host_addresses: HostAddressSource,
        keys: Arc<DaemonKeys>,
        held_launch_values: Arc<LaunchValues>,
    ) -> Self {
        Self {
            gossip: config.honez.gossip(),
            subscriber_buffers: config.honez.subscriber_buffers(),
            daemon_grace_secs: config.lifecycle.daemon_grace_secs,
            shutdown_grace_secs: config.lifecycle.shutdown_grace_secs,
            namespace,
            host_addresses,
            keys,
            held_launch_values,
        }
    }
}

#[derive(Clone)]
pub(crate) struct NodeRunServiceConfig {
    pub node_startup_timeout: Duration,
    /// The setup budget of an instance whose node declares none.
    pub default_setup_timeout: SetupTimeout,
    pub peppy_dirs: PeppyDirs,
    pub health_monitor: HealthMonitorPolicy,
    /// The topic monitors of the daemon, which each started instance gets one
    /// of.
    pub topic_monitoring: TopicMonitoring,
    pub restart_backoff: RestartBackoff,
    pub daemon_defaults: DaemonDefaults,
    /// Daemon-shutdown signal. Cancelled at the start of a clean shutdown so the
    /// per-node health monitors stop probing before the stack is torn down,
    /// rather than flagging intentionally-stopping nodes as unhealthy.
    pub shutdown_token: CancellationToken,
    /// The daemon authorities used for pairing and observation lifecycle work.
    pub(crate) relationships: RelationshipCoordinators,
    /// Which federated launch, if any, currently holds this machine.
    pub(crate) slice_ownership: Arc<crate::services::federation::SliceOwnership>,
}

#[derive(Clone)]
pub(crate) struct NodeRunActionContext {
    pub(crate) node_stack: Arc<NodeStack>,
    pub(crate) messenger: MessengerHandle,
    pub(crate) core_node_name: String,
    pub(crate) caller_instance_id: String,
    pub(crate) node_startup_timeout: Duration,
    /// The setup budget of an instance whose node declares none.
    pub(crate) default_setup_timeout: SetupTimeout,
    pub(crate) peppy_dirs: PeppyDirs,
    pub(crate) health_monitor: HealthMonitorPolicy,
    pub(crate) topic_monitoring: TopicMonitoring,
    pub(crate) restart_backoff: RestartBackoff,
    pub(crate) daemon_defaults: DaemonDefaults,
    pub(crate) shutdown_token: CancellationToken,
    pub(crate) relationships: RelationshipCoordinators,
    /// Which federated launch holds this machine: admits each `node_run` goal
    /// before the gate, gives the stack reset token that cancels the goal, and
    /// records the launch an instance belongs to.
    pub(crate) slice_ownership: Arc<crate::services::federation::SliceOwnership>,
}

/// Applies the [`DaemonDefaults`] to a node's session config before it is
/// launched: messaging gossip + subscriber buffer sizes, and the daemon-resolved
/// liveness grace period (so the spawned node's watchdog self-terminates if the
/// daemon dies and stays gone). `container_separate_ns` forces the node onto the
/// router-relay (client) path even when gossip is configured, because a container
/// in a separate network namespace cannot form direct peer links. So the
/// effective gossip is "configured AND not separate-namespace".
fn apply_daemon_defaults(
    cfg: &mut RuntimeConfig,
    defaults: &DaemonDefaults,
    container_separate_ns: bool,
) {
    cfg.discovery.gossip = defaults.gossip && !container_separate_ns;
    cfg.discovery.standard_buffer_size = defaults.subscriber_buffers.standard_buffer_size;
    cfg.discovery.high_throughput_buffer_size =
        defaults.subscriber_buffers.high_throughput_buffer_size;
    cfg.lifecycle.daemon_grace_secs = defaults.daemon_grace_secs;
    cfg.lifecycle.shutdown_grace_secs = defaults.shutdown_grace_secs;
    // Stamp the daemon's validated workspace namespace so the spawned node opens
    // under it. Always set: `local` when logged out.
    cfg.discovery.namespace = Some(defaults.namespace.clone());
}

struct ProcessNodeRunContext {
    action: NodeRunActionContext,
    announcer: Announcer,
    sender_instance_id: String,
}

pub(crate) async fn listen_for_node_run(
    messenger: &MessengerHandle,
    core_node_name: &str,
    instance_id: &str,
    node_name: &str,
    node_stack: Arc<NodeStack>,
    config: NodeRunServiceConfig,
    raw_calls: RawCallGate,
) -> Result<JoinHandle<Result<()>>> {
    let action = expose_daemon_action(
        messenger,
        core_node_name,
        instance_id,
        node_name,
        ActionId::NodeRun,
    )
    .await?;

    let handler = NodeRunGoalHandler {
        context: NodeRunActionContext {
            node_stack,
            messenger: messenger.clone(),
            core_node_name: core_node_name.to_string(),
            caller_instance_id: instance_id.to_string(),
            node_startup_timeout: config.node_startup_timeout,
            default_setup_timeout: config.default_setup_timeout,
            peppy_dirs: config.peppy_dirs,
            health_monitor: config.health_monitor,
            topic_monitoring: config.topic_monitoring,
            restart_backoff: config.restart_backoff,
            daemon_defaults: config.daemon_defaults,
            shutdown_token: config.shutdown_token,
            relationships: config.relationships,
            slice_ownership: config.slice_ownership,
        },
        gate: ConcurrencyGate::new(),
    };

    let handle = tokio::spawn(async move {
        run_action_loop(action, ActionId::NodeRun, raw_calls, handler).await
    });

    Ok(handle)
}

#[derive(Clone)]
struct NodeRunGoalHandler {
    context: NodeRunActionContext,
    gate: ConcurrencyGate,
}

impl GoalHandler for NodeRunGoalHandler {
    async fn handle_goal(&self, pending: PendingGoal) {
        handle_goal_request(pending, self.context.clone(), self.gate.clone()).await;
    }
}

#[derive(Clone)]
struct FeedbackSync {
    /// Lines read from the child and forwarded onto the internal channel.
    read_count: Arc<AtomicU64>,
    /// Lines copied from the internal channel onto the external feedback topic.
    published_count: Arc<AtomicU64>,
    /// Output readers that have registered and not yet exited.
    readers_live: Arc<AtomicUsize>,
    /// Registered readers currently blocked waiting for more output, i.e. they
    /// have drained every complete line in their pipe.
    readers_idle: Arc<AtomicUsize>,
    /// Set once the first stdout line of the run is seen.
    stdout_seen: Arc<AtomicBool>,
    /// Woken on every state change that can affect drain progress.
    changed: Arc<Notify>,
}

impl FeedbackSync {
    fn new() -> Self {
        Self {
            read_count: Arc::new(AtomicU64::new(0)),
            published_count: Arc::new(AtomicU64::new(0)),
            readers_live: Arc::new(AtomicUsize::new(0)),
            readers_idle: Arc::new(AtomicUsize::new(0)),
            stdout_seen: Arc::new(AtomicBool::new(false)),
            changed: Arc::new(Notify::new()),
        }
    }

    fn signal_stdout(&self) {
        if !self.stdout_seen.swap(true, Ordering::Relaxed) {
            self.changed.notify_waiters();
        }
    }

    fn increment_read(&self) {
        self.read_count.fetch_add(1, Ordering::Relaxed);
    }

    fn increment_published(&self) {
        self.published_count.fetch_add(1, Ordering::Relaxed);
        self.changed.notify_waiters();
    }

    fn register_reader(&self) {
        self.readers_live.fetch_add(1, Ordering::Relaxed);
    }

    fn reader_idle(&self) {
        self.readers_idle.fetch_add(1, Ordering::Relaxed);
        self.changed.notify_waiters();
    }

    fn reader_active(&self) {
        self.readers_idle.fetch_sub(1, Ordering::Relaxed);
        self.changed.notify_waiters();
    }

    fn reader_exit(&self, was_idle: bool) {
        if was_idle {
            self.readers_idle.fetch_sub(1, Ordering::Relaxed);
        }
        self.readers_live.fetch_sub(1, Ordering::Relaxed);
        self.changed.notify_waiters();
    }

    /// True when every live reader is blocked waiting for more output (so all
    /// buffered lines have been read), every read line has been published onto
    /// the external feedback topic, and stdout has been seen if required.
    fn is_drained(&self, require_stdout: bool) -> bool {
        let live = self.readers_live.load(Ordering::Relaxed);
        let idle = self.readers_idle.load(Ordering::Relaxed);
        let read = self.read_count.load(Ordering::Relaxed);
        let published = self.published_count.load(Ordering::Relaxed);
        idle >= live
            && published >= read
            && (!require_stdout || self.stdout_seen.load(Ordering::Relaxed))
    }

    /// Waits until the readers have drained the child's pipes and every read
    /// line has reached the external feedback topic, then returns so the caller
    /// can close the stream.
    ///
    /// Unlike a fixed-time wait, this keys off a positive "reader is caught up"
    /// signal, so a reader that is slow to be scheduled under load delays the
    /// close instead of being mistaken for "no more output". Once drained, the
    /// state is confirmed stable for `quiet_window` so a brief second burst is
    /// not cut off. `max_wait` is a liveness backstop only.
    ///
    /// Returns `true` if the stream drained, `false` if `max_wait` elapsed.
    async fn wait_for_drain(
        &self,
        quiet_window: Duration,
        require_stdout: bool,
        max_wait: Duration,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + max_wait;
        loop {
            // Register for the next state change before re-checking, so a change
            // between the check and the await is not lost.
            let notified = self.changed.notified();
            let mut notified = std::pin::pin!(notified);
            notified.as_mut().enable();

            if self.is_drained(require_stdout) {
                // No live reader can produce more output: nothing to settle.
                if self.readers_live.load(Ordering::Relaxed) == 0 {
                    return true;
                }
                // Live readers remain (the node is running): confirm the drained
                // state holds for the quiet window before closing.
                match tokio::time::timeout(quiet_window, notified).await {
                    Err(_) => return true,
                    Ok(()) => continue,
                }
            }

            let now = tokio::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let _ = tokio::time::timeout(deadline - now, notified).await;
        }
    }

    /// Drain the feedback stream, logging a debug warning if the backstop fires.
    async fn drain_or_warn(&self, instance_id: &str, quiet_window: Duration, require_stdout: bool) {
        if !self
            .wait_for_drain(quiet_window, require_stdout, DRAIN_MAX_WAIT)
            .await
        {
            debug!(
                "feedback drain timed out for node instance '{}'",
                instance_id
            );
        }
    }
}

impl node_stack::OutputReaderHooks for FeedbackSync {
    fn on_first_stdout_line(&self) {
        self.signal_stdout();
    }

    fn on_line_read(&self) {
        self.increment_read();
    }

    fn on_reader_registered(&self) {
        self.register_reader();
    }

    fn on_reader_idle(&self) {
        self.reader_idle();
    }

    fn on_reader_active(&self) {
        self.reader_active();
    }

    fn on_reader_exit(&self, was_idle: bool) {
        self.reader_exit(was_idle);
    }
}

/// Turns an instance plan into the runtime config the spawned node receives.
///
/// The ONLY place a `RuntimeConfig` is built from a request. Everything the
/// requester is not allowed to choose is supplied here from this daemon's own
/// state: the messaging endpoint of its router, its own core node name, and the
/// per-boot instance id that its heartbeat and presence token carry, which the
/// node's daemon watchdog follows. A requester therefore cannot name an
/// endpoint or a daemon at all, which is what makes "a daemon owns the
/// runtime identity of every node it spawns" checkable in one function rather
/// than trusted across three call sites.
///
/// The daemon-global session settings (`apply_daemon_defaults`) and the
/// container gateway rewrite are applied later, in `process_node_run`, once
/// the node's container mode is known.
pub(crate) async fn assemble_runtime_config(
    goal: &NodeRunGoal,
    action_context: &NodeRunActionContext,
) -> std::result::Result<RuntimeConfig, String> {
    let (messaging_host, messaging_port) = action_context
        .messenger
        .messaging_endpoint()
        .await
        .unwrap_or_else(|| (DEFAULT_MESSAGING_HOST.to_string(), DEFAULT_MESSAGING_PORT));

    // The clock travels whole: a domain's identity names the machine hosting
    // its publisher, so a binding means the same thing here as where it was
    // resolved. `process_node_run` holds it to this machine's rules.
    let node_instance = goal.instance_plan.clone().resolve();
    RuntimeConfig::new(
        messaging_host.as_str(),
        messaging_port,
        node_instance,
        goal.node_name.as_str(),
        goal.tag.as_str(),
        action_context.core_node_name.as_str(),
        // The daemon calls its nodes under its per-boot instance id.
        action_context.caller_instance_id.as_str(),
    )
    .map_err(|e| format!("failed to assemble runtime config: {e}"))
}

/// Starts a new instance through [`run_node`] and answers its outcome: the
/// `NodeRunResult` of an instance that reached `running`, or the stop of
/// the start ([`RunOutcome::into_result`]).
///
/// The caller is responsible for creating the log file and feedback channel.
///
/// This is the shared implementation used by both the action-server path
/// ([`handle_goal_request`]) and the direct-call path from `stack_launch`.
///
/// `cancel_token` lets an outer party give up the start in flight: the
/// idle/max-timeout watchdog of a launch, a stack reset, or the cancel of the
/// `node_run` goal. Cancelled before the spawn, the pipeline returns without
/// starting anything. Cancelled after the spawn and before the
/// `Starting → Running` commit, it gives up the instance through
/// `StartAbandon::give_up`: an instance that answered ready and still runs is
/// stopped through its shutdown request, any other has its process group
/// killed, and `abort_started` then removes its `Starting` entry.
pub(crate) async fn run_node_run(
    goal: NodeRunGoal,
    runtime_config: RuntimeConfig,
    action_context: NodeRunActionContext,
    feedback_tx: mpsc::UnboundedSender<FeedbackLine>,
    log: ActionLog,
    sender_instance_id: String,
    cancel_token: CancellationToken,
) -> std::result::Result<NodeRunResult, WorkStop> {
    let process_context = ProcessNodeRunContext {
        action: action_context,
        announcer: Announcer::new(log, feedback_tx),
        sender_instance_id,
    };
    let outcome = run_node(
        Arc::new(goal),
        runtime_config,
        process_context,
        cancel_token,
        None,
    )
    .await;
    outcome.into_result()
}

/// Starts the next process of a `restarting` instance from what its slot
/// kept; the supervisor reads the outcome whole.
pub(crate) async fn run_node_respawn(
    goal: NodeRunGoal,
    runtime_config: RuntimeConfig,
    action_context: NodeRunActionContext,
    feedback_tx: mpsc::UnboundedSender<FeedbackLine>,
    log: ActionLog,
    cancel_token: CancellationToken,
    respawn: Respawn,
) -> RunOutcome {
    let process_context = ProcessNodeRunContext {
        sender_instance_id: action_context.caller_instance_id.clone(),
        action: action_context,
        announcer: Announcer::new(log, feedback_tx),
    };
    run_node(
        Arc::new(goal),
        runtime_config,
        process_context,
        cancel_token,
        Some(respawn),
    )
    .await
}

/// Runs [`process_node_run`] and catches its panics, which end the run as a
/// start failure. A start the panic left in flight is ended as a failed
/// start is (see [`end_abandoned_start`]).
async fn run_node(
    goal: Arc<NodeRunGoal>,
    runtime_config: RuntimeConfig,
    process_context: ProcessNodeRunContext,
    cancel_token: CancellationToken,
    respawn: Option<Respawn>,
) -> RunOutcome {
    let log_for_panic = process_context.announcer.log().clone();
    let node_stack = Arc::clone(&process_context.action.node_stack);
    let relationships = process_context.action.relationships.clone();
    let instance_id = runtime_config.node_instance.instance_id.clone();
    let run = start_run(&goal, respawn.as_ref());
    match AssertUnwindSafe(process_node_run(
        goal,
        runtime_config,
        process_context,
        cancel_token,
        respawn,
    ))
    .catch_unwind()
    .await
    {
        Ok(outcome) => outcome,
        Err(panic_payload) => {
            let msg = format!(
                "node_run task panicked: {}",
                super::panic_message(&*panic_payload)
            );
            tracing::error!("{}", msg);
            log_for_panic.error(&msg);
            let start_open =
                end_abandoned_start(&node_stack, &relationships, &instance_id, &run).await;
            // A respawn past its commit, or whose slot is gone, left nothing of
            // its own: the exit or the stop that followed its commit takes the
            // next attempt, so the panic takes none.
            if start_open || matches!(run, StartRun::New(_)) {
                RunOutcome::StartFailed(msg)
            } else {
                RunOutcome::Gone(msg)
            }
        }
    }
}

/// Ends the start `run` left in flight when it panicked, as a failed start
/// ends: kills the group its process leads (a container's in-VM group
/// included), dissolves the pairs it reserved after its fork, then undoes its
/// slot ([`NodeEntity::undo_abandoned_start`]). A slot not starting for
/// `run` is left alone. Returns whether the slot was still `run`'s: its start
/// in flight, or, for a respawn, the restart it had not begun.
async fn end_abandoned_start(
    node_stack: &NodeStack,
    relationships: &RelationshipCoordinators,
    instance_id: &Name,
    run: &StartRun,
) -> bool {
    let Some((_, entity)) = node_stack.find_instance_and_entity_any_state(instance_id) else {
        return false;
    };
    if let Some(group) = NodeEntity::abandoned_start_group(&entity, instance_id, run) {
        group.force_kill(instance_id.as_str()).await;
        relationships
            .pairing()
            .dissolve_for_instance(instance_id.as_str())
            .await;
    }
    NodeEntity::undo_abandoned_start(&entity, instance_id, run).await
}

/// The run a start makes: a new instance's from `goal`, which its slot
/// keeps for its restarts, or a respawn's from its first start's goal and
/// the restarts before it.
fn start_run(goal: &Arc<NodeRunGoal>, respawn: Option<&Respawn>) -> StartRun {
    match respawn {
        None => StartRun::New(Arc::clone(goal)),
        Some(respawn) => StartRun::Respawn {
            goal: Arc::clone(&respawn.first_start_goal),
            restart_count: respawn.restart_count,
        },
    }
}

/// What the next process of a `restarting` instance takes from its slot
/// beyond its goal: the pairs it held, the attempt it is, the policy it was
/// first started under, and the goal of its first start and the restarts it
/// has made, which name its start.
pub(crate) struct Respawn {
    pub(crate) held_pairs: Vec<PlannedPair>,
    pub(crate) attempt: NonZeroU32,
    pub(crate) restart: config::node::ResolvedRestart,
    pub(crate) first_start_goal: Arc<NodeRunGoal>,
    pub(crate) restart_count: u32,
}

async fn handle_goal_request(
    pending: PendingGoal,
    action_context: NodeRunActionContext,
    gate: ConcurrencyGate,
) {
    let sender_instance_id = pending.instance_id().to_string();

    let goal = match NodeRunGoal::decode(pending.request_bytes()) {
        Ok(goal) => goal,
        Err(e) => {
            refuse_goal(pending, invalid_payload(e)).await;
            return;
        }
    };

    // Before the gate, because the gate is per-action and this exclusion is
    // per-machine: a coordinator halfway through replacing this stack must not
    // race a locally-typed `peppy node run`.
    let admission = match action_context.slice_ownership.admit_node_goal(&goal) {
        Ok(admission) => admission,
        Err(refusal) => {
            refuse_goal(pending, refusal).await;
            return;
        }
    };

    let generation = match gate.try_admit(goal.timeout_secs, false) {
        // `node_run` never forces, so nothing is ever superseded here.
        super::gate::Admission::Admitted { generation, .. } => generation,
        super::gate::Admission::AlreadyRunning { remaining_secs } => {
            refuse_goal(
                pending,
                Failure::new(
                    DaemonFailureKind::Busy,
                    format!("action already in progress (times out in {remaining_secs}s)"),
                ),
            )
            .await;
            return;
        }
    };

    // This daemon owns the runtime identity of every node it spawns, so it
    // ASSEMBLES the config rather than accepting one: `node_name`, `tag`, and
    // `bound_core_node` come from the goal and from this daemon's own state,
    // so they cannot disagree. It is also what lets a peer start a node a
    // coordinator planned: a coordinator-assembled config would name the
    // coordinator's router, which no node on this machine can reach.
    let runtime_config = match assemble_runtime_config(&goal, &action_context).await {
        Ok(config) => config,
        Err(error_msg) => {
            gate.clear_running();
            refuse_goal(pending, Failure::new(PeppyFailureKind::Rejected, error_msg)).await;
            return;
        }
    };

    let instance_id_str = runtime_config.node_instance.instance_id.as_str();

    debug!(
        "Received `node_run` goal from {sender_instance_id}, node={}:{}, instance_id={}",
        goal.node_name, goal.tag, instance_id_str,
    );

    // The run log is named by the instance id, so a run under an id the stack
    // tracks is refused before it opens one, and the tracked instance's run
    // log keeps its lines.
    if let Some(refusal) = tracked_id_refusal(
        &action_context.node_stack,
        &action_context.core_node_name,
        &runtime_config.node_instance.instance_id,
        &goal.node_name,
        &goal.tag,
    ) {
        gate.clear_running();
        refuse_goal(
            pending,
            Failure::new(PeppyFailureKind::PreconditionFailed, refusal),
        )
        .await;
        return;
    }

    let log = match ActionLog::for_run(
        &action_context.peppy_dirs,
        action_context.node_stack.log_exporter().clone(),
        &goal.node_name,
        &goal.tag,
        instance_id_str,
        goal.launch_id.as_deref(),
    ) {
        Ok(log) => log,
        Err(error_msg) => {
            debug!("{}", error_msg);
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
    debug!("Created log file for node run: {}", log_path.display());

    // `accept` registers the per-goal context before replying accepted.
    let Some(goal_ctx) = accept_goal(
        pending,
        super::encode_response_or_err(
            "node_run_goal",
            NodeRunGoalResponse::new(&log_path).encode(),
        ),
    )
    .await
    else {
        gate.clear_running();
        return;
    };

    let feedback_publisher = goal_ctx
        .feedback_publisher()
        .expect("node_run declares a feedback topic");
    let gate_for_task = gate.clone();
    // A stack reset cancels the stack's token; the goal's caller cancels
    // this goal's own, which descends from it.
    let reset = action_context.slice_ownership.stack.cancellation();
    let cancellation = reset.child_token();
    let reset_grace = action_context.node_stack.shutdown_grace();
    tokio::spawn(async move {
        // Frees the gate slot on every exit: explicitly before the end on the
        // normal path (via `release_then_end` below), or on unwind for a
        // panic. A no-op if a later goal already took over.
        let slot = gate_for_task.into_slot_guard(generation);
        let (feedback_tx, mut feedback_rx) = mpsc::unbounded_channel::<FeedbackLine>();

        // The node process outlives the action: once `node_run` reports the
        // instance healthy and committed, the node keeps running and its
        // output readers hold the feedback channel open. Awaiting a forwarder
        // task to learn when feedback ends would therefore hang forever.
        // Instead, drive the work future and forward feedback in the same
        // task, and stop forwarding once the work returns.
        let work = run_node_run(
            goal,
            runtime_config,
            action_context,
            feedback_tx,
            log,
            sender_instance_id,
            cancellation.clone(),
        );
        let work = under_goal_cancel(&goal_ctx, &cancellation, work);
        let work = crate::services::node::gate::finish_on_reset(
            work,
            &reset,
            crate::services::node::gate::reset_drain_budget(reset_grace),
            || {
                Err(WorkStop::Cancelled(Failure::new(
                    PeppyFailureKind::AttemptFailed,
                    "node run cancelled by stack reset",
                )))
            },
        );
        let mut work = std::pin::pin!(work);

        let mut feedback_open = true;
        let result = loop {
            tokio::select! {
                biased;
                outcome = &mut work => break outcome,
                maybe_line = feedback_rx.recv(), if feedback_open => match maybe_line {
                    Some(line) => publish_node_run_feedback(&feedback_publisher, line).await,
                    None => feedback_open = false,
                },
            }
        };

        // `run_node_run` returns only after its internal feedback flush, so any
        // lines still buffered here are the final ones and no more will arrive.
        // Drain them before the end emits the end-of-stream sentinel so the
        // sentinel never races ahead of the last feedback line.
        while let Ok(line) = feedback_rx.try_recv() {
            publish_node_run_feedback(&feedback_publisher, line).await;
        }

        // A start that a cancel gave up ends cancelled, with the reason of
        // the cancel: the goal's caller or its gone sender, or a stack reset.
        let ending = GoalEnding::of(
            result.map(|started| started.encode()),
            cancel_reason(&goal_ctx, &reset),
        );
        drop(admission);
        slot.release_then_end(&goal_ctx, ending).await;
    });
}

/// Publishes one `node_run` feedback line onto the goal's feedback stream.
///
/// Encoding failures are intentionally dropped: a single malformed line should
/// not abort the run, and the line is already captured verbatim in the
/// per-instance log file.
async fn publish_node_run_feedback(publisher: &ActionFeedbackPublisher, line: FeedbackLine) {
    if let Ok(payload) = NodeRunFeedback::from_stream(line.stream, &line.line).encode() {
        let _ = publisher.publish(payload).await;
    }
}

/// Binds each daemon target of `manifest`, a `depends_on.daemon` entry, to
/// `daemon` under its per-boot instance id: the one producer of a daemon
/// target, the daemon of the coordinator of the launch that started the
/// instance, or the daemon that runs an instance of no launch. The daemon
/// binds them itself on every path that starts an instance, a launch, a
/// join, `peppy node run` and a restart, so a plan never names this
/// producer, and a binding that a plan writes for a daemon target is
/// replaced.
fn bind_daemon_targets(
    slot_bindings: &mut config::runtime::SlotBindings,
    manifest: &config::node::Manifest,
    daemon: &config::runtime::ProducerRef,
) {
    for target in manifest.depends_on.iter().flat_map(|deps| &deps.daemon) {
        slot_bindings.insert(
            target.link_id.clone(),
            config::runtime::BoundProducers::from(daemon.clone().at(target.endpoint())),
        );
    }
}

/// Closes the add-to-start window.
///
/// A federated coordinator validated this instance's whole plan (slots,
/// cardinality, pairing roles, sha pins) against the manifest it resolved
/// for the launch, and the add phase staged exactly those bytes here. If
/// something has since replaced the entity in this stack, the plan was never
/// checked against what is about to be spawned, so refuse rather than start
/// a node under a validation that no longer applies.
///
/// `planned` is `None` on the in-process launch path, where planner and spawner
/// are the same daemon reading the same entity and there is no window to close.
///
/// Free-standing so the refusal can be exercised without a spawn: the branch
/// exists precisely to stop a spawn, and a mistake in it is invisible until a
/// federated launch silently runs the wrong manifest.
fn refuse_stale_manifest(
    node_name: &str,
    tag: &str,
    planned: Option<&str>,
    node_config: &config::node::NodeConfig,
) -> std::result::Result<(), String> {
    let Some(expected) = planned else {
        return Ok(());
    };
    let actual = super::manifest_fingerprint(node_config)?;
    if actual == expected {
        return Ok(());
    }
    Err(format!(
        "manifest for `{node_name}:{tag}` changed since the launch was planned \
         (planned against {expected}, this daemon now resolves {actual}). \
         Re-run the launch so the plan is validated against the current manifest."
    ))
}

/// What preparing Apptainer for a container start found.
enum ApptainerSetup {
    /// On the heap: the facade is much larger than the message of the other
    /// outcomes.
    Ready(Box<containers::Apptainer>),
    /// Apptainer did not initialize, or its task panicked.
    InitFailed(String),
    /// The check of the start's host mounts against the containers running
    /// refused the start, or could not run.
    Refused(String),
}

/// Refuses a container start whose host mounts cannot be registered without
/// restarting the execution environment underneath containers already running
/// in it.
///
/// The instance being started is not in the stack yet, so it cannot be in
/// `running`; every id there belongs to a node this start would kill.
fn refuse_restart_over_running_containers(
    apptainer: &containers::Apptainer,
    resolved_mount_paths: &[String],
    peppy_dirs: &PeppyDirs,
    node_stack: &NodeStack,
    instance_id: &str,
) -> std::result::Result<(), String> {
    // The same set the start is about to register: what the node binds, plus
    // the peppy root that holds its image, working dir and runtime config.
    let root = peppy_dirs
        .root()
        .to_str()
        .ok_or_else(|| "peppy root path is not valid UTF-8".to_string())?;
    let mut sources: Vec<&str> = resolved_mount_paths
        .iter()
        .map(|mount| containers::mount_spec_source(mount))
        .collect();
    sources.push(root);

    let needs_restart = apptainer
        .host_mounts_need_restart(&sources)
        .map_err(|e| format!("Failed to check the container host mounts: {e}"))?;
    if !needs_restart {
        return Ok(());
    }

    match restart_refusal(instance_id, &node_stack.live_container_instance_ids()) {
        Some(refusal) => Err(refusal),
        None => Ok(()),
    }
}

/// What to tell an operator whose start would cost them running containers,
/// and nothing when it costs them nothing.
///
/// Separated from the runtime query so the wording and the "only when something
/// would die" rule are checkable on any platform, including the Linux hosts
/// where no execution environment can restart in the first place.
fn restart_refusal(instance_id: &str, running: &[String]) -> Option<String> {
    if running.is_empty() {
        return None;
    }
    Some(format!(
        "cannot start `{instance_id}`: its bind mounts are not visible to the container \
         execution environment yet, and making them visible restarts it, which would stop the \
         container node(s) already running here ({}). Stop them first, or start everything in \
         one `peppy stack launch`, which prepares a machine's mounts before it runs anything.",
        running.join(", ")
    ))
}

/// The instance supplying `domain`, for a domain this machine hosts.
fn local_publisher_of(
    node_stack: &NodeStack,
    domain: &config::runtime::ClockDomainId,
) -> Option<Name> {
    node_stack.instance_clocks().into_iter().find_map(|clock| {
        (clock.binding.published_domain() == Some(domain)).then_some(clock.instance_id)
    })
}

/// The state of the slot a reader names as its publisher, when that slot
/// publishes `domain`.
fn publisher_state(
    node_stack: &NodeStack,
    publisher: &config::runtime::ProducerRef,
    domain: &config::runtime::ClockDomainId,
) -> Option<InstanceState> {
    let publisher_id = Name::new(&publisher.instance_id).ok()?;
    node_stack
        .find_instance_and_entity_any_state(&publisher_id)
        .filter(|(slot, _)| slot.clock().published_domain() == Some(domain))
        .map(|(slot, _)| slot.state())
}

/// What a reader's start does about a clock domain this machine hosts.
#[derive(Debug, PartialEq)]
enum DomainGate {
    /// The publisher the reader names supplies the domain.
    Start,
    /// Another instance supplies the domain.
    SuppliedBy(Name),
    /// The publisher awaits its restart: a respawn fails, and the reader's
    /// next attempt looks again; a first start is refused.
    AwaitPublisher,
    /// No instance supplies the domain, nor will one.
    Gone,
}

/// Decides a reader's [`DomainGate`] from the instance supplying the domain,
/// `supplier`, the id of the publisher the reader names, `named`, and that
/// slot's state when it publishes the domain, `named_state`. A publisher
/// that reached a process between the two reads supplies the domain.
fn domain_gate(
    supplier: Option<Name>,
    named: &str,
    named_state: Option<InstanceState>,
) -> DomainGate {
    match (supplier, named_state) {
        (Some(owner), _) if owner.as_str() != named => DomainGate::SuppliedBy(owner),
        (Some(_), _) => DomainGate::Start,
        (None, Some(state)) if state.has_process() => DomainGate::Start,
        (None, Some(InstanceState::Restarting)) => DomainGate::AwaitPublisher,
        (None, _) => DomainGate::Gone,
    }
}

/// Why the respawn of a reader is refused, whose clock domain ended: the
/// ended domain, and what publishes its name now.
fn gone_domain_refusal(
    domain: &config::runtime::ClockDomainId,
    republished_by: Option<Name>,
) -> String {
    let name = &domain.name;
    let gone = format!("the clock domain it reads, `{domain}`, ended with its publisher");
    match republished_by {
        Some(publisher) => {
            format!("{gone}, and `{publisher}` publishes `{name}` again as a new domain")
        }
        None => format!("{gone}, and nothing publishes `{name}` now"),
    }
}

/// The refusal of a new instance `instance_id` of `node_name:node_tag` while
/// the stack tracks the id, in any state: an instance of the same node is
/// named with its state and what frees the id, one of another node with that
/// node. A `node_run` goal asks before it opens its run log, which is named
/// by the id.
fn tracked_id_refusal(
    node_stack: &NodeStack,
    core_node: &str,
    instance_id: &Name,
    node_name: &str,
    node_tag: &str,
) -> Option<String> {
    if let Some(refusal) = id_held_by_another_node(node_stack, instance_id, node_name, node_tag) {
        return Some(refusal);
    }
    let state = node_stack.instance_state(instance_id.as_str())?;
    Some(core_node_api::duplicate_instance_id_message(
        instance_id.as_str(),
        node_name,
        node_tag,
        core_node,
        state,
    ))
}

/// The refusal of `instance_id` for `node_name:node_tag` while an instance of
/// another node holds the id anywhere in the stack (spec rule 7: ids are
/// unique across the stack).
fn id_held_by_another_node(
    node_stack: &NodeStack,
    instance_id: &Name,
    node_name: &str,
    node_tag: &str,
) -> Option<String> {
    let (existing_name, existing_tag) =
        node_stack.find_entity_label_for_instance_id_any_state(instance_id)?;
    (existing_name != node_name || existing_tag != node_tag).then(|| {
        format!(
            "Instance ID `{instance_id}` is already tracked by `{existing_name}`:{existing_tag}; \
             instance_ids must be unique across the entire stack"
        )
    })
}

async fn process_node_run(
    goal: Arc<NodeRunGoal>,
    mut runtime_config: RuntimeConfig,
    ctx: ProcessNodeRunContext,
    cancel_token: CancellationToken,
    respawn: Option<Respawn>,
) -> RunOutcome {
    let sender_instance_id = ctx.sender_instance_id.as_str();
    let NodeRunGoal {
        node_name,
        tag,
        env_vars,
        requested_pairs,
        vacant_pairs,
        covered_pairs,
        planned_observations,
        manifest_sha256,
        lifecycle_watchers,
        launch_id,
        restart: restart_request,
        launch_variables,
        ..
    } = (*goal).clone();
    let mut env_vars = match super::validate_goal_env_vars(&env_vars) {
        Ok(vars) => vars,
        Err(e) => {
            let msg = e.to_string();
            return refuse(&ctx, PeppyFailureKind::Rejected, msg);
        }
    };
    super::add_held_launch_values(
        &mut env_vars,
        &launch_variables,
        &ctx.action.daemon_defaults.held_launch_values,
    );

    let instance_id = runtime_config.node_instance.instance_id.clone();
    let instance_id_str = runtime_config.node_instance.instance_id.as_str();

    debug!(
        "Processing `node_run` from {sender_instance_id}, node={}:{}, instance_id={}",
        node_name, tag, instance_id_str
    );

    let Some(entity_handle) = ctx.action.node_stack.find(&node_name, &tag) else {
        let msg = format!(
            "Node '{node_name}:{tag}' not found in node stack. \
                 Run `peppy stack list` to see the nodes in the stack, or `peppy node add <dir>` \
                 to add it from its directory."
        );
        return refuse(&ctx, PeppyFailureKind::Rejected, msg);
    };

    // Stack-wide `instance_id` uniqueness (spec rule 7): reject if the
    // candidate id is already tracked by a *different* `(node_name,
    // node_tag)` anywhere in the stack. The validator catches this at
    // plan time (`peppy node run` / launcher); this is the daemon's
    // defensive backstop at the trust boundary. Same-entity collisions
    // are caught by `prepare_and_spawn` under its write lock.
    if let Some(msg) =
        id_held_by_another_node(&ctx.action.node_stack, &instance_id, &node_name, &tag)
    {
        return refuse(&ctx, PeppyFailureKind::PreconditionFailed, msg);
    }

    // A simulated domain is identified by its name and the machine hosting its
    // publisher, so this daemon admits one publisher per name and only for a
    // domain hosted here. Both keep `--clock <name>` addressing one stream.
    let clock_binding = runtime_config.node_instance.framework.clock.clone();
    if let Some(domain) = clock_binding.domain()
        && clock_binding.is_publisher()
    {
        if domain.core_node.as_str() != ctx.action.core_node_name {
            let msg = format!(
                "clock domain `{}` is hosted on `{}`, and this machine is `{}`; \
                 start its publisher on `{}`",
                domain.name, domain.core_node, ctx.action.core_node_name, domain.core_node,
            );
            return refuse(&ctx, PeppyFailureKind::Rejected, msg);
        }
        if let Some(owner) = ctx.action.node_stack.clock_domain_publisher(&domain.name)
            && owner != instance_id
        {
            let held = if ctx.action.node_stack.instance_state(owner.as_str())
                == Some(InstanceState::Restarting)
            {
                "is kept by"
            } else {
                "is already published by"
            };
            let msg = format!(
                "clock domain `{name}` {held} `{owner}` on `{core_node}`; choose another name, \
                 or stop that instance with {stop}",
                name = domain.name,
                core_node = ctx.action.core_node_name,
                stop = core_node_api::stop_command(owner.as_str(), &ctx.action.core_node_name),
            );
            return refuse(&ctx, PeppyFailureKind::PreconditionFailed, msg);
        }
    }

    // A consumer names the whole identity of the domain it reads and the
    // instance supplying it. This daemon settles a domain hosted here against
    // its own stack; one hosted elsewhere is settled by the machine the
    // identity names, which is the machine its publisher runs on.
    if let Some(domain) = clock_binding.domain()
        && let Some(publisher) = clock_binding.publisher_ref()
    {
        if publisher.core_node != domain.core_node.as_str() {
            let msg = format!(
                "clock domain `{domain}` is hosted on `{}`, and this goal names a publisher \
                 on `{}`; `peppy clock list` shows each domain and the machine hosting it",
                domain.core_node, publisher.core_node,
            );
            return refuse(&ctx, PeppyFailureKind::Rejected, msg);
        }
        if domain.core_node.as_str() == ctx.action.core_node_name {
            let supplier = local_publisher_of(&ctx.action.node_stack, domain);
            let named_publisher = match supplier {
                Some(_) => None,
                None => publisher_state(&ctx.action.node_stack, publisher, domain),
            };
            let respawning = respawn.is_some();
            match domain_gate(supplier, &publisher.instance_id, named_publisher) {
                DomainGate::Start => {}
                DomainGate::AwaitPublisher if respawning => {
                    let msg = format!(
                        "its clock publisher `{}` is restarting; the next attempt of this \
                         instance looks for `{domain}` again",
                        publisher.instance_id
                    );
                    ctx.announcer.log().error(&msg);
                    return RunOutcome::StartFailed(msg);
                }
                DomainGate::AwaitPublisher => {
                    let msg = format!(
                        "its clock publisher `{publisher}` is restarting; run this again once \
                         `{publisher}` is running",
                        publisher = publisher.instance_id
                    );
                    return refuse(&ctx, PeppyFailureKind::PreconditionFailed, msg);
                }
                DomainGate::Gone => {
                    let msg = if respawning {
                        gone_domain_refusal(
                            domain,
                            ctx.action.node_stack.clock_domain_publisher(&domain.name),
                        )
                    } else {
                        format!(
                            "clock domain `{domain}` is not running on `{}`; `peppy clock list` \
                             shows the domains this federation hosts, or declare one with \
                             `peppy node run <name>:<tag> --publish-clock {}`",
                            ctx.action.core_node_name, domain.name,
                        )
                    };
                    return refuse(&ctx, PeppyFailureKind::PreconditionFailed, msg);
                }
                DomainGate::SuppliedBy(owner) => {
                    let msg = format!(
                        "clock domain `{domain}` is supplied by `{}`, and this goal names \
                         `{}`; `peppy clock list` shows each domain and the instance \
                         supplying it",
                        owner.as_str(),
                        publisher.instance_id,
                    );
                    return refuse(&ctx, PeppyFailureKind::Rejected, msg);
                }
            }
        }
    }

    let node_config = {
        let guard = entity_handle.read();
        if guard.artifact_path().is_none() {
            let msg = format!(
                "Node '{node_name}:{tag}' is added but not built, run `peppy node build {node_name}:{tag}` first."
            );
            drop(guard);
            return refuse(&ctx, PeppyFailureKind::PreconditionFailed, msg);
        }
        guard.config().clone()
    };

    if let Err(msg) =
        refuse_stale_manifest(&node_name, &tag, manifest_sha256.as_deref(), &node_config)
    {
        return refuse(&ctx, PeppyFailureKind::PreconditionFailed, msg);
    }

    // The daemon of the coordinator serves the daemon interfaces of a
    // launch; an instance of no launch reaches the daemon that runs it.
    let stack_daemon = launch_id
        .as_deref()
        .and_then(|launch_id| ctx.action.slice_ownership.daemon_of_launch(launch_id))
        .unwrap_or_else(|| {
            config::runtime::ProducerRef::new(
                &ctx.action.core_node_name,
                &ctx.action.caller_instance_id,
            )
        });
    bind_daemon_targets(
        &mut runtime_config.node_instance.slot_bindings,
        &node_config.manifest,
        &stack_daemon,
    );

    if launch_id.is_none() && respawn.is_none() {
        let instance =
            config::runtime::ProducerRef::new(&ctx.action.core_node_name, instance_id_str);
        let bindings = &runtime_config.node_instance.slot_bindings;
        let calls = super::calls::calls_of(&instance, &node_config, bindings);
        if let Err((kind, msg)) = super::calls::check_calls(&ctx.action, &instance, calls).await {
            return refuse(&ctx, kind, msg);
        }
    }

    // The policy of a new instance, resolved here for every path that starts
    // one: the goal's say against the node's own manifest. A respawn keeps
    // its slot's.
    let restart = match &respawn {
        None => {
            daemon_config::launcher::resolve_restart(restart_request, node_config.framework.restart)
        }
        Some(respawn) => respawn.restart,
    };

    let setup_budget = SetupBudget::resolve(
        &node_name,
        &tag,
        node_config.execution.setup_timeout_secs,
        ctx.action.default_setup_timeout,
    );

    // Pairing pre-spawn check (the trust-boundary twin of the CLI preflight
    // and the launcher validator): coverage of every required slot, and
    // resolution of each requested target to one concrete peer slot. Loud
    // failure here costs nothing: no process has been spawned yet. The
    // actual registry reservation happens after `prepare_and_spawn`, once
    // this instance exists in the stack (in `Starting`).
    let pairing_deps = node_config
        .manifest
        .depends_on
        .as_ref()
        .map_or_default(|d| d.pairings.as_slice());
    // The goal carries each vacancy's reason as text; this is where it becomes
    // the domain type the validator and the feedback line both speak.
    let vacant_reasons = match vacant_pairs
        .iter()
        .map(|(link_id, reason)| {
            VacantReason::new(reason)
                .map(|reason| (link_id.clone(), reason))
                .map_err(|e| format!("pairing slot `{link_id}`: {e}"))
        })
        .collect::<std::result::Result<BTreeMap<_, _>, String>>()
    {
        Ok(reasons) => reasons,
        Err(msg) => {
            return refuse(&ctx, PeppyFailureKind::Rejected, msg);
        }
    };

    // Snapshot + claims are read under two short read locks, and only when
    // this run involves pairing at all; the registry re-validates at
    // reserve time, so plan-phase staleness is safe.
    // A respawn requests the pairs its slot held once it is running, so it
    // plans none here.
    let planned_pairs = if respawn.is_some()
        || (pairing_deps.is_empty()
            && requested_pairs.is_empty()
            && vacant_pairs.is_empty()
            && covered_pairs.is_empty())
    {
        Vec::new()
    } else {
        let snapshot = ctx.action.node_stack.pairing_node_snapshots();
        let live_pairs = ctx.action.node_stack.live_pairs();
        // The clock rule a launch applies to its plan, applied here to the
        // stack this instance joins: this daemon holds the clock every
        // instance on it reads, and the goal that named this one is untrusted.
        let clocks = daemon_config::launcher::ResolvedClocks::of_running(
            ctx.action
                .node_stack
                .instance_clocks()
                .into_iter()
                .map(|clock| (clock.instance_id.as_str().to_owned(), clock.binding))
                .chain(std::iter::once((
                    instance_id_str.to_owned(),
                    clock_binding.clone(),
                ))),
        );
        let request = super::pairing::PairingRequest {
            node_name: &node_name,
            node_tag: &tag,
            instance_id: instance_id_str,
            pairing_deps,
            requested: &requested_pairs,
            vacant: &vacant_reasons,
            covered: &covered_pairs,
        };
        match plan_requested_pairs(
            &snapshot,
            &live_pairs,
            &request,
            &ctx.action.core_node_name,
            &clocks,
        ) {
            Ok(p) => p,
            Err(msg) => {
                return refuse(&ctx, PeppyFailureKind::PreconditionFailed, msg);
            }
        }
    };
    for (link_id, reason) in &vacant_reasons {
        ctx.announcer
            .line(vacant_slot_feedback(instance_id_str, link_id, reason));
    }
    for (link_id, peer) in covered_pairs
        .iter()
        .flat_map(|(link_id, targets)| targets.iter().map(move |target| (link_id, target)))
    {
        ctx.announcer.line(format!(
            "pairing slot `{link_id}` starts unpaired; it will be paired automatically \
                 when planned peer instance `{peer}` starts"
        ));
    }

    let sccache_injected =
        super::inject_rust_build_env(&mut env_vars, node_config.execution.language);
    if sccache_injected {
        ctx.announcer.line("Using sccache for Rust compilation");
    }
    super::inject_node_runtime_env(
        &mut env_vars,
        node_config.manifest.name.as_str(),
        node_config.manifest.tag.as_str(),
    );

    // Apply any `$default` fallbacks from the schema before spawning, so the
    // spawned node sees a complete arg set and mount path resolution below
    // can find every referenced value. Type checks and unknown-key checks
    // are deferred to peppylib's `Processor::new_daemon` inside the spawned
    // node, where errors surface alongside any other startup failures.
    let missing = apply_parameter_defaults(
        &mut runtime_config.node_instance.arguments,
        &node_config.execution.parameters,
    );
    if !missing.is_empty() {
        let msg = format!("Missing required parameters: {}", missing.join(", "));
        return refuse(&ctx, PeppyFailureKind::Rejected, msg);
    }

    let is_container = node_config.execution.container.is_some();

    let container_config = node_config.execution.container.as_ref();
    let raw_mount_paths = container_config
        .and_then(|c| c.mount_paths.as_deref())
        .unwrap_or_default();
    // Parameter substitution first, then `~` expansion: this daemon is the
    // machine the instance runs on, so its home is the right one. The launch
    // coordinator's copy of these specs stays unexpanded (see
    // `resolve_mount_path_parameters`), because its per-machine mount lists
    // travel to peers whose home is not the coordinator's.
    let resolved_mount_paths = match resolve_mount_path_parameters(
        raw_mount_paths,
        &runtime_config.node_instance.arguments,
    )
    .and_then(expand_home_in_mount_specs)
    .and_then(|paths| refuse_data_root_mounts(paths, ctx.action.peppy_dirs.root()))
    {
        Ok(paths) => paths,
        Err(msg) => {
            return refuse(&ctx, PeppyFailureKind::Rejected, msg);
        }
    };

    // A container's transport depends on whether it shares the host network
    // namespace, which `host_gateway()` reports:
    //
    //  - Lima (macOS): `Some(gateway)`: the container runs in a VM, a separate
    //    namespace. It reaches a router on the macOS host only through the Lima
    //    gateway, and peer locators advertised inside the guest (the VM's own
    //    addresses) are unreachable from the host, so it cannot form direct
    //    peer links. Route it through the router as a client (gossip forced off).
    //    A host-local router address is rewritten to the gateway; an external
    //    router on another host stays unchanged.
    //  - Native (Linux): `None`: Apptainer shares the host network namespace,
    //    so `127.0.0.1` already reaches the host router and the node follows the
    //    daemon's messaging topology exactly like a process node.
    // A container in a VM also stamps its messages with the clock of the VM,
    // which the topic monitor measures.
    let (container_gateway, clock_host) = if is_container {
        // Both halves are blocking work (building the facade probes the host
        // runtime, and the refusal below reads the execution environment's
        // config off disk), so they share one trip to the blocking pool rather
        // than doing file I/O on an async worker.
        //
        // The refusal is there because starting this container may have to make
        // a host path visible to the execution environment, and on a VM backend
        // that means restarting it, which kills every container already in it.
        // A stack launch prepares a machine's mounts while its slice is empty
        // precisely so this never bites; anything else reaching here (a `peppy
        // node run` against a live stack, say) is refused rather than paid for
        // by the nodes already running.
        let mount_paths = resolved_mount_paths.clone();
        let peppy_dirs = ctx.action.peppy_dirs.clone();
        let node_stack = Arc::clone(&ctx.action.node_stack);
        let starting_instance_id = instance_id_str.to_owned();
        let setup = tokio::task::spawn_blocking(move || {
            let apptainer = match containers::Apptainer::new() {
                Ok(apptainer) => apptainer,
                Err(e) => {
                    return ApptainerSetup::InitFailed(format!(
                        "Failed to initialize Apptainer: {e}"
                    ));
                }
            };
            match refuse_restart_over_running_containers(
                &apptainer,
                &mount_paths,
                &peppy_dirs,
                &node_stack,
                &starting_instance_id,
            ) {
                Ok(()) => ApptainerSetup::Ready(Box::new(apptainer)),
                Err(msg) => ApptainerSetup::Refused(msg),
            }
        })
        .await
        .unwrap_or_else(|e| {
            ApptainerSetup::InitFailed(format!("Apptainer initialization task failed: {e}"))
        });
        let apptainer = match setup {
            ApptainerSetup::Ready(apptainer) => *apptainer,
            ApptainerSetup::Refused(msg) => {
                return refuse(&ctx, PeppyFailureKind::PreconditionFailed, msg);
            }
            // A failed start, as one of the run itself: a restart's next
            // attempt initializes Apptainer again.
            ApptainerSetup::InitFailed(msg) => {
                ctx.announcer.log().error(&msg);
                return RunOutcome::StartFailed(msg);
            }
        };

        let clock_host = if apptainer.runs_in_a_vm() {
            ClockHost::Vm
        } else {
            ClockHost::Machine
        };
        (apptainer.host_gateway(), clock_host)
    } else {
        (None, ClockHost::Machine)
    };

    // Build the config the spawned process receives: a copy of `runtime_config`
    // with the daemon-global defaults applied (and, for a separate-namespace
    // container, the gateway host). Mutate a clone rather than `runtime_config`
    // because `instance_id_str` still borrows the latter, and the rest of this
    // function reads it. The container override wins: a separate-namespace
    // container always routes through the router as a client even in the peer
    // topology.
    let mut launch_config = runtime_config.clone();
    apply_daemon_defaults(
        &mut launch_config,
        &ctx.action.daemon_defaults,
        container_gateway.is_some(),
    );
    // The setup budget this daemon waits for, so the node can read it.
    launch_config.lifecycle.setup_timeout_secs = setup_budget.timeout;
    if let Some(gateway) = &container_gateway
        && is_host_local_router(&launch_config.messaging_host)
    {
        launch_config.messaging_host = gateway.to_string();
    }

    // Seed the boot config with each observer slot's planned member set,
    // stamped with current source generations and liveness. Observer
    // membership is otherwise delivered only after the instance reaches
    // Running, which its setup runs strictly before, so without the seed a
    // setup-time read sees every slot empty with nothing to distinguish "not
    // delivered yet" from "bound to nothing".
    launch_config.node_instance.observation_seeds = ctx
        .action
        .relationships
        .observation()
        .seed_for_spawn(&planned_observations);

    // The key file of this start of the instance: the instance signs its calls
    // to a daemon with it, and a daemon refuses an unsigned call.
    let issued_key = match ctx
        .action
        .daemon_defaults
        .keys
        .issue_instance_key(instance_id_str)
    {
        Ok(issued) => issued,
        Err(e) => {
            let msg = format!("Failed to write the key file of the instance: {e}");
            return refuse(&ctx, PeppyFailureKind::AttemptFailed, msg);
        }
    };
    launch_config.credential = Some(issued_key.path.clone());

    // The daemon of a device tells the processes of one instance apart by it.
    let process = ctx
        .action
        .relationships
        .contract_links()
        .count_process(&node_config);
    launch_config.node_instance.process = process;

    // Serialize once, after every mutation (synthesized defaults, topology + buffer
    // sizes, the gateway rewrite, the observation seeds and the key file), so the spawned
    // process receives the fully-resolved runtime config. Only `launch_config` is
    // serialized: `runtime_config` stays in its pre-defaulting state, which is what
    // the rest of this function goes on reading.
    let runtime_config_json5 = match json5::to_string(&launch_config) {
        Ok(json) => json,
        Err(e) => {
            let msg = format!("Failed to serialize runtime config: {e}");
            return refuse(&ctx, PeppyFailureKind::AttemptFailed, msg);
        }
    };

    // Set up the FeedbackSync + two-channel forwarder. The internal channel
    // feeds the entity's output readers; the forwarder copies lines onto the
    // daemon's external feedback topic and increments published_count so
    // FeedbackSync can detect quiescence.
    let feedback = RunFeedback {
        sync: FeedbackSync::new(),
        publish_enabled: Arc::new(AtomicBool::new(true)),
        quiet_window: drain_quiet_window(is_container),
    };

    let (internal_feedback_tx, mut internal_feedback_rx) =
        mpsc::unbounded_channel::<FeedbackLine>();
    let external_feedback_tx = ctx.announcer.feedback_tx().clone();
    let feedback_sync_publisher = feedback.sync.clone();
    tokio::spawn(async move {
        while let Some(line) = internal_feedback_rx.recv().await {
            let _ = external_feedback_tx.send(line);
            feedback_sync_publisher.increment_published();
        }
    });
    // The launch this instance belongs to, and so the launch owning a clock
    // domain it publishes. A goal names its launch only when a launch
    // dispatched it, and this daemon attributes it only while it holds that
    // launch's slice.
    let launch = launch_id
        .as_deref()
        .and_then(|launch_id| ctx.action.slice_ownership.slice_of(launch_id));
    let run_log_path = ctx.announcer.log().path();
    let start_ctx = node_stack::StartContext {
        core_node: &ctx.action.core_node_name,
        run_log_path: &run_log_path,
        instance_id: &instance_id,
        runtime_config_json5: &runtime_config_json5,
        slot_bindings: runtime_config.node_instance.slot_bindings.clone(),
        clock: runtime_config.node_instance.framework.clock.clone(),
        launch,
        copy: runtime_config.node_instance.copy.clone(),
        spawn: match &respawn {
            None => SpawnTarget::New(FirstStart {
                restart,
                goal: Arc::clone(&goal),
            }),
            Some(_) => SpawnTarget::Respawn,
        },
        env_vars: &env_vars,
        mount_paths_resolved: &resolved_mount_paths,
        credential: &issued_key.path,
        peppy_dirs: &ctx.action.peppy_dirs,
        output_sinks: node_stack::OutputSinks {
            announcer: Announcer::new(ctx.announcer.log().clone(), internal_feedback_tx.clone()),
            publish_enabled: Arc::clone(&feedback.publish_enabled),
            hooks: Arc::new(feedback.sync.clone()),
        },
    };
    // Reject early if an outer orchestrator already cancelled us; avoids
    // spawning a child process we're only going to tear down on the next line.
    if cancel_token.is_cancelled() {
        let msg = "cancelled before node process spawn".to_string();
        ctx.announcer.log().error(&msg);
        let _ = std::fs::remove_file(&issued_key.path);
        feedback.close(instance_id_str, false).await;
        return RunOutcome::Cancelled(msg);
    }

    let (child, started_ctx) = match NodeEntity::prepare_and_spawn(&entity_handle, start_ctx).await
    {
        Ok(t) => t,
        Err(e) => {
            let msg = e.to_string();
            ctx.announcer.log().error(&msg);
            feedback.close(instance_id_str, false).await;
            return match e {
                // A stop removed the slot the respawn was for, or claimed
                // the start before its spawn.
                node_stack::NodeStackError::RespawnTargetMissing { .. }
                | node_stack::NodeStackError::StartClaimed { .. } => RunOutcome::Gone(msg),
                _ => RunOutcome::StartFailed(msg),
            };
        }
    };

    ctx.action.relationships.contract_links().process_started(
        instance_id_str,
        process,
        &node_config,
        &runtime_config.node_instance.slot_bindings,
    );

    let abandon = StartAbandon {
        ctx: &ctx,
        entity_handle: &entity_handle,
        instance_id: &instance_id,
        feedback: &feedback,
    };

    // Reserve every planned pair now that this instance is registered (in
    // `Starting`). The registry re-validates under its own lock, so a peer
    // slot claimed by a concurrent `node_run` since the pre-spawn check
    // fails here, loudly, instead of double-pairing. Pins are NOT
    // delivered yet; that happens after the instance commits to Running.
    for pair in &planned_pairs {
        let Err(reserve_msg) = ctx.action.relationships.pairing().reserve(pair).await else {
            continue;
        };
        let reason = format!(
            "failed to reserve pair for slot `{}`: {reserve_msg}",
            pair.own.link_id
        );
        return abandon
            .give_up(
                child,
                started_ctx,
                StartStage::BeforeReady,
                StartFailure::Reason(reason),
            )
            .await;
    }

    let signal_target = NodeSignalTarget {
        messenger: &ctx.action.messenger,
        core_node_name: &ctx.action.core_node_name,
        caller_instance_id: &ctx.action.caller_instance_id,
        to_node_name: runtime_config.node_name.as_str(),
        to_node_tag: runtime_config.node_tag.as_str(),
        target_core_node: runtime_config.bound_core_node.as_str(),
        target_instance_id: instance_id_str,
    };

    debug!(
        "Successfully spawned node instance '{}', waiting for ready signal for {}s...",
        instance_id_str,
        ctx.action.node_startup_timeout.as_secs()
    );

    // Race the ready-signal wait against external cancellation. If the outer
    // idle/max-timeout watchdog or a stack reset cancels while the node is
    // quietly starting, its process group is killed and the `Starting`
    // instance unregistered; otherwise the OS processes outlive the launch
    // failure. The node does not listen for the shutdown request yet.
    let ready = tokio::select! {
        biased;
        () = cancel_token.cancelled() => Err(StartFailure::cancelled("ready-signal wait")),
        res = poll_startup_service(&signal_target, StartupProbe::Ready { first_start: respawn.is_none() }, ctx.action.node_startup_timeout, &child) => res.map(drop),
    };
    if let Err(failure) = ready {
        debug!(
            "Aborting node instance '{}' during ready wait: {}",
            instance_id_str, failure
        );
        return abandon
            .give_up(child, started_ctx, StartStage::BeforeReady, failure)
            .await;
    }

    debug!(
        "Node instance '{}' is ready, waiting for its setup...",
        instance_id_str
    );
    // A progress line: it restarts the run idle budget of a launch, here and
    // through the feedback a remote start relays, so a silent setup runs out
    // its setup budget and not the idle one.
    ctx.announcer
        .progress(setup_budget.ready_line(instance_id_str));

    // From the ready signal on, the node answers the shutdown request: a start
    // given up from here stops the instance cooperatively, so its shutdown
    // hooks run.
    //
    // A writer is linked to its devices before its setup returns, so a device
    // that excludes it fails the start. A restart keeps the process: a device
    // may have another writer since, and the other slots of the node work.
    let needs_all_links = respawn.is_none();
    let linked = tokio::select! {
        biased;
        () = cancel_token.cancelled() => Err(StartFailure::cancelled("the links of its writer slots")),
        refused = ctx.action.relationships.contract_links().link_writers(
            instance_id_str,
            &runtime_config.node_instance.slot_bindings,
            needs_all_links,
        ) => writer_links_outcome(&ctx, refused, needs_all_links),
    };
    if let Err(failure) = linked {
        return abandon
            .give_up(child, started_ctx, StartStage::AfterReady, failure)
            .await;
    }
    let setup = tokio::select! {
        biased;
        () = cancel_token.cancelled() => Err(StartFailure::cancelled("setup")),
        res = poll_startup_service(&signal_target, StartupProbe::Health(&setup_budget), setup_budget.duration(), &child) => res.map(drop),
    };

    // The endpoints the node bound during setup, read once it is healthy
    // (the runtime seals and offers them in the same post-setup step as
    // `node_health`) and expanded against this machine's addresses. A node
    // whose manifest declares none is never asked.
    let endpoints = match setup {
        Ok(()) if !node_config.execution.endpoints.is_empty() => {
            let host = host_addresses(&ctx.action.daemon_defaults.host_addresses);
            tokio::select! {
                biased;
                () = cancel_token.cancelled() => Err(StartFailure::cancelled("setup")),
                res = poll_startup_service(&signal_target, StartupProbe::Endpoints, NODE_ENDPOINTS_TIMEOUT, &child) => {
                    res.and_then(|reply| {
                        let response = NodeEndpointsResponse::decode(reply.as_ref()).map_err(|e| {
                            StartFailure::Reason(format!(
                                "failed to decode the node endpoints reply: {e}"
                            ))
                        })?;
                        expand_announcements(
                            instance_id_str,
                            &node_config.execution.endpoints,
                            response.endpoints,
                            &host,
                        )
                        .map_err(StartFailure::Reason)
                    })
                }
            }
        }
        Ok(()) => Ok(Vec::new()),
        Err(failure) => Err(failure),
    };
    let endpoints = match endpoints {
        Ok(endpoints) => endpoints,
        Err(failure) => {
            debug!(
                "Aborting node instance '{}' during setup: {}",
                instance_id_str, failure
            );
            return abandon
                .give_up(child, started_ctx, StartStage::AfterReady, failure)
                .await;
        }
    };
    debug!(
        "Health check passed for node instance '{}'",
        instance_id_str
    );
    // The writers that waited for this device get their turns now that its setup
    // returned. One that the device does not take fails the start of a launch,
    // whose plan links the two.
    let taken = tokio::select! {
        biased;
        () = cancel_token.cancelled() => Err(StartFailure::cancelled("the links of its writers")),
        refused = ctx.action.relationships.contract_links().device_running(
            instance_id_str,
            &node_config,
        ) => writer_links_outcome(&ctx, refused, respawn.is_none() && launch_id.is_some()),
    };
    if let Err(failure) = taken {
        return abandon
            .give_up(child, started_ctx, StartStage::AfterReady, failure)
            .await;
    }
    // Last chance to bail out cleanly: once `commit_started` succeeds the child
    // is owned by the stack and a late cancel would have to go through the
    // normal stop path instead of abort_started.
    if cancel_token.is_cancelled() {
        debug!(
            "Aborting node instance '{}' after health check: cancelled before commit",
            instance_id_str
        );
        return abandon
            .give_up(
                child,
                started_ctx,
                StartStage::AfterReady,
                StartFailure::Cancelled("cancelled before commit".to_owned()),
            )
            .await;
    }
    let group = started_ctx.group;
    let commit_result = NodeEntity::commit_started(
        &entity_handle,
        child,
        started_ctx,
        instance_id.clone(),
        endpoints.clone(),
        ctx.action.node_stack.time().now(),
    )
    .await;
    match commit_result {
        Ok(CommittedProcess {
            child: committed_child,
            container_scratch,
        }) => {
            // The registrations an exit takes are in place before the
            // exit watcher that takes them exists: this instance's own
            // observer slots, which the `on_instance_running` observer
            // branch below delivers whole, and the daemons that watch
            // its lifecycle, which the announcement below is for. A
            // respawn's goal carries the ones its slot kept, as joins
            // and removals edited them while it waited. Registering
            // is additive: every other instance's entry stands.
            if !planned_observations.is_empty() {
                ctx.action
                    .relationships
                    .observation()
                    .register_instance(instance_id_str, &planned_observations);
            }
            ctx.action
                .relationships
                .record_watchers(instance_id_str, &lifecycle_watchers);

            // Cancelled by the exit watcher once the node's process
            // exits on its own, which ends the probes of the health
            // monitor and of the topic monitor of that process.
            let instance_done = CancellationToken::new();
            let stack_log = StackLog::for_instance(
                &ctx.action.peppy_dirs,
                ctx.action.node_stack.log_exporter().clone(),
                &ctx.action.core_node_name,
                instance_id.as_str(),
                runtime_config.node_name.as_str(),
                &tag,
                launch_id.as_deref(),
            );
            // A restart's line comes before the exit watcher exists, so the
            // lines of an exit always follow it.
            if let Some(respawn) = &respawn {
                stack_log.record(&StackLogEvent::Restarted {
                    attempt: respawn.attempt.get(),
                });
            }

            // The topics the instance publishes and reads, with the rate
            // declared for each one: from the manifest, the documents the
            // code of the node was generated from, the arguments of the
            // instance and the rates its launcher states. Its monitor
            // starts before the exit watcher, so it follows the watch of
            // this process before an exit can start the next one.
            let topics = InstanceTopics::resolve(
                &node_config,
                &DocumentRates::read(entity_handle.read().documents()),
                &runtime_config.node_instance.arguments,
                &goal.instance_plan.topic_rates,
            );
            spawn_topic_monitor(TopicMonitorParams {
                node: MeasuredNode {
                    messenger: ctx.action.messenger.clone(),
                    core_node_name: ctx.action.core_node_name.clone(),
                    caller_instance_id: ctx.action.caller_instance_id.clone(),
                    node_name: runtime_config.node_name.as_str().to_owned(),
                    node_tag: tag.clone(),
                    instance_id: instance_id.clone(),
                },
                node_stack: Arc::clone(&ctx.action.node_stack),
                stack_log: stack_log.clone(),
                monitoring: ctx.action.topic_monitoring.clone(),
                watch: InstanceWatch::new(
                    config::runtime::ProducerRef::new(
                        runtime_config.bound_core_node.as_str(),
                        instance_id.as_str(),
                    ),
                    runtime_config.node_name.as_str(),
                    &tag,
                    topics,
                    clock_host,
                ),
                pairing_slots: node_config
                    .manifest
                    .depends_on
                    .as_ref()
                    .map_or_default(|depends_on| depends_on.pairings.clone()),
                contract_links: Arc::clone(ctx.action.relationships.contract_links()),
                shutdown_token: ctx.action.shutdown_token.clone(),
                instance_done: instance_done.clone(),
            });

            spawn_exit_watcher(ExitWatcherParams {
                child: committed_child,
                container_scratch,
                instance_done: instance_done.clone(),
                group,
                target: RestartTarget {
                    entity_handle: Arc::clone(&entity_handle),
                    instance_id: instance_id.clone(),
                    node_name: runtime_config.node_name.as_str().to_owned(),
                    node_tag: tag.clone(),
                    action: ctx.action.clone(),
                    stack_log: stack_log.clone(),
                },
            });

            spawn_health_monitor(HealthMonitorParams {
                messenger: ctx.action.messenger.clone(),
                core_node_name: ctx.action.core_node_name.clone(),
                caller_instance_id: ctx.action.caller_instance_id.clone(),
                to_node_name: runtime_config.node_name.as_str().to_owned(),
                target_core_node: runtime_config.bound_core_node.as_str().to_owned(),
                target_instance_id: instance_id.clone(),
                node_tag: tag.clone(),
                node_stack: Arc::clone(&ctx.action.node_stack),
                stack_log,
                policy: ctx.action.health_monitor,
                shutdown_token: ctx.action.shutdown_token.clone(),
                instance_done,
                restart_policy: restart.declaration.policy(),
            });

            // The instance is Running: notify the observation
            // coordinator. If this instance is a source, every slot
            // observing it is re-delivered whole at a freshly bumped
            // generation for that member; if it is itself an observer,
            // it receives every slot it declares, each member stamped
            // with its own liveness. Best-effort and independent of
            // pairing, so it always runs (a source need not be paired).
            ctx.action
                .relationships
                .observation()
                .on_instance_running(instance_id_str)
                .await;

            // The same event, for the daemons that cannot see it: an
            // observer on another machine has no local lifecycle
            // event, and this announcement is what activates its
            // subscription after a source restart.
            ctx.action
                .relationships
                .notifier()
                .announce_running(instance_id_str)
                .await;

            if let Some(respawn) = &respawn {
                request_held_pairs(&ctx, &respawn.held_pairs, group.pid, &cancel_token).await;
            }

            // The instance is Running: deliver every reserved pin
            // live over `peer_update` (boot config is always
            // all-Unpaired, so this is the only way slots get
            // paired). The watchers above are already running, so
            // the process is reaped even if the run fails here.
            if !planned_pairs.is_empty() {
                if let Err(reason) = ctx
                    .action
                    .relationships
                    .pairing()
                    .deliver_pairs_for_instance(instance_id_str, &planned_pairs)
                    .await
                {
                    ctx.action
                        .relationships
                        .pairing()
                        .dissolve_for_instance(instance_id_str)
                        .await;
                    let msg = format!(
                        "node instance '{instance_id_str}' started but pairing \
                         delivery failed: {reason}. The instance was left running \
                         with its pairing slots unpaired; stop it with {stop}",
                        stop = core_node_api::stop_command(
                            instance_id_str,
                            &ctx.action.core_node_name
                        )
                    );
                    ctx.announcer.log().error(&msg);
                    feedback.close(instance_id_str, false).await;
                    // The process runs, its pairs dissolved; the
                    // start failed after its commit.
                    return RunOutcome::StartFailed(msg);
                }
                for pair in &planned_pairs {
                    ctx.announcer.line(paired_line(pair));
                }
            }

            // Wait until the readers have drained the child's startup
            // output onto the feedback stream before closing it. Keyed
            // off a positive "reader caught up" signal, so heavy load
            // delays the close instead of dropping output. Containers
            // wait for their first stdout line; processes do not, so a
            // silent process is not penalized.
            feedback.close(instance_id_str, is_container).await;
            RunOutcome::Running {
                pid: group.pid,
                endpoints,
            }
        }
        Err(e) => {
            let msg = format!("Failed to register instance: {e}");
            abandon.end_relationships().await;
            ctx.announcer.log().error(&msg);
            feedback.close(instance_id_str, false).await;
            RunOutcome::StartFailed(msg)
        }
    }
}

/// Why the daemon gives up a start.
enum StartFailure<'a> {
    /// The reason the failure gives.
    Reason(String),
    /// A cancel of the start, which schedules nothing: `reason` names the step
    /// it cut short.
    Cancelled(String),
    /// The leader process exited while `probe` was pending. It is not reaped
    /// yet, so its pid still names its process group; its exit status is
    /// read once the group is killed.
    LeaderExited(StartupProbe<'a>),
}

/// What the links that were `refused` do to a start: they fail it when it
/// `needs_them`, and are warnings of its run log otherwise.
fn writer_links_outcome(
    ctx: &ProcessNodeRunContext,
    refused: Vec<String>,
    needs_them: bool,
) -> std::result::Result<(), StartFailure<'static>> {
    if refused.is_empty() {
        return Ok(());
    }
    if needs_them {
        return Err(StartFailure::Reason(refused.join("; ")));
    }
    for refusal in refused {
        ctx.announcer.log().warning(&refusal);
    }
    Ok(())
}

/// The run-log line for a pair the instance holds.
fn paired_line(pair: &PlannedPair) -> String {
    format!("paired: {pair}")
}

/// Requests every pair a respawned instance held for its process `pid`,
/// until `cancel` ends its start or the process exits, and writes each
/// outcome to the run log as it lands while the process runs. A pair the
/// stack refuses is forgotten; one its peer did not take stays held for the
/// next restart of either end.
async fn request_held_pairs(
    ctx: &ProcessNodeRunContext,
    held_pairs: &[PlannedPair],
    pid: u32,
    cancel: &CancellationToken,
) {
    ctx.action
        .relationships
        .pairing()
        .pair_again_best_effort(held_pairs, pid, cancel, |pair, outcome| match outcome {
            Ok(()) => ctx.announcer.line(paired_line(pair)),
            Err(PairFailure::Refused(reason)) => {
                ctx.announcer.log().warning(&format!(
                    "pair `{pair}` not made again: {reason}; the pair is forgotten, so {}",
                    forgotten_pair_remedy(pair)
                ));
            }
            Err(PairFailure::Undelivered(reason)) => {
                ctx.announcer.log().warning(&format!(
                    "pair `{pair}` not made again: {reason}; requested again when either end \
                     restarts"
                ));
            }
        })
        .await;
}

impl StartFailure<'_> {
    /// A cancel of the start, during `step`.
    fn cancelled(step: &str) -> Self {
        Self::Cancelled(format!("cancelled during {step}"))
    }
}

impl std::fmt::Display for StartFailure<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Reason(reason) | Self::Cancelled(reason) => f.write_str(reason),
            Self::LeaderExited(probe) => write!(
                f,
                "the node process exited while the daemon waited for `{}`",
                probe.service()
            ),
        }
    }
}

/// Expands `~` in the host-source segment of already-resolved mount specs
/// against this machine's home directory.
///
/// Applied only on the machine that runs the instance (never on the launch
/// coordinator's copies, which travel to peers): from here on, everything
/// downstream (the restart-refusal check, the bind-source auto-create, Lima
/// registration, and the apptainer `--bind`) sees the same absolute path,
/// instead of treating the literal `~/...` as a path relative to whatever
/// directory the daemon was started from.
fn expand_home_in_mount_specs(specs: Vec<String>) -> std::result::Result<Vec<String>, String> {
    specs
        .into_iter()
        .map(|spec| containers::expand_home_in_mount_spec(&spec))
        .collect()
}

/// `specs`, unless the source of one touches `data_root`: a container node
/// does not see the data root, which holds the keys of the clients of the
/// daemon.
pub(crate) fn refuse_data_root_mounts(
    specs: Vec<String>,
    data_root: &std::path::Path,
) -> std::result::Result<Vec<String>, String> {
    match specs.iter().find_map(|spec| {
        containers::data_root_mount_rejection(containers::mount_spec_source(spec), data_root)
    }) {
        Some(rejection) => Err(rejection),
        None => Ok(specs),
    }
}

/// Replaces `${parameters:...}` tokens in mount paths with actual argument values.
///
/// Each `${parameters:<dot.path>}` is resolved against the runtime `arguments`.
/// Only `AnyType::String` values are accepted; other types produce an error.
///
/// After resolution, the source (host) portion of each mount path is validated
/// against the blocked system directories list, and unsupported `~user` forms
/// are rejected. `~`/`~/...` sources are NOT expanded here: the launch
/// coordinator calls this for every machine in the plan and ships the results
/// to peers whose home is not the coordinator's, so the token must stay
/// machine-independent. Expansion happens machine-locally, via
/// [`expand_home_in_mount_specs`] at instance start and
/// [`crate::services::stack::prepare_container_mounts`] at launch preflight.
pub(crate) fn resolve_mount_path_parameters(
    mount_paths: &[String],
    arguments: &BTreeMap<String, AnyType>,
) -> std::result::Result<Vec<String>, String> {
    let mut resolved = Vec::with_capacity(mount_paths.len());
    for mount in mount_paths {
        let mut result = String::with_capacity(mount.len());
        let mut remaining: &str = mount;

        while let Some(start) = remaining.find("${parameters:") {
            result.push_str(&remaining[..start]);
            let after_prefix = &remaining[start + "${parameters:".len()..];
            let end = after_prefix
                .find('}')
                .ok_or_else(|| format!("Unclosed parameter reference in mount path: {mount}"))?;
            let dot_path = &after_prefix[..end];

            match resolve_argument_path(arguments, dot_path) {
                Some(AnyType::String(value)) => {
                    result.push_str(value);
                }
                Some(other) => {
                    return Err(format!(
                        "Parameter `{dot_path}` in mount path must be a string, got {}",
                        other.type_name()
                    ));
                }
                None => {
                    return Err(format!(
                        "Parameter `{dot_path}` referenced in mount path not found in arguments"
                    ));
                }
            }
            remaining = &after_prefix[end + 1..];
        }
        result.push_str(remaining);

        // Validate the resolved source path against blocked system directories.
        let src = result.split(':').next().unwrap_or(&result);
        if config::node::is_blocked_mount_source(src) {
            return Err(format!(
                "Resolved mount path `{result}` uses a blocked system directory `{src}` as source; use a subdirectory instead"
            ));
        }
        // A `~user` source can never be expanded (on any machine), so a launch
        // fails on it here, while a failure is still free, instead of on the
        // machine that would have had to bind it.
        if let Some(rejection) = containers::home_mount_source_rejection(src) {
            return Err(rejection);
        }

        resolved.push(result);
    }
    Ok(resolved)
}

struct NodeSignalTarget<'a> {
    messenger: &'a MessengerHandle,
    core_node_name: &'a str,
    caller_instance_id: &'a str,
    to_node_name: &'a str,
    to_node_tag: &'a str,
    target_core_node: &'a str,
    target_instance_id: &'a str,
}

/// The framework services the daemon polls on a starting node, in order:
/// the ready signal (the runtime is up and answers the shutdown request), the
/// health signal (setup returned, within the setup budget), and, for a node
/// whose manifest declares endpoints, the sockets it bound.
#[derive(Clone, Copy)]
enum StartupProbe<'a> {
    /// The ready signal of a first start, or of a restart's process, whose
    /// build already ran under this daemon.
    Ready {
        first_start: bool,
    },
    Health(&'a SetupBudget),
    Endpoints,
}

impl StartupProbe<'_> {
    fn service(self) -> &'static str {
        match self {
            StartupProbe::Ready { .. } => NODE_READY_SERVICE,
            StartupProbe::Health(_) => NODE_HEALTH_SERVICE,
            StartupProbe::Endpoints => NODE_ENDPOINTS_SERVICE,
        }
    }

    fn request(self) -> std::result::Result<Payload, String> {
        match self {
            StartupProbe::Ready { .. } => NodeReadyRequest::new()
                .encode()
                .map_err(|e| format!("failed to encode node ready request: {e}")),
            StartupProbe::Health(_) => NodeHealthRequest::new()
                .encode()
                .map_err(|e| format!("failed to encode node health request: {e}")),
            StartupProbe::Endpoints => NodeEndpointsRequest::new()
                .encode()
                .map_err(|e| format!("failed to encode node endpoints request: {e}")),
        }
    }

    /// The failure when the node process exits while this probe is pending,
    /// with its exit status.
    fn exited(self, status: &std::io::Result<std::process::ExitStatus>) -> String {
        let exit = ExitCause::of(status);
        match self {
            StartupProbe::Ready { first_start } => {
                let exited =
                    format!("node process exited during startup ({exit}); its run log says why");
                if first_start {
                    format!(
                        "{exited}. If the node was built before this daemon was upgraded, {} and \
                         launch again",
                        peppylib::runtime::REBUILD_REMEDY
                    )
                } else {
                    exited
                }
            }
            StartupProbe::Health(_) => {
                format!("node process exited before its setup ended ({exit})")
            }
            StartupProbe::Endpoints => {
                format!("node process exited before announcing its endpoints ({exit})")
            }
        }
    }

    /// The failure when the probe's budget runs out.
    fn timed_out(self, err: &PeppyError) -> String {
        match self {
            StartupProbe::Ready { first_start: true } => format!(
                "startup timed out waiting for node to be ready (node may still be compiling): {err}"
            ),
            StartupProbe::Ready { first_start: false } => {
                format!(
                    "startup timed out waiting for node to be ready: {err}; its run log says why"
                )
            }
            StartupProbe::Health(budget) => budget.timed_out(),
            StartupProbe::Endpoints => {
                format!("timed out waiting for the node to report its endpoints: {err}")
            }
        }
    }
}

/// Whether the leader process of a starting instance still runs. It reaps
/// nothing: a leader that exited stays a zombie until the give-up of the
/// start reaps it, once its process group is killed, so until then its pid
/// names that group and no other process.
fn leader_runs(child: &Child) -> bool {
    child.id().is_some_and(super::stop::process_runs)
}

/// Polls one framework service of a newly started node until it answers,
/// returning the reply payload, and fails when `timeout` runs out or the
/// leader process exits first. Polling in short intervals covers the startup
/// race where the node registers the service after a first request was
/// already published.
async fn poll_startup_service<'a>(
    target: &NodeSignalTarget<'_>,
    probe: StartupProbe<'a>,
    timeout: Duration,
    child: &Child,
) -> std::result::Result<Payload, StartFailure<'a>> {
    let request_payload = probe.request().map_err(StartFailure::Reason)?;
    let deadline = Instant::now() + timeout;
    let mut last_err: Option<PeppyError> = None;

    loop {
        if !leader_runs(child) {
            return Err(StartFailure::LeaderExited(probe));
        }

        let now = Instant::now();
        if now >= deadline {
            let err = last_err.unwrap_or_else(|| PeppyError::ServiceTimeout {
                instance_id: Some(target.target_instance_id.to_string()),
                service_name: probe.service().to_string(),
            });
            return Err(StartFailure::Reason(probe.timed_out(&err)));
        }

        let remaining = deadline - now;
        let attempt_timeout = remaining.min(Duration::from_millis(500));

        match ServiceMessenger::poll(
            target.messenger,
            target.core_node_name,
            target.caller_instance_id,
            SenderTarget::node_from_validated(target.to_node_name, target.to_node_tag),
            probe.service(),
            ServiceTarget::Producer(&peppylib::messaging::ProducerRef::new(
                target.target_core_node,
                target.target_instance_id,
            )),
            request_payload.clone(),
            attempt_timeout,
        )
        .await
        {
            Ok(reply) => return Ok(reply.payload()),
            Err(err) => {
                last_err = Some(err);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

struct ExitWatcherParams {
    /// The committed node process, owned by the watcher from here on. `wait()`
    /// observes its exit and reaps it.
    child: Child,
    /// The scratch directory of the apptainer command of a container, which
    /// the watcher removes once it has reaped `child`. `None` for a process
    /// that is not a container.
    container_scratch: Option<PathBuf>,
    /// Cancelled once the process exits, to stop this instance's health monitor.
    instance_done: CancellationToken,
    /// The process group to signal once the leader has exited, so a forked
    /// child does not outlive the node.
    group: ProcessGroup,
    /// The instance, and what its restart runs with. The transition itself
    /// is guarded inside `mark_instance_exited`, which under the entity write
    /// lock only acts on a slot that still runs this process with no stop
    /// path's claim on it, so a stop that raced the exit keeps the slot and a
    /// new instance under the id is left alone.
    target: RestartTarget,
}

/// Spawns a background task of the instance that owns a committed node's
/// [`Child`] and waits for its process to exit on its own. The task reaps
/// the process on each of its ends, also one that a stop path or the daemon
/// teardown caused, and then removes the scratch directory of the apptainer
/// command of a container. Closes the gap
/// where a node that finishes its work and shuts itself down (a one-shot
/// node), or that crashes, would otherwise stay `Running` forever, with only
/// the health monitor flipping it to a misleading `unhealthy`. On every exit it sees, the host process group is
/// killed by the leader's pid, and a container's in-VM group while the slot
/// still runs this process unclaimed; on a self-exit the exit is recorded on
/// the slot (see [`NodeEntity::mark_instance_exited`]), logged and announced,
/// and the restart a `restarting` slot waits for is scheduled.
///
/// The watcher records nothing when the exit was the daemon's doing: it bails
/// on `shutdown_token` (daemon teardown), and `mark_instance_exited` no-ops when
/// the instance was claimed by an explicit `node stop` / stack clear, so an
/// intentional force-kill is never relabeled as a crash. In those cases the stop
/// path owns removal. Either way it cancels `instance_done` so the health monitor
/// stops probing the now-dead process instead of logging a spurious "became
/// unhealthy" for a node that simply finished.
fn spawn_exit_watcher(p: ExitWatcherParams) {
    let ExitWatcherParams {
        mut child,
        container_scratch,
        instance_done,
        group,
        target,
    } = p;

    let tasks = target.action.node_stack.instance_tasks().clone();
    let instance_id = target.instance_id.clone();
    tasks.spawn(&instance_id, async move {
        let instance_id_str = target.instance_id.as_str().to_owned();
        let action = &target.action;

        // Wait for the process to exit, watching for daemon shutdown racing it.
        // On shutdown (`None`) the whole stack is being torn down on purpose, so
        // this node must not be recorded as crashed and the stop path owns
        // removal; on a self-exit (`Some`) it moves on below.
        let status = tokio::select! {
            biased;
            () = action.shutdown_token.cancelled() => None,
            status = child.wait() => Some(status),
        };

        // The process is, or imminently will be, gone. Stop the health monitor
        // first, before any lock work, so it cannot squeeze in one more probe
        // against the dead process and log a misleading "became unhealthy".
        instance_done.cancel();

        // On daemon shutdown still drain `child.wait()` to reap the process the
        // teardown is SIGKILLing: this task owns the only handle that can reap it
        // (no `kill_on_drop`), so returning now would orphan a zombie. The stop
        // path owns removal, so do not record a terminal state here.
        let Some(status) = status else {
            let _ = child.wait().await;
            remove_container_scratch(container_scratch).await;
            return;
        };

        // The leader is gone; what it forked goes with its host group, killed
        // by this process's pid, so no child outlives the node. A container's
        // group inside the macOS VM is keyed by the instance id, so it is
        // killed only while the slot still runs this process unclaimed: the
        // exit is recorded once that group is gone, and until then no new
        // instance can take the id. A stop path that claimed the slot owns
        // its in-VM group. An already-empty group is fine.
        node_stack::kill_process_group(group.pid);
        if group.is_container
            && target
                .entity_handle
                .read()
                .runs_unclaimed_process(&target.instance_id, group.pid)
        {
            node_stack::kill_guest_groups(vec![instance_id_str.clone()]).await;
        }

        // A `wait()` error (the OS refused to report the status, vanishingly
        // rare) is an unclean exit, the conservative reading. Nothing is
        // recorded on a slot a stop claimed meanwhile, or on a new instance's.
        let record = NodeEntity::mark_instance_exited(
            &target.entity_handle,
            &target.instance_id,
            group.pid,
            ExitCause::of(&status),
            &action.restart_backoff,
            action.node_stack.time().now(),
            || action.relationships.take_registrations(&instance_id_str),
        );

        // The process and its group are gone, by an exit of its own, by the
        // health monitor or by a stop path, so the scratch directory of its
        // apptainer command goes: apptainer leaves there the unpacked image
        // of a container that is killed. The slot has its state before the
        // removal, which can take seconds, and the next process of a restart
        // starts after it, so the disk holds one unpacked image of the
        // instance at a time.
        remove_container_scratch(container_scratch).await;

        let Some(record) = record else {
            return;
        };

        // The exit and the backoff's say are logged as the slot records them,
        // so the wait a `restarting` line names counts from that line.
        if record.exit.is_clean() {
            tracing::info!(
                "Exit watcher: instance '{}' of node '{}:{}' finished (exited cleanly)",
                instance_id_str,
                target.node_name,
                target.node_tag
            );
            target.stack_log.record(&StackLogEvent::Finished);
        } else {
            tracing::warn!(
                "Exit watcher: instance '{}' of node '{}:{}' failed: {}",
                instance_id_str,
                target.node_name,
                target.node_tag,
                record.exit
            );
            target.stack_log.record(&StackLogEvent::Failed {
                detail: record.exit.to_string(),
            });
        }
        if let Some(next) = &record.next {
            log_next_attempt(&target.stack_log, next);
        }

        // Death auto-clears pairs and observations: the pairs are dissolved
        // with each survivor told, and the observers of this source are told
        // it went down. The registry's lazy prune-on-read is the backstop for
        // paths that never reach here. The next process starts after this, so
        // its watchers hear the exit before its start.
        action
            .relationships
            .announce_down(
                &instance_id_str,
                InstanceEnd::Exited,
                record.registrations.watchers.iter().cloned(),
            )
            .await;

        if let Some(next) = record.next {
            spawn_next_attempt(target, next);
        }
    });
}

/// Removes the scratch directory of the apptainer command of a container
/// whose process the caller has reaped. Nothing to do for a process that is
/// not a container.
async fn remove_container_scratch(container_scratch: Option<PathBuf>) {
    if let Some(dir) = container_scratch {
        node_stack::container_scratch::remove_in_blocking_task(dir).await;
    }
}

/// Writes a refusal of the run to its run log and answers it with `kind`.
fn refuse(ctx: &ProcessNodeRunContext, kind: PeppyFailureKind, msg: String) -> RunOutcome {
    ctx.announcer.log().error(&msg);
    RunOutcome::Refused(Failure::new(kind, msg))
}

/// How far a start got before the daemon gave it up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartStage {
    /// The node has not answered ready, and does not listen for the shutdown
    /// request yet.
    BeforeReady,
    /// The node answered ready, and answers the shutdown request.
    AfterReady,
}

/// What [`process_node_run`] needs to give up the start of an instance it
/// spawned and has not committed to Running.
struct StartAbandon<'a> {
    ctx: &'a ProcessNodeRunContext,
    entity_handle: &'a EntityHandle,
    instance_id: &'a Name,
    feedback: &'a RunFeedback,
}

impl StartAbandon<'_> {
    /// Ends a failed or cancelled start once its process was spawned, and answers
    /// the run: a cancelled start is `Cancelled`, a failed one `StartFailed`. Before
    /// the ready signal, or once the leader exited, the process group is
    /// SIGKILLed at once, a container's in-VM group included, so nothing of the
    /// start runs while the pairs reserved for it are dissolved. After the ready
    /// signal the node answers the shutdown request, so an instance whose leader
    /// still runs is stopped as `peppy node stop` stops one (the request, the
    /// grace, then the group kill) and its shutdown hooks run, its pairs
    /// dissolved once it is gone. Either way the group is then killed again, the
    /// child reaped and the slot undone through [`NodeEntity::abort_started`],
    /// and the run's feedback closed. The run log is where an operator reads why
    /// an instance never started, so the failure is written there; it travels on
    /// the outcome too.
    async fn give_up(
        &self,
        mut child: Child,
        started_ctx: StartedInstanceCtx,
        stage: StartStage,
        failure: StartFailure<'_>,
    ) -> RunOutcome {
        let cancelled = matches!(failure, StartFailure::Cancelled(_));
        let reason = match failure {
            StartFailure::LeaderExited(probe) => {
                started_ctx
                    .group
                    .force_kill(self.instance_id.as_str())
                    .await;
                self.end_relationships().await;
                // Reaped only now that its group is killed.
                probe.exited(&child.wait().await)
            }
            StartFailure::Reason(reason) | StartFailure::Cancelled(reason) => {
                if stage == StartStage::AfterReady && leader_runs(&child) {
                    self.stop_cooperatively(&started_ctx, &reason).await;
                } else {
                    started_ctx
                        .group
                        .force_kill(self.instance_id.as_str())
                        .await;
                }
                self.end_relationships().await;
                reason
            }
        };
        let msg = NodeEntity::abort_started(
            self.entity_handle,
            child,
            started_ctx,
            reason,
            self.instance_id,
            self.ctx.action.node_stack.time(),
        )
        .await;
        self.ctx.announcer.log().error(&msg);
        self.feedback.close(self.instance_id.as_str(), false).await;
        if cancelled {
            RunOutcome::Cancelled(msg)
        } else {
            RunOutcome::StartFailed(msg)
        }
    }

    /// Dissolves the pairs reserved for the start, and removes the links that
    /// were made for it.
    async fn end_relationships(&self) {
        let relationships = &self.ctx.action.relationships;
        let instance_id = self.instance_id.as_str();
        relationships
            .pairing()
            .dissolve_for_instance(instance_id)
            .await;
        relationships
            .contract_links()
            .process_ended(instance_id)
            .await;
    }

    /// The cooperative stop of `peppy node stop`, for a starting instance that
    /// answered ready: the shutdown request, the grace, then a kill of its
    /// process group, whose outcome the run log tells.
    async fn stop_cooperatively(&self, started_ctx: &StartedInstanceCtx, reason: &str) {
        let instance_id = self.instance_id;
        let target = DoomedInstance::of(
            &self.entity_handle.read(),
            instance_id.clone(),
            Some(started_ctx.group.pid),
        );
        let grace = self.ctx.action.node_stack.shutdown_grace();
        self.ctx.announcer.line(format!(
            "stopping `{instance_id}` through its shutdown request: {reason}"
        ));
        let outcome = super::stop::force_stop_instance(
            &self.ctx.action.messenger,
            &self.ctx.action.core_node_name,
            &self.ctx.action.caller_instance_id,
            &target,
            &self.ctx.action.node_stack,
        )
        .await;
        if outcome == StopOutcome::ForceKilled {
            self.ctx.announcer.warning(format!(
                "`{instance_id}` did not exit within {} s of its shutdown request; its process \
                 group was killed",
                super::force_kill_deadline(grace).as_secs()
            ));
        }
    }
}

/// The feedback a run forwards from its process's output: the readers'
/// sync and the flag that publishes it.
struct RunFeedback {
    sync: FeedbackSync,
    publish_enabled: Arc<AtomicBool>,
    /// See [`drain_quiet_window`].
    quiet_window: Duration,
}

impl RunFeedback {
    /// Ends the run's feedback stream: waits until the readers have drained
    /// the child's output onto it, then stops them publishing; `require_stdout`
    /// waits for the first stdout line too. The readers outlive the run, and
    /// the lines they read after this go to the log only.
    async fn close(&self, instance_id: &str, require_stdout: bool) {
        self.sync
            .drain_or_warn(instance_id, self.quiet_window, require_stdout)
            .await;
        self.publish_enabled.store(false, Ordering::Release);
    }
}

/// What an operator watching the run sees for a slot the deployment left
/// empty on purpose: the slot, the reason it was given, and how a peer claims
/// it later. The reason travels on the goal precisely so this line can say it;
/// without it the operator would be told a slot is unpaired and left to guess
/// whether that was intended.
fn vacant_slot_feedback(instance_id: &str, link_id: &str, reason: &VacantReason) -> String {
    format!(
        "pairing slot `{link_id}` vacant ({reason}): instance starts unpaired; establish the \
         pair later by starting {}",
        peer_with_pair_target(instance_id, link_id)
    )
}

/// The peer that pairs the slot `link_id` of `instance_id`, as a remedy
/// names it.
fn peer_with_pair_target(instance_id: &str, link_id: &str) -> String {
    format!("a peer instance with `{instance_id}/{link_id}` as its pair target")
}

/// What makes `pair` again once a refusal forgot it: a cross-machine pair,
/// which only a launch or a join plans, by launching the stack again on its
/// coordinator, or, for a join's pair, by removing that copy and joining it
/// again there; a local one by a peer started with it as its pair target.
fn forgotten_pair_remedy(pair: &PlannedPair) -> String {
    match pair.peer_remote_meta {
        Some(_) => "launch the stack again on its coordinator with `peppy stack launch`, or, \
                    for a pair a copy's `peppy stack join` made, remove that copy with `peppy \
                    stack remove NAME` and join it again there"
            .to_owned(),
        None => format!(
            "pair it again by starting {}",
            peer_with_pair_target(&pair.own.instance_id, &pair.own.link_id)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A forgotten cross-machine pair names the commands that plan one; a
    /// forgotten local pair names the peer that pairs it by its link.
    #[test]
    fn a_forgotten_pair_names_what_makes_it_again() {
        let local = PlannedPair {
            own: node_stack::SlotAddr::new("cn-a", "hub_inst", "limbs"),
            peer: node_stack::SlotAddr::new("cn-a", "leader_inst", "hub"),
            peer_remote_meta: None,
        };
        assert_eq!(
            forgotten_pair_remedy(&local),
            "pair it again by starting a peer instance with `hub_inst/limbs` as its pair target"
        );
        let remote = PlannedPair {
            peer: node_stack::SlotAddr::new("cn-b", "leader_inst", "hub"),
            peer_remote_meta: Some(node_stack::RemoteSlotMeta {
                pairing_name: "joint_link".to_owned(),
                pairing_tag: "v1".to_owned(),
                role: "leader".to_owned(),
                cardinality: config::node::Cardinality::ZeroOrOne,
                copy: None,
            }),
            ..local
        };
        assert_eq!(
            forgotten_pair_remedy(&remote),
            "launch the stack again on its coordinator with `peppy stack launch`, or, for a pair \
             a copy's `peppy stack join` made, remove that copy with `peppy stack remove NAME` and \
             join it again there"
        );
    }

    /// A respawn whose clock domain is gone is refused naming the ended
    /// domain and what publishes its name now.
    #[test]
    fn a_gone_domain_refusal_names_what_publishes_it_now() {
        let domain = config::runtime::ClockDomainId::new(
            Name::new("sim").unwrap(),
            config::runtime::CoreNodeName::new("cn").unwrap(),
            config::runtime::ClockIncarnation::try_from(7).unwrap(),
        );
        let gone = format!("the clock domain it reads, `{domain}`, ended with its publisher");
        assert_eq!(
            gone_domain_refusal(&domain, None),
            format!("{gone}, and nothing publishes `sim` now")
        );
        assert_eq!(
            gone_domain_refusal(&domain, Some(Name::new("sim_inst").unwrap())),
            format!("{gone}, and `sim_inst` publishes `sim` again as a new domain")
        );
    }

    /// A reader starts on a domain its named publisher supplies and waits for
    /// one awaiting its restart; anything else has no supplier to wait for.
    #[test]
    fn a_readers_domain_gate_follows_its_publisher() {
        let name = |id: &str| Name::new(id).unwrap();
        let cases = [
            (Some(name("sim_inst")), None, DomainGate::Start),
            (
                Some(name("other_inst")),
                None,
                DomainGate::SuppliedBy(name("other_inst")),
            ),
            (None, Some(InstanceState::Running), DomainGate::Start),
            (None, Some(InstanceState::Starting), DomainGate::Start),
            (
                None,
                Some(InstanceState::Restarting),
                DomainGate::AwaitPublisher,
            ),
            (None, Some(InstanceState::Failed), DomainGate::Gone),
            (None, Some(InstanceState::Finished), DomainGate::Gone),
            (None, None, DomainGate::Gone),
        ];
        for (supplier, named_state, gate) in cases {
            assert_eq!(
                domain_gate(supplier.clone(), "sim_inst", named_state),
                gate,
                "{supplier:?} / {named_state:?}"
            );
        }
    }

    /// A node that dies before it is ready on its first start is where a
    /// node built before its daemon shows up, so that exit names the rebuild;
    /// a restart's process, whose build already ran under this daemon, and
    /// the later probes' exits say only what happened.
    #[cfg(unix)]
    #[test]
    fn an_exit_during_startup_names_the_rebuild() {
        use std::os::unix::process::ExitStatusExt;
        let status = std::process::ExitStatus::from_raw(1 << 8);
        let during_startup = StartupProbe::Ready { first_start: true }.exited(&Ok(status));
        assert!(
            during_startup.contains("exited during startup")
                && during_startup.contains(peppylib::runtime::REBUILD_REMEDY),
            "{during_startup}"
        );
        assert_eq!(
            StartupProbe::Ready { first_start: false }.exited(&Ok(status)),
            "node process exited during startup (exit code 1); its run log says why"
        );
        let budget = SetupBudget::resolve("camera", "v1", None, SetupTimeout::DEFAULT);
        for probe in [StartupProbe::Health(&budget), StartupProbe::Endpoints] {
            assert!(
                !probe
                    .exited(&Ok(status))
                    .contains(peppylib::runtime::REBUILD_REMEDY),
                "{}",
                probe.exited(&Ok(status))
            );
        }
    }

    #[test]
    fn a_declared_setup_budget_is_the_budget_of_the_start() {
        let declared = SetupTimeout::from_secs(180).expect("in range");
        let budget = SetupBudget::resolve(
            "robot_initializer",
            "v1",
            Some(declared),
            SetupTimeout::DEFAULT,
        );
        assert_eq!(budget.duration(), Duration::from_mins(3));
        assert_eq!(
            budget.source,
            SetupBudgetSource::Declared {
                node: "robot_initializer:v1".to_owned()
            }
        );
    }

    #[test]
    fn a_node_without_a_setup_budget_gets_the_default_setup_budget_of_the_daemon() {
        let daemon_default = SetupTimeout::from_secs(30).expect("in range");
        let budget = SetupBudget::resolve("camera", "v1", None, daemon_default);
        assert_eq!(budget.duration(), Duration::from_secs(30));
        assert_eq!(budget.source, SetupBudgetSource::Default);
    }

    #[test]
    fn the_setup_timeout_names_the_declared_budget() {
        let budget = SetupBudget::resolve(
            "robot_initializer",
            "v1",
            Some(SetupTimeout::from_secs(180).expect("in range")),
            SetupTimeout::DEFAULT,
        );
        assert_eq!(
            budget.timed_out(),
            "the setup did not end within 180 s, the setup budget `robot_initializer:v1` \
             declares in `execution.setup_timeout_secs`"
        );
        let err = PeppyError::ServiceTimeout {
            instance_id: Some("robot_initializer_inst".to_owned()),
            service_name: NODE_HEALTH_SERVICE.to_owned(),
        };
        assert_eq!(
            StartupProbe::Health(&budget).timed_out(&err),
            budget.timed_out()
        );
    }

    #[test]
    fn the_setup_timeout_of_the_default_budget_tells_how_to_declare_one() {
        let budget = SetupBudget::resolve("camera", "v1", None, SetupTimeout::DEFAULT);
        assert_eq!(
            budget.timed_out(),
            "the setup did not end within 15 s, the default setup budget; a node whose setup \
             takes longer declares its setup budget in `execution.setup_timeout_secs` of its \
             manifest, from 1 to 540 s"
        );
    }

    #[test]
    fn the_ready_line_names_the_budget_the_start_waits_for() {
        let declared = SetupBudget::resolve(
            "sim_isaac",
            "v1",
            Some(SetupTimeout::MAX),
            SetupTimeout::DEFAULT,
        );
        assert_eq!(
            declared.ready_line("isaac_inst"),
            "`isaac_inst` is ready; waiting for its setup up to 540 s, the setup budget \
             `sim_isaac:v1` declares in `execution.setup_timeout_secs`"
        );
        let default = SetupBudget::resolve("camera", "v1", None, SetupTimeout::DEFAULT);
        assert_eq!(
            default.ready_line("camera_inst"),
            "`camera_inst` is ready; waiting for its setup up to 15 s, the default setup budget"
        );
    }

    /// A start given up after the ready signal waits for a cooperative stop,
    /// and its budget holds the longest stop the grace allows.
    #[test]
    fn the_give_up_budget_of_a_start_holds_a_cooperative_stop() {
        for grace_secs in [1, 5, 60] {
            let grace = Duration::from_secs(grace_secs);
            assert!(start_give_up_budget(grace) > super::super::teardown_timeout(grace));
            assert!(start_give_up_budget(grace) > super::super::force_kill_deadline(grace));
        }
    }

    /// A first start that never signals ready may still be compiling; a
    /// restart's process, whose build already ran, is pointed at its run log.
    #[test]
    fn a_startup_timeout_names_compiling_on_a_first_start_only() {
        let timeout = || PeppyError::ServiceTimeout {
            instance_id: Some("arm_inst".to_owned()),
            service_name: NODE_READY_SERVICE.to_owned(),
        };
        assert!(
            StartupProbe::Ready { first_start: true }
                .timed_out(&timeout())
                .contains("(node may still be compiling)")
        );
        let restart = StartupProbe::Ready { first_start: false }.timed_out(&timeout());
        assert!(
            !restart.contains("compiling") && restart.ends_with("; its run log says why"),
            "{restart}"
        );
    }

    /// The reason the deployment wrote down reaches the operator verbatim,
    /// which is the whole reason it rides the goal rather than staying in the
    /// launch file.
    #[test]
    fn vacant_feedback_repeats_the_deployment_s_own_reason() {
        let reason = VacantReason::new("monitor rig: nothing commands this backbone")
            .expect("a reason that says something");
        let line = vacant_slot_feedback("backbone_monitor", "leader_left_arm", &reason);
        assert!(
            line.contains("`leader_left_arm` vacant (monitor rig: nothing commands this backbone)"),
            "the slot and its reason must both appear: {line}"
        );
        assert!(
            line.contains("`backbone_monitor/leader_left_arm`"),
            "the line must show how a peer claims the slot later: {line}"
        );
    }

    fn runtime_config_for_test() -> RuntimeConfig {
        let instance_id = Name::new("camera_front").unwrap();
        RuntimeConfig::new(
            "127.0.0.1",
            7448,
            config::runtime::NodeInstanceConfig::new(instance_id),
            "camera",
            "v1",
            "core_node",
            "core-node-boot",
        )
        .expect("valid test runtime config")
    }

    fn node_config_for_test() -> config::node::NodeConfig {
        json5::from_str(
            r#"{
                peppy_schema: "node/v1",
                manifest: { name: "camera", tag: "v1", description: ["A test node."] },
                execution: { language: "rust", run_cmd: ["camera"] }
            }"#,
        )
        .expect("valid test node config")
    }

    /// The daemon binds each daemon target of the node to itself, in place
    /// of whatever the plan names for it, and leaves every other slot as the
    /// plan binds it.
    #[test]
    fn each_daemon_target_is_bound_to_the_daemon_that_runs_the_instance() {
        let manifest: config::node::Manifest = json5::from_str(
            r#"{ name: "director", tag: "v1", description: ["A test node."], depends_on: {
                contracts: [{ name: "limb_motion", tag: "v1", link_id: "arm" }],
                daemon: [
                    { name: "robot_leases", tag: "v1", link_id: "fleet" },
                    { name: "robot_membership", tag: "v1", link_id: "copies" },
                ],
            } }"#,
        )
        .expect("valid manifest");
        let arm = config::runtime::BoundProducers::from(config::runtime::ProducerRef::new(
            "robot_pc", "arm_inst",
        ));
        let mut slot_bindings = config::runtime::SlotBindings::from([
            ("arm".to_owned(), arm.clone()),
            (
                "fleet".to_owned(),
                config::runtime::BoundProducers::from(config::runtime::ProducerRef::new(
                    "robot_pc", "arm_inst",
                )),
            ),
        ]);
        let daemon = config::runtime::ProducerRef::new("core_node", "core-node-boot");

        bind_daemon_targets(&mut slot_bindings, &manifest, &daemon);

        let bound_to_the_daemon = |interface: &str| {
            let endpoint = interface.parse().expect("an endpoint");
            config::runtime::BoundProducers::from(daemon.clone().at(endpoint))
        };
        assert_eq!(
            slot_bindings,
            config::runtime::SlotBindings::from([
                ("arm".to_owned(), arm),
                ("copies".to_owned(), bound_to_the_daemon("robot_membership")),
                ("fleet".to_owned(), bound_to_the_daemon("robot_leases")),
            ])
        );
    }

    /// The in-process launch path plans and spawns from the same entity, so
    /// there is no window to close and nothing to compare against.
    #[test]
    fn a_run_with_no_planned_fingerprint_is_never_refused() {
        refuse_stale_manifest("camera", "v1", None, &node_config_for_test()).unwrap();
    }

    #[test]
    fn a_run_whose_manifest_still_matches_the_plan_proceeds() {
        let config = node_config_for_test();
        let planned = super::super::manifest_fingerprint(&config).expect("fingerprintable");
        refuse_stale_manifest("camera", "v1", Some(&planned), &config).unwrap();
    }

    /// The whole point of the check: the add phase replaced the manifest the
    /// coordinator validated, so the plan was never checked against what is
    /// about to be spawned. Refusing is what stops the spawn.
    #[test]
    fn a_manifest_replaced_since_the_plan_refuses_the_run_and_names_both_fingerprints() {
        let config = node_config_for_test();
        let actual = super::super::manifest_fingerprint(&config).expect("fingerprintable");
        let planned = "0".repeat(64);

        let refusal = refuse_stale_manifest("camera", "v1", Some(&planned), &config)
            .expect_err("a stale plan must not reach a spawn");
        assert!(refusal.contains("camera:v1"), "got: {refusal}");
        assert!(
            refusal.contains(&planned) && refusal.contains(&actual),
            "the operator needs both fingerprints to see what moved; got: {refusal}"
        );
        assert!(refusal.contains("Re-run the launch"), "got: {refusal}");
    }

    /// A restart with nothing in the execution environment costs nothing, so
    /// the start goes ahead. This is the ordinary case: the first container of
    /// a stack, or any container on a machine whose slice was just cleared.
    #[test]
    fn a_restart_that_would_stop_nothing_is_not_refused() {
        assert!(restart_refusal("recon_inst", &[]).is_none());
    }

    /// The refusal has to name what would be lost and what to do instead:
    /// its whole job is to turn a silent kill of the running stack into a
    /// decision the operator gets to make.
    #[test]
    fn a_restart_that_would_stop_running_containers_is_refused_and_names_them() {
        let refusal = restart_refusal(
            "recon_inst",
            &["cam_inst".to_owned(), "arm_inst".to_owned()],
        )
        .expect("running containers must stop the start");
        assert!(refusal.contains("recon_inst"), "got: {refusal}");
        assert!(
            refusal.contains("cam_inst") && refusal.contains("arm_inst"),
            "every instance that would be stopped must be named; got: {refusal}"
        );
        assert!(refusal.contains("peppy stack launch"), "got: {refusal}");
    }

    #[test]
    fn host_local_router_detection_covers_loopback_and_wildcards() {
        for host in [
            "localhost",
            "LOCALHOST.",
            "127.0.0.1",
            "0.0.0.0",
            "::1",
            "[::1]",
            "::",
            "[::]",
            "::ffff:127.0.0.1",
            "::ffff:0.0.0.0",
        ] {
            assert!(is_host_local_router(host), "expected {host} to be local");
        }
    }

    #[test]
    fn host_local_router_detection_preserves_remote_endpoints() {
        for host in [
            "router.internal",
            "192.0.2.10",
            "2001:db8::10",
            "[2001:db8::10]",
        ] {
            assert!(
                !is_host_local_router(host),
                "expected {host} to remain a remote endpoint"
            );
        }
    }

    /// `DaemonDefaults` with the given gossip/subscriber buffers and arbitrary
    /// recognizable grace periods.
    fn daemon_defaults(gossip: bool, subscriber_buffers: SubscriberBufferConfig) -> DaemonDefaults {
        DaemonDefaults {
            gossip,
            subscriber_buffers,
            daemon_grace_secs: 123,
            shutdown_grace_secs: 17,
            namespace: config::namespace::Namespace::local(),
            host_addresses: Some(Vec::new()),
            keys: DaemonKeys::unwritten(),
            held_launch_values: Arc::default(),
        }
    }

    /// Configured gossip (with no container override) stays on and applies the
    /// configured subscriber buffer sizes.
    #[test]
    fn apply_daemon_defaults_enabled_gossip_stays_enabled() {
        let mut cfg = runtime_config_for_test();
        apply_daemon_defaults(
            &mut cfg,
            &daemon_defaults(true, SubscriberBufferConfig::default()),
            false,
        );
        assert!(cfg.discovery.gossip);
        assert_eq!(cfg.discovery.standard_buffer_size, 128);
        assert_eq!(cfg.discovery.high_throughput_buffer_size, 1024);
    }

    /// Disabled gossip keeps all traffic relaying through the router.
    #[test]
    fn apply_daemon_defaults_disabled_gossip_stays_disabled() {
        let mut cfg = runtime_config_for_test();
        apply_daemon_defaults(
            &mut cfg,
            &daemon_defaults(false, SubscriberBufferConfig::default()),
            false,
        );
        assert!(!cfg.discovery.gossip);
    }

    /// A separate-namespace container is forced onto the client path even when
    /// gossip is configured (the container override wins).
    #[test]
    fn apply_daemon_defaults_container_separate_ns_forces_client_even_in_peer_topology() {
        let mut cfg = runtime_config_for_test();
        apply_daemon_defaults(
            &mut cfg,
            &daemon_defaults(true, SubscriberBufferConfig::default()),
            true,
        );
        assert!(
            !cfg.discovery.gossip,
            "separate-namespace container must route through the router"
        );
    }

    /// Subscriber buffer sizes, both grace periods, and the workspace
    /// namespace are applied regardless of topology or container placement.
    #[test]
    fn apply_daemon_defaults_always_applies_subscriber_buffers_and_grace() {
        let subscriber_buffers = SubscriberBufferConfig {
            standard_buffer_size: 64,
            high_throughput_buffer_size: 4096,
        };
        for (gossip, container_separate_ns) in [(true, false), (false, false), (true, true)] {
            let mut cfg = runtime_config_for_test();
            apply_daemon_defaults(
                &mut cfg,
                &daemon_defaults(gossip, subscriber_buffers),
                container_separate_ns,
            );
            assert_eq!(cfg.discovery.standard_buffer_size, 64);
            assert_eq!(cfg.discovery.high_throughput_buffer_size, 4096);
            assert_eq!(cfg.lifecycle.daemon_grace_secs, 123);
            assert_eq!(cfg.lifecycle.shutdown_grace_secs, 17);
            // The node is stamped with the daemon's namespace, so it opens its
            // session under the same routing-isolation prefix as the daemon.
            assert_eq!(
                cfg.discovery.namespace.as_ref().map(pmi::Namespace::as_str),
                Some("local")
            );
        }
    }

    #[test]
    fn from_peppy_config_external_uses_router_path_and_builtin_subscriber_buffers() {
        let config = PeppyConfig {
            honez: daemon_config::peppy_config::HonezConfig::External(
                daemon_config::peppy_config::ExternalHonezConfig {
                    endpoint: "tcp/router.example:7447".to_string(),
                },
            ),
            ..PeppyConfig::default()
        };

        let defaults = DaemonDefaults::from_peppy_config(
            &config,
            config::namespace::Namespace::local(),
            Some(Vec::new()),
            DaemonKeys::unwritten(),
            Arc::default(),
        );

        assert!(!defaults.gossip);
        assert_eq!(
            defaults.subscriber_buffers,
            SubscriberBufferConfig::default()
        );
    }

    /// A logged-in daemon stamps the workspace namespace onto every node.
    #[test]
    fn apply_daemon_defaults_stamps_the_workspace_namespace() {
        let mut defaults = daemon_defaults(true, SubscriberBufferConfig::default());
        defaults.namespace =
            config::namespace::Namespace::parse("550e8400-e29b-41d4-a716-446655440000").unwrap();
        let mut cfg = runtime_config_for_test();
        apply_daemon_defaults(&mut cfg, &defaults, false);
        assert_eq!(
            cfg.discovery.namespace.as_ref().map(pmi::Namespace::as_str),
            Some("550e8400-e29b-41d4-a716-446655440000")
        );
    }

    #[test]
    fn test_resolve_mount_path_parameters_simple() {
        let mount_paths = vec!["${parameters:device_path}:/dev/video0:rw".to_string()];
        let mut arguments = BTreeMap::new();
        arguments.insert(
            "device_path".to_string(),
            AnyType::String("/dev/video0".to_string()),
        );

        let resolved = resolve_mount_path_parameters(&mount_paths, &arguments).unwrap();
        assert_eq!(resolved, vec!["/dev/video0:/dev/video0:rw"]);
    }

    #[test]
    fn test_resolve_mount_path_parameters_nested() {
        let mount_paths = vec!["${parameters:video.device_path}:/dev/video0:rw".to_string()];
        let mut video = BTreeMap::new();
        video.insert(
            "device_path".to_string(),
            AnyType::String("/dev/video1".to_string()),
        );
        let mut arguments = BTreeMap::new();
        arguments.insert("video".to_string(), AnyType::Object(video));

        let resolved = resolve_mount_path_parameters(&mount_paths, &arguments).unwrap();
        assert_eq!(resolved, vec!["/dev/video1:/dev/video0:rw"]);
    }

    #[test]
    fn test_resolve_mount_path_parameters_passthrough() {
        let mount_paths = vec!["/data/models:/opt/models:ro".to_string()];
        let arguments = BTreeMap::new();

        let resolved = resolve_mount_path_parameters(&mount_paths, &arguments).unwrap();
        assert_eq!(resolved, vec!["/data/models:/opt/models:ro"]);
    }

    #[test]
    fn test_resolve_mount_path_parameters_rejects_blocked_path() {
        let mount_paths = vec!["${parameters:path}:/container:rw".to_string()];
        let mut arguments = BTreeMap::new();
        arguments.insert("path".to_string(), AnyType::String("/tmp".to_string()));

        let result = resolve_mount_path_parameters(&mount_paths, &arguments);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("blocked system directory"));
    }

    /// The `~user` form is rejected during plan resolution (the launch
    /// coordinator runs this, so a launcher naming an unexpandable source
    /// fails before any stack is replaced), and the rejection sees the
    /// post-substitution source, so a parameter cannot smuggle one in.
    #[test]
    fn test_resolve_mount_path_parameters_rejects_tilde_user() {
        let literal = vec!["~bob/data:/data:rw".to_string()];
        let error = resolve_mount_path_parameters(&literal, &BTreeMap::new()).unwrap_err();
        assert!(error.contains("~user paths are not supported"), "{error}");

        let via_parameter = vec!["${parameters:path}:/data:rw".to_string()];
        let mut arguments = BTreeMap::new();
        arguments.insert("path".to_string(), AnyType::String("~bob/data".to_string()));
        let error = resolve_mount_path_parameters(&via_parameter, &arguments).unwrap_err();
        assert!(error.contains("~user paths are not supported"), "{error}");
    }

    /// A `~/...` source must come back UNEXPANDED: the coordinator resolves
    /// mount paths for every machine in the plan and ships them to peers whose
    /// home is not the coordinator's. Expansion is machine-local
    /// ([`expand_home_in_mount_specs`] at instance start,
    /// `prepare_container_mounts` at launch preflight); expanding here would
    /// bake the coordinator's home into another machine's bind.
    #[test]
    fn test_resolve_mount_path_parameters_passes_home_relative_source_through() {
        let mount_paths = vec!["~/.cache/kit:/kit:rw".to_string()];
        let resolved = resolve_mount_path_parameters(&mount_paths, &BTreeMap::new()).unwrap();
        assert_eq!(resolved, vec!["~/.cache/kit:/kit:rw"]);
    }

    /// The machine-local half: at instance start the resolved specs go through
    /// home expansion, so everything downstream (auto-create, Lima
    /// registration, `--bind`) sees an absolute path instead of a literal
    /// `~/...` treated as relative to the daemon's working directory.
    #[test]
    fn test_expand_home_in_mount_specs_expands_tilde_sources() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let specs = vec![
            "~/.cache/kit:/kit:rw".to_string(),
            "/data/models:/opt/models:ro".to_string(),
        ];
        let expanded = expand_home_in_mount_specs(specs).unwrap();
        assert_eq!(
            expanded,
            vec![
                format!("{}/.cache/kit:/kit:rw", home.to_str().unwrap()),
                "/data/models:/opt/models:ro".to_string(),
            ]
        );
    }

    // ---- FeedbackSync::wait_for_drain ----
    //
    // These run on a paused clock so the quiet-window settle and the backstop
    // resolve instantly and deterministically instead of sleeping.

    /// Drives the hook sequence a real output reader produces when it reads `n`
    /// lines, has them all published, and then catches up (goes idle).
    fn register_read_publish_idle(sync: &FeedbackSync, n: usize) {
        sync.register_reader();
        for _ in 0..n {
            sync.increment_read();
            sync.increment_published();
        }
        sync.reader_idle();
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_drain_returns_once_readers_idle_and_published() {
        let sync = FeedbackSync::new();
        register_read_publish_idle(&sync, 1); // stdout reader
        register_read_publish_idle(&sync, 1); // stderr reader

        let drained = sync
            .wait_for_drain(Duration::from_millis(10), false, Duration::from_secs(2))
            .await;
        assert!(
            drained,
            "should drain once every reader is idle and every line is published"
        );
    }

    /// Closing a run's feedback forwards what its readers still hold before
    /// it stops publishing: publishing stays on until the line read is
    /// published.
    #[tokio::test(start_paused = true)]
    async fn closing_the_feedback_publishes_what_was_read_first() {
        let feedback = RunFeedback {
            sync: FeedbackSync::new(),
            publish_enabled: Arc::new(AtomicBool::new(true)),
            quiet_window: drain_quiet_window(false),
        };
        feedback.sync.register_reader();
        feedback.sync.increment_read();
        feedback.sync.reader_idle();
        let closing = feedback.close("arm_inst", false);
        let mut closing = std::pin::pin!(closing);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut closing)
                .await
                .is_err(),
            "the close waits for the line read"
        );
        assert!(
            feedback.publish_enabled.load(Ordering::Acquire),
            "publishing stays on while a line read is unpublished"
        );
        feedback.sync.increment_published();
        closing.await;
        assert!(!feedback.publish_enabled.load(Ordering::Acquire));
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_drain_blocks_until_publish_catches_up() {
        let sync = FeedbackSync::new();
        sync.register_reader();
        sync.increment_read(); // a line was read and the reader is caught up...
        sync.reader_idle();
        // ...but the forwarder has not copied it onto the external topic yet.

        let still_waiting = tokio::time::timeout(
            Duration::from_millis(50),
            sync.wait_for_drain(Duration::from_millis(10), false, Duration::from_secs(10)),
        )
        .await;
        assert!(
            still_waiting.is_err(),
            "drain must not return while a read line is still unpublished"
        );

        sync.increment_published();
        let drained = sync
            .wait_for_drain(Duration::from_millis(10), false, Duration::from_secs(2))
            .await;
        assert!(drained, "drain should complete once the line is published");
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_drain_blocks_while_a_reader_is_active() {
        let sync = FeedbackSync::new();
        sync.register_reader();
        sync.register_reader();
        sync.reader_idle(); // only one of the two readers is caught up

        let still_waiting = tokio::time::timeout(
            Duration::from_millis(50),
            sync.wait_for_drain(Duration::from_millis(10), false, Duration::from_secs(10)),
        )
        .await;
        assert!(
            still_waiting.is_err(),
            "drain must wait until every live reader is idle"
        );

        sync.reader_idle(); // second reader is now caught up
        let drained = sync
            .wait_for_drain(Duration::from_millis(10), false, Duration::from_secs(2))
            .await;
        assert!(drained, "drain completes once all readers are idle");
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_drain_requires_stdout_when_asked() {
        let sync = FeedbackSync::new();
        sync.register_reader();
        sync.reader_idle(); // caught up, but no stdout line has been seen

        // With require_stdout, an idle reader that never produced stdout must
        // hit the backstop instead of draining early.
        let drained = sync
            .wait_for_drain(Duration::from_millis(10), true, Duration::from_millis(50))
            .await;
        assert!(!drained, "require_stdout must block until stdout is seen");

        sync.signal_stdout();
        let drained = sync
            .wait_for_drain(Duration::from_millis(10), true, Duration::from_secs(2))
            .await;
        assert!(drained, "drain completes once stdout has been seen");
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_drain_with_no_live_readers_returns_immediately() {
        let sync = FeedbackSync::new();
        // No readers registered, e.g. a failure before the child was spawned.
        // The long windows would block forever if the fast path were missing.
        let drained = sync
            .wait_for_drain(Duration::from_mins(1), false, Duration::from_mins(1))
            .await;
        assert!(drained, "with no live readers there is nothing to drain");
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_drain_backstop_fires_when_a_reader_never_idles() {
        let sync = FeedbackSync::new();
        sync.register_reader(); // a reader that never reports idle (e.g. wedged)

        let drained = sync
            .wait_for_drain(Duration::from_millis(10), false, Duration::from_millis(50))
            .await;
        assert!(
            !drained,
            "the backstop must fire when a reader never drains"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_drain_stops_counting_an_exited_reader() {
        let sync = FeedbackSync::new();
        sync.register_reader();
        sync.register_reader();
        sync.reader_idle(); // one reader is idle
        sync.reader_exit(false); // the other hits EOF while active and exits

        let drained = sync
            .wait_for_drain(Duration::from_millis(10), false, Duration::from_secs(2))
            .await;
        assert!(
            drained,
            "an exited reader must no longer be counted as live"
        );
    }
}
