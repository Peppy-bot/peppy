//! `stack_benchmark` action: measures the per-interface messaging latency that
//! wires each node to its direct dependencies, against the already-running
//! stack. Runs inside the core daemon (which owns the node graph in-process) and
//! acts as a messaging *client* to probe producers.
//!
//! ## No-trigger guarantee (by construction)
//! - Services / actions are measured with `Probe`-kind queries
//!   ([`ServiceMessenger::probe_latency`] / [`ActionMessenger::probe_latency`])
//!   that carry a real-payload-sized body and ask the producer to reply with a
//!   real-sized response (sizes estimated from the message schema), so the
//!   round-trip reflects real serialization + transport. The framework still
//!   auto-answers them: no user handler runs and no goal is created.
//! - Topic edges get a synthetic *node-probe* row: a `Probe`-kind query to the
//!   producer node's always-on `node_health` framework service, with the reply
//!   sized from the topic's message schema. It rides the same probe auto-answer
//!   path, so no handler runs and the real topic key is never published.
//!
//! The rate, the losses and the delivery latency of the live messages of each
//! topic are not measured here: every node measures them at all times, and
//! `peppy stack topics` reports them (see `services::stack::topics`).

use crate::Result;
use crate::services::action_loop::{
    GoalEnding, GoalHandler, accept_goal, expose_daemon_action, invalid_payload, own_cancel_reason,
    refuse_goal, run_action_loop, under_goal_cancel,
};
use crate::services::node::common::encode_response_or_err;
use crate::services::node::gate::{Admission, ConcurrencyGate};
use crate::services::node::resolve_contract_doc;
use crate::services::raw_calls::RawCallGate;
use config::duration::saturating_nanos;
use config::node::{
    DependsOn, MessageSizeEstimate, NodeConfig, estimate_serialized_size, node_implements,
};
use core_node_api::ActionId;
use core_node_api::DaemonFailureKind;
use core_node_api::encoding::{
    BenchmarkFeedbackStep, InterfaceKind, InterfaceLatency, MeasurementKind,
    StackBenchmarkFeedback, StackBenchmarkGoal, StackBenchmarkGoalResponse, StackBenchmarkResult,
};
use daemon_config::consts::PeppyDirs;
use latency_report::stats::summarize;
use node_stack::NodeStack;
use peppylib::messaging::{Failure, NODE_HEALTH_SERVICE, PendingGoal, SenderTarget, ServiceTarget};
use peppylib::types::Payload;
use peppylib::{ActionMessenger, MessengerHandle, PeppyResult, ServiceMessenger};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// Gate budget of one benchmark goal. A concurrent goal is refused with the
/// kind `busy` and "a stack benchmark is already in progress", without the
/// remaining time.
const BENCHMARK_GATE_TIMEOUT_SECS: u64 = 1800;
pub(crate) async fn listen_for_stack_benchmark(
    messenger: &MessengerHandle,
    core_node_name: &str,
    instance_id: &str,
    node_name: &str,
    node_stack: Arc<NodeStack>,
    peppy_dirs: PeppyDirs,
    raw_calls: RawCallGate,
) -> Result<JoinHandle<Result<()>>> {
    let action = expose_daemon_action(
        messenger,
        core_node_name,
        instance_id,
        node_name,
        ActionId::StackBenchmark,
    )
    .await?;

    let handler = StackBenchmarkGoalHandler {
        context: BenchmarkActionContext {
            node_stack,
            messenger: messenger.clone(),
            bound_core_node: core_node_name.to_string(),
            core_instance_id: instance_id.to_string(),
            peppy_dirs,
        },
        gate: ConcurrencyGate::new(),
    };

    let handle = tokio::spawn(async move {
        run_action_loop(action, ActionId::StackBenchmark, raw_calls, handler).await
    });
    Ok(handle)
}

#[derive(Clone)]
struct StackBenchmarkGoalHandler {
    context: BenchmarkActionContext,
    gate: ConcurrencyGate,
}

#[derive(Clone)]
struct BenchmarkActionContext {
    node_stack: Arc<NodeStack>,
    messenger: MessengerHandle,
    bound_core_node: String,
    core_instance_id: String,
    /// Contract cache root, used to resolve the contract document that gives
    /// the message formats of a contract-backed entry, which size its probe.
    peppy_dirs: PeppyDirs,
}

fn encode_accepted() -> PeppyResult<Payload> {
    encode_response_or_err(
        ActionId::StackBenchmark.name(),
        StackBenchmarkGoalResponse::new().encode(),
    )
}

impl GoalHandler for StackBenchmarkGoalHandler {
    async fn handle_goal(&self, pending: PendingGoal) {
        let goal = match StackBenchmarkGoal::decode(pending.request_bytes()) {
            Ok(goal) => goal,
            Err(e) => {
                refuse_goal(pending, invalid_payload(e)).await;
                return;
            }
        };

        let generation = match self.gate.try_admit(BENCHMARK_GATE_TIMEOUT_SECS, false) {
            // `stack_benchmark` never forces, so nothing is ever superseded.
            Admission::Admitted { generation, .. } => generation,
            Admission::AlreadyRunning { .. } => {
                refuse_goal(
                    pending,
                    Failure::new(
                        DaemonFailureKind::Busy,
                        "a stack benchmark is already in progress",
                    ),
                )
                .await;
                return;
            }
        };

        let Some(goal_ctx) = accept_goal(pending, encode_accepted()).await else {
            self.gate.clear_running();
            return;
        };

        debug!("Received `stack_benchmark` goal");

        let feedback_publisher = goal_ctx
            .feedback_publisher()
            .expect("stack_benchmark declares a feedback topic");
        let gate_for_task = self.gate.clone();
        let context = self.context.clone();

        tokio::spawn(async move {
            let slot = gate_for_task.into_slot_guard(generation);

            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StackBenchmarkFeedback>();
            let drain = tokio::spawn(async move {
                while let Some(feedback) = rx.recv().await {
                    if let Ok(payload) = feedback.encode() {
                        let _ = feedback_publisher.publish(payload).await;
                    }
                }
            });

            // A cancel of the goal's caller, or of its gone sender, stops the
            // measurement in progress and ends the goal cancelled, with the
            // reason of the cancel.
            let cancel = CancellationToken::new();
            let measured = under_goal_cancel(
                &goal_ctx,
                &cancel,
                run_benchmark(&context, goal, &tx, &cancel),
            )
            .await;

            // Close the feedback channel and flush before ending so the
            // end-of-stream sentinel doesn't race ahead of the final lines.
            drop(tx);
            let _ = drain.await;

            let ending = match measured {
                Some(result) => GoalEnding::of(Ok(result.encode()), None),
                None => GoalEnding::Cancelled(own_cancel_reason(&goal_ctx)),
            };
            slot.release_then_end(&goal_ctx, ending).await;
        });
    }
}

/// A dependency edge to measure: a consumer's wired interface to a specific
/// producer.
struct Edge {
    from_node: String,
    from_tag: String,
    to_node: String,
    to_tag: String,
    interface: String,
    /// The consumer's `depends_on` link this interface was wired through. Two
    /// edges can share producer + interface but differ only by this link.
    link_id: String,
    /// `Some((contract_name, contract_tag))` when this edge is resolved
    /// through contract implementation: the producer emits/serves the artifact under the
    /// interface-keyed wire path, so measurement must target the interface, not
    /// the node. `None` for a direct `depends_on.nodes` edge.
    origin: Option<(String, String)>,
    kind: InterfaceKind,
    /// Estimated serialized size (bytes) of the real messages, so probes carry
    /// real-sized payloads instead of an empty sentinel. For service/action
    /// edges: the request and response message sizes. For topic edges: the
    /// request side stays `0` (a topic has no request leg; the node-probe sends
    /// a bare probe) and the response side is the topic message size, so the
    /// producer's framework replies with a topic-sized body. `0` when the
    /// message schema is unavailable (falls back to an empty probe). The
    /// `*_variable` flags mark a schema with variable-length fields
    /// (string/bytes/unbounded array), so the size is a lower bound.
    probe_request_size: usize,
    probe_response_size: usize,
    request_variable: bool,
    response_variable: bool,
}

impl Edge {
    /// The wire target to probe this edge through. Contract-backed
    /// artifacts ride the contract-keyed path (`SenderTarget::contract`);
    /// native ones the node-keyed path (`SenderTarget::node`). Using the
    /// wrong one silently never matches on the wire.
    fn target(&self) -> std::result::Result<SenderTarget, peppylib::messaging::SenderTargetError> {
        match &self.origin {
            Some((name, tag)) => SenderTarget::contract(name, tag),
            None => SenderTarget::node(&self.to_node, &self.to_tag),
        }
    }

    /// `Some("name:tag")` of the contract this edge routes through, for the row.
    fn via_contract(&self) -> Option<String> {
        self.origin
            .as_ref()
            .map(|(name, tag)| format!("{name}:{tag}"))
    }
}

fn emit_feedback(
    tx: &UnboundedSender<StackBenchmarkFeedback>,
    step: BenchmarkFeedbackStep,
    line: impl Into<String>,
) {
    let _ = tx.send(StackBenchmarkFeedback::stdout(line, step));
}

/// A producer a consumed `link_id` resolves to, with the wire origin.
struct ResolvedProducer {
    name: String,
    tag: String,
    /// `Some((contract_name, contract_tag))` for a contract-implementation
    /// edge; `None` for a direct node dependency.
    origin: Option<(String, String)>,
}

/// Resolve a consumed interface's `link_id` to its producer(s):
/// - a `depends_on.nodes` entry resolves to exactly that node (`origin = None`);
/// - a `depends_on.contracts` entry resolves to **every** config in `configs`
///   whose `manifest.implements` names the contract (`origin = Some`), since
///   any of them can satisfy the dependency.
fn resolve_link(
    depends_on: Option<&DependsOn>,
    link_id: &str,
    configs: &[NodeConfig],
) -> Vec<ResolvedProducer> {
    let Some(depends_on) = depends_on else {
        return Vec::new();
    };

    if let Some(d) = depends_on.nodes.iter().find(|d| d.link_id == link_id) {
        return vec![ResolvedProducer {
            name: d.name.as_str().to_string(),
            tag: d.tag.clone(),
            origin: None,
        }];
    }

    if let Some(dep) = depends_on.contracts.iter().find(|d| d.link_id == link_id) {
        let contract_name = dep.name.as_str();
        let contract_tag = dep.tag.as_str();
        return configs
            .iter()
            .filter(|c| node_implements(c, contract_name, contract_tag))
            .map(|c| ResolvedProducer {
                name: c.manifest.name.as_str().to_string(),
                tag: c.manifest.tag.clone(),
                origin: Some((contract_name.to_string(), contract_tag.to_string())),
            })
            .collect();
    }

    Vec::new()
}

/// Each config keyed by its `(name, tag)`, the way the probe-size pass looks
/// a producer up.
fn configs_by_identity(configs: &[NodeConfig]) -> HashMap<(&str, &str), &NodeConfig> {
    configs
        .iter()
        .map(|c| ((c.manifest.name.as_str(), c.manifest.tag.as_str()), c))
        .collect()
}

/// Walk every node's consumed interfaces and resolve each to one edge per
/// producer. A direct node dep yields one edge; a contract dep yields one per
/// implementing producer.
fn enumerate_edges(configs: &[NodeConfig]) -> Vec<Edge> {
    let mut edges = Vec::new();
    for config in configs {
        let from_node = config.manifest.name.as_str().to_string();
        let from_tag = config.manifest.tag.clone();
        let depends_on = config.manifest.depends_on.as_ref();

        let push_edges = |name: &str, link_id: &str, kind: InterfaceKind, edges: &mut Vec<Edge>| {
            for producer in resolve_link(depends_on, link_id, configs) {
                edges.push(Edge {
                    from_node: from_node.clone(),
                    from_tag: from_tag.clone(),
                    to_node: producer.name,
                    to_tag: producer.tag,
                    interface: name.to_string(),
                    link_id: link_id.to_string(),
                    origin: producer.origin,
                    kind,
                    // Filled in by resolve_probe_sizes.
                    probe_request_size: 0,
                    probe_response_size: 0,
                    request_variable: false,
                    response_variable: false,
                });
            }
        };

        if let Some(topics) = config.interfaces.topics.as_ref() {
            for c in topics.consumes.iter().flatten() {
                push_edges(&c.name, &c.link_id, InterfaceKind::Topic, &mut edges);
            }
        }
        if let Some(services) = config.interfaces.services.as_ref() {
            for c in services.consumes.iter().flatten() {
                push_edges(&c.name, &c.link_id, InterfaceKind::Service, &mut edges);
            }
        }
        if let Some(actions) = config.interfaces.actions.as_ref() {
            for c in actions.consumes.iter().flatten() {
                push_edges(&c.name, &c.link_id, InterfaceKind::Action, &mut edges);
            }
        }
    }
    edges
}

/// Contract documents resolved once per `(contract_name, contract_tag)` for
/// one benchmark run. A `None` entry records a resolution failure so it is not
/// retried.
type ContractDocCache = HashMap<(String, String), Option<peppy_codec::contract::PeppyContract>>;

/// Estimate the real payload sizes for each edge from the producer's message
/// schema, so probes can carry real-sized payloads. Service/action edges
/// resolve their request/response `MessageFormat`s; topic edges resolve the
/// topic's `MessageFormat` as the response side (the node-probe asks the
/// producer to reply with a topic-sized body). Formats come from the producer's
/// node config (direct deps) or contract document (contract deps), then a
/// lower-bound serialized size is estimated. Leaves an edge at `0` (empty
/// probe) when the schema can't be resolved, and never aborts.
fn resolve_probe_sizes(
    edges: &mut [Edge],
    configs: &[NodeConfig],
    contract_cache: &mut ContractDocCache,
    peppy_dirs: &PeppyDirs,
) {
    let by_key = configs_by_identity(configs);

    for edge in edges.iter_mut() {
        let (req, resp) = match &edge.origin {
            None => {
                let producer = by_key
                    .get(&(edge.to_node.as_str(), edge.to_tag.as_str()))
                    .copied();
                formats_from_node(producer, edge.kind, &edge.interface)
            }
            Some((name, tag)) => {
                let doc = contract_cache
                    .entry((name.clone(), tag.clone()))
                    .or_insert_with(|| {
                        resolve_contract_doc(peppy_dirs, name, tag, None, None, &|_| {}).ok()
                    });
                formats_from_contract(doc.as_ref(), edge.kind, &edge.interface)
            }
        };
        if let Some(r) = req {
            edge.probe_request_size = r.bytes;
            edge.request_variable = r.has_variable;
        }
        if let Some(r) = resp {
            edge.probe_response_size = r.bytes;
            edge.response_variable = r.has_variable;
        }
    }
}

/// Request/response size estimates for an interface exposed by a node config.
/// Topic edges have no request leg, so the topic message size lands on the
/// response side (the node-probe asks for a topic-sized reply).
fn formats_from_node(
    node: Option<&NodeConfig>,
    kind: InterfaceKind,
    name: &str,
) -> (Option<MessageSizeEstimate>, Option<MessageSizeEstimate>) {
    let Some(node) = node else {
        return (None, None);
    };
    match kind {
        InterfaceKind::Service => {
            let svc = node
                .interfaces
                .native_service_exposes()
                .find(|e| e.name == name);
            (
                svc.and_then(|s| s.request_message_format.as_ref())
                    .map(estimate_serialized_size),
                svc.and_then(|s| s.response_message_format.as_ref())
                    .map(estimate_serialized_size),
            )
        }
        InterfaceKind::Action => {
            let goal = node
                .interfaces
                .native_action_exposes()
                .find(|e| e.name == name)
                .and_then(|a| a.goal_service.as_ref());
            (
                goal.and_then(|g| g.request_message_format.as_ref())
                    .map(estimate_serialized_size),
                goal.and_then(|g| g.response_message_format.as_ref())
                    .map(estimate_serialized_size),
            )
        }
        InterfaceKind::Topic => {
            let topic = node.interfaces.native_emits().find(|e| e.name == name);
            (
                None,
                topic
                    .and_then(|t| t.message_format.as_ref())
                    .map(estimate_serialized_size),
            )
        }
    }
}

/// Request/response size estimates for an interface declared in a contract.
/// Same response-side convention for topics as [`formats_from_node`].
fn formats_from_contract(
    doc: Option<&peppy_codec::contract::PeppyContract>,
    kind: InterfaceKind,
    name: &str,
) -> (Option<MessageSizeEstimate>, Option<MessageSizeEstimate>) {
    let Some(doc) = doc else {
        return (None, None);
    };
    match kind {
        InterfaceKind::Service => {
            let svc = doc.interfaces.services.iter().find(|e| e.name == name);
            (
                svc.and_then(|s| s.request_message_format.as_ref())
                    .map(estimate_serialized_size),
                svc.and_then(|s| s.response_message_format.as_ref())
                    .map(estimate_serialized_size),
            )
        }
        InterfaceKind::Action => {
            let goal = doc
                .interfaces
                .actions
                .iter()
                .find(|e| e.name == name)
                .and_then(|a| a.goal_service.as_ref());
            (
                goal.and_then(|g| g.request_message_format.as_ref())
                    .map(estimate_serialized_size),
                goal.and_then(|g| g.response_message_format.as_ref())
                    .map(estimate_serialized_size),
            )
        }
        InterfaceKind::Topic => {
            let topic = doc.interfaces.topics.iter().find(|e| e.name == name);
            (
                None,
                topic
                    .and_then(|t| t.message_format.as_ref())
                    .map(estimate_serialized_size),
            )
        }
    }
}

/// Human-readable byte count (decimal units, matching the rest of the output).
#[expect(
    clippy::cast_precision_loss,
    reason = "the count is shown with one decimal, far below the precision of an f64"
)]
fn human_bytes(n: usize) -> String {
    let f = n as f64;
    if n < 1_000 {
        format!("{n}B")
    } else if f < 1e6 {
        format!("{:.1}KB", f / 1e3)
    } else if f < 1e9 {
        format!("{:.1}MB", f / 1e6)
    } else {
        format!("{:.1}GB", f / 1e9)
    }
}

/// The probe row note describing the real request→response payload sizes it
/// measured. A `≥` prefix marks a schema-derived lower bound (the format has a
/// variable-length field). `honored_full` is whether the producer **ever**
/// replied with the full requested response size; honoring sized replies is a
/// binary property of the producer's framework version, so a single full reply
/// proves it. Only a producer that never honored (predates sized probes, always
/// replies empty) is flagged; this is deliberately robust to a transient short
/// reply, which is otherwise position-dependent and would flicker the note.
fn payload_note(edge: &Edge, honored_full: bool) -> String {
    let side = |bytes: usize, variable: bool| {
        let s = human_bytes(bytes);
        if variable { format!("≥{s}") } else { s }
    };
    let mut note = format!(
        "payload {} → {}",
        side(edge.probe_request_size, edge.request_variable),
        side(edge.probe_response_size, edge.response_variable),
    );
    if edge.probe_response_size > 0 && !honored_full {
        note.push_str(" (rebuild producer for sized replies)");
    }
    note
}

/// The benchmark executor. Returns a result even on partial failure; per-edge
/// problems are encoded as notes on the rows rather than aborting the run.
/// Returns `None` once `cancel` is cancelled: the measurement in progress
/// stops, and no other one starts.
async fn run_benchmark(
    ctx: &BenchmarkActionContext,
    goal: StackBenchmarkGoal,
    tx: &UnboundedSender<StackBenchmarkFeedback>,
    cancel: &CancellationToken,
) -> Option<StackBenchmarkResult> {
    let timeout = Duration::from_millis(goal.per_sample_timeout_ms);
    let warmup = goal.warmup;
    let samples = goal.samples;

    let configs: Vec<NodeConfig> = ctx
        .node_stack
        .snapshot()
        .iter()
        .map(|h| h.read().config().clone())
        .collect();
    let mut edges = enumerate_edges(&configs);
    let mut contract_cache = ContractDocCache::new();
    resolve_probe_sizes(&mut edges, &configs, &mut contract_cache, &ctx.peppy_dirs);

    let topics = edges
        .iter()
        .filter(|e| e.kind == InterfaceKind::Topic)
        .count();
    let services = edges
        .iter()
        .filter(|e| e.kind == InterfaceKind::Service)
        .count();
    let actions = edges
        .iter()
        .filter(|e| e.kind == InterfaceKind::Action)
        .count();
    emit_feedback(
        tx,
        BenchmarkFeedbackStep::Enumerating,
        format!(
            "Found {} interface edge(s): {topics} topic(s), {services} service(s), {actions} action(s)",
            edges.len()
        ),
    );

    let mut rows: Vec<InterfaceLatency> = Vec::new();

    for edge in &edges {
        let probe_target = ProbeTarget::of(edge.kind);
        let probing = match probe_target {
            ProbeTarget::Node => format!("Probing producer node of {}", edge_label(edge)),
            ProbeTarget::Service | ProbeTarget::Action => format!("Probing {}", edge_label(edge)),
        };
        emit_feedback(tx, BenchmarkFeedbackStep::Probing, probing);
        rows.push(
            cancel
                .run_until_cancelled(measure_probe(
                    ctx,
                    edge,
                    warmup,
                    samples,
                    timeout,
                    probe_target,
                ))
                .await?,
        );
    }

    emit_feedback(
        tx,
        BenchmarkFeedbackStep::Aggregating,
        format!("Aggregated {} row(s)", rows.len()),
    );
    Some(StackBenchmarkResult::new(rows))
}

fn edge_label(edge: &Edge) -> String {
    let arrow = if edge.origin.is_some() { "➔" } else { "→" };
    format!(
        "{}:{} {arrow} {}:{}/{} (binding: {})",
        edge.from_node, edge.from_tag, edge.to_node, edge.to_tag, edge.interface, edge.link_id
    )
}

fn row_from_samples(
    edge: &Edge,
    measurement: MeasurementKind,
    samples_ns: Vec<u64>,
    note: Option<String>,
) -> InterfaceLatency {
    let summary = summarize(&samples_ns);
    InterfaceLatency {
        from_node: edge.from_node.clone(),
        from_tag: edge.from_tag.clone(),
        to_node: edge.to_node.clone(),
        to_tag: edge.to_tag.clone(),
        interface_name: edge.interface.clone(),
        link_id: edge.link_id.clone(),
        via_contract: edge.via_contract(),
        kind: edge.kind,
        measurement,
        p50_ns: summary.p50_ns,
        p90_ns: summary.p90_ns,
        mean_ns: summary.mean_ns,
        count: summary.count,
        samples_ns,
        note,
    }
}

/// What a timed probe round-trip targets, chosen by the kind of the edge it
/// measures.
#[derive(Clone, Copy)]
enum ProbeTarget {
    /// The edge's own service.
    Service,
    /// The action's goal service.
    Action,
    /// The producer node of a topic edge, through its always-on `node_health`
    /// framework service.
    Node,
}

impl ProbeTarget {
    fn of(kind: InterfaceKind) -> Self {
        match kind {
            InterfaceKind::Service => Self::Service,
            InterfaceKind::Action => Self::Action,
            InterfaceKind::Topic => Self::Node,
        }
    }

    fn measurement(self) -> MeasurementKind {
        match self {
            Self::Service => MeasurementKind::ServiceProbe,
            Self::Action => MeasurementKind::ActionProbe,
            Self::Node => MeasurementKind::NodeProbe,
        }
    }
}

/// Timed `Probe` round-trips, dispatched by `probe_target`:
/// - [`ProbeTarget::Service`] / [`ProbeTarget::Action`] target the edge's own service (or
///   the action's goal service);
/// - [`ProbeTarget::Node`] (topic edges) targets the producer node's always-on
///   `node_health` framework service, asking for a reply sized from the
///   topic's message schema; the real topic key is never published.
///
/// The user handler never runs; the measurement is clock-independent.
async fn measure_probe(
    ctx: &BenchmarkActionContext,
    edge: &Edge,
    warmup: u32,
    samples: u32,
    timeout: Duration,
    probe_target: ProbeTarget,
) -> InterfaceLatency {
    let measurement = probe_target.measurement();
    // The node-probe rides the node-keyed wire path regardless of how the topic
    // itself is keyed: `node_health` is a per-node framework service, so an
    // contract-implementation edge still probes the producer node directly.
    let target = match probe_target {
        ProbeTarget::Node => SenderTarget::node(&edge.to_node, &edge.to_tag),
        ProbeTarget::Service | ProbeTarget::Action => edge.target(),
    };
    let target = match target {
        Ok(t) => t,
        Err(e) => {
            return row_from_samples(
                edge,
                measurement,
                Vec::new(),
                Some(format!("invalid target: {e}")),
            );
        }
    };
    let service_name = match probe_target {
        ProbeTarget::Node => NODE_HEALTH_SERVICE,
        ProbeTarget::Service | ProbeTarget::Action => edge.interface.as_str(),
    };

    // Carry a real-payload-sized request and ask the producer to reply with the
    // real response size, so the round-trip reflects real serialization +
    // transport, still without running the handler.
    let request_size = edge.probe_request_size;
    let response_size = u32::try_from(edge.probe_response_size).unwrap_or(u32::MAX);

    let total = warmup.saturating_add(samples);
    let mut out = Vec::new();
    let mut any_success = false;
    let mut consecutive_errors: u32 = 0;
    // Whether the producer EVER returned the full requested response size.
    // Honoring sized replies is a binary property of the producer's framework
    // version, so one full reply proves it; keep it robust to a transient short
    // reply (e.g. an empty first/discovery reply) rather than trusting any single
    // sample, which would make the note flicker depending on ordering.
    let mut honored_full = false;
    for i in 0..total {
        let result = match probe_target {
            ProbeTarget::Action => {
                ActionMessenger::probe_latency(
                    &ctx.messenger,
                    &ctx.bound_core_node,
                    &ctx.core_instance_id,
                    target.clone(),
                    service_name,
                    None, // wildcard: the edge's producers all live on this daemon
                    timeout,
                    request_size,
                    response_size,
                )
                .await
            }
            ProbeTarget::Service | ProbeTarget::Node => {
                ServiceMessenger::probe_latency(
                    &ctx.messenger,
                    &ctx.bound_core_node,
                    &ctx.core_instance_id,
                    target.clone(),
                    service_name,
                    ServiceTarget::Any, // the edge's producers all live on this daemon
                    timeout,
                    request_size,
                    response_size,
                )
                .await
            }
        };
        if let Ok((d, resp_bytes)) = result {
            any_success = true;
            consecutive_errors = 0;
            honored_full |= resp_bytes >= edge.probe_response_size;
            if i >= warmup {
                out.push(saturating_nanos(d));
            }
        } else {
            consecutive_errors += 1;
            // Bail on a dead edge instead of spending the whole sample budget
            // waiting out the per-sample timeout on every probe.
            if !any_success && consecutive_errors >= 3 {
                break;
            }
        }
    }

    let note = if out.is_empty() {
        Some("unreachable (no producer instance responded)".to_string())
    } else if edge.probe_request_size == 0 && edge.probe_response_size == 0 {
        // No schema resolved → this was an empty probe; say so rather than
        // claiming a 0-byte payload measurement.
        Some("payload size unknown (no message schema)".to_string())
    } else {
        Some(payload_note(edge, honored_full))
    };
    row_from_samples(edge, measurement, out, note)
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::node::NodeConfigParser;

    fn parse(content: &str) -> NodeConfig {
        NodeConfigParser::from_content(content).expect("parse node config")
    }

    /// Consumer depending on the `uvc_camera:v1` contract (topic + service) and
    /// on a concrete `arm:v1` node (action).
    fn consumer() -> NodeConfig {
        parse(
            r#"{
                peppy_schema: "node/v1",
                manifest: {
                    name: "brain", tag: "v1", description: ["A test node."],
                    depends_on: {
                        contracts: [ { name: "uvc_camera", tag: "v1", link_id: "camera" } ],
                        nodes: [ { name: "arm", tag: "v1", link_id: "robot_controller" } ]
                    }
                },
                execution: { language: "rust", run_cmd: ["brain"] },
                interfaces: {
                    topics: { consumes: [ { link_id: "camera", name: "video_stream" } ] },
                    services: { consumes: [ { link_id: "camera", name: "video_stream_info" } ] },
                    actions: { consumes: [ { link_id: "robot_controller", name: "move_arm" } ] }
                }
            }"#,
        )
    }

    fn camera_mock() -> NodeConfig {
        parse(
            r#"{
                peppy_schema: "node/v1",
                manifest: {
                    name: "uvc_camera_python_mock", tag: "v1", description: ["A test node."],
                    implements: [ { name: "uvc_camera", tag: "v1", link_id: "cam" } ]
                },
                execution: { language: "rust", run_cmd: ["camera"] },
                interfaces: {
                    topics: { emits: [ { link_id: "cam", name: "video_stream" } ] },
                    services: { exposes: [ { link_id: "cam", name: "video_stream_info" } ] }
                }
            }"#,
        )
    }

    fn arm() -> NodeConfig {
        parse(
            r#"{
                peppy_schema: "node/v1",
                manifest: { name: "arm", tag: "v1", description: ["A test node."] },
                execution: { language: "rust", run_cmd: ["arm"] },
                interfaces: { actions: { exposes: [ { name: "move_arm", description: "A test action." } ] } }
            }"#,
        )
    }

    fn find<'a>(edges: &'a [Edge], iface: &str) -> &'a Edge {
        edges
            .iter()
            .find(|e| e.interface == iface)
            .unwrap_or_else(|| panic!("no edge for `{iface}`"))
    }

    #[test]
    fn enumerate_resolves_contract_deps_to_implementing_producer() {
        let configs = vec![consumer(), camera_mock(), arm()];
        let edges = enumerate_edges(&configs);

        // Two contract-implementation edges (topic + service) + one direct action.
        assert_eq!(edges.len(), 3, "edges: {}", edges.len());

        let video = find(&edges, "video_stream");
        assert_eq!(video.kind, InterfaceKind::Topic);
        assert_eq!(video.to_node, "uvc_camera_python_mock");
        assert_eq!(
            video.origin,
            Some(("uvc_camera".to_string(), "v1".to_string()))
        );
        assert_eq!(video.via_contract(), Some("uvc_camera:v1".to_string()));

        let info = find(&edges, "video_stream_info");
        assert_eq!(info.kind, InterfaceKind::Service);
        assert_eq!(
            info.origin,
            Some(("uvc_camera".to_string(), "v1".to_string()))
        );

        let move_arm = find(&edges, "move_arm");
        assert_eq!(move_arm.kind, InterfaceKind::Action);
        assert_eq!(move_arm.to_node, "arm");
        assert_eq!(move_arm.origin, None);
        assert_eq!(move_arm.via_contract(), None);
    }

    #[test]
    fn edge_target_picks_contract_vs_node() {
        let configs = vec![consumer(), camera_mock(), arm()];
        let edges = enumerate_edges(&configs);

        // Contract-backed artifacts must target the contract-keyed wire path.
        let video = find(&edges, "video_stream");
        let target = video.target().expect("contract target");
        assert!(target.is_contract());
        assert_eq!(target.name(), "uvc_camera");
        assert_eq!(target.tag(), "v1");

        // Direct node deps must target the node-keyed wire path.
        let move_arm = find(&edges, "move_arm");
        let target = move_arm.target().expect("node target");
        assert!(target.is_node());
        assert_eq!(target.name(), "arm");
    }

    #[test]
    fn enumerate_skips_contract_dep_without_provider() {
        // No implementing provider in the set: the contract edges drop out,
        // but the direct action edge survives.
        let configs = vec![consumer(), arm()];
        let edges = enumerate_edges(&configs);
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].interface, "move_arm");
    }

    #[test]
    fn human_bytes_uses_decimal_units() {
        assert_eq!(human_bytes(512), "512B");
        assert_eq!(human_bytes(1500), "1.5KB");
        assert_eq!(human_bytes(6_220_800), "6.2MB");
    }

    #[test]
    fn formats_from_node_sizes_topic_message_on_response_side() {
        let provider = parse(
            r#"{
                peppy_schema: "node/v1",
                manifest: { name: "camera", tag: "v1", description: ["A test node."] },
                execution: { language: "rust", run_cmd: ["camera"] },
                interfaces: { topics: { emits: [ {
                    name: "frames",
                    description: "A test topic.",
                    message_format: {
                        width: "u32",
                        height: "u32",
                        frame: { $type: "array", $items: "u8" }
                    }
                } ] } }
            }"#,
        );
        let (req, resp) = formats_from_node(Some(&provider), InterfaceKind::Topic, "frames");
        assert!(req.is_none(), "a topic has no request leg");
        let resp = resp.expect("topic message sized");
        assert!(resp.bytes > 0);
        assert!(resp.has_variable, "unbounded frame array is a lower bound");
        // An unknown topic name resolves to no size (→ empty probe).
        assert_eq!(
            formats_from_node(Some(&provider), InterfaceKind::Topic, "nope").1,
            None
        );
    }

    #[test]
    fn formats_from_contract_sizes_topic_message_on_response_side() {
        let doc = peppy_codec::contract::PeppyContractParser::from_content(
            r#"{
                peppy_schema: "contract/v1",
                manifest: { name: "uvc_camera", tag: "v1", description: ["A test contract."] },
                interfaces: { topics: [ {
                    name: "video_stream",
                    description: "A test topic.",
                    message_format: {
                        encoding: "string",
                        width: "u32",
                        height: "u32",
                        frame: { $type: "array", $items: "u8" }
                    }
                } ] }
            }"#,
        )
        .expect("parse interface");
        let (req, resp) = formats_from_contract(Some(&doc), InterfaceKind::Topic, "video_stream");
        assert!(req.is_none(), "a topic has no request leg");
        let resp = resp.expect("topic message sized");
        assert!(resp.bytes > 0);
        assert!(resp.has_variable);
    }

    #[test]
    fn formats_from_node_resolves_service_request_response_sizes() {
        let provider = parse(
            r#"{
                peppy_schema: "node/v1",
                manifest: { name: "arm", tag: "v1", description: ["A test node."] },
                execution: { language: "rust", run_cmd: ["arm"] },
                interfaces: { services: { exposes: [ {
                    name: "move_arm",
                    description: "A test service.",
                    request_message_format: { x: "f64", y: "f64", z: "f64" },
                    response_message_format: { ok: "bool" }
                } ] } }
            }"#,
        );
        let (req, resp) = formats_from_node(Some(&provider), InterfaceKind::Service, "move_arm");
        let req = req.expect("request sized");
        let resp = resp.expect("response sized");
        assert!(req.bytes > resp.bytes, "3×f64 request > a bool response");
        assert!(!req.has_variable && !resp.has_variable);
        // An unknown service name resolves to no sizes (→ empty probe).
        assert_eq!(
            formats_from_node(Some(&provider), InterfaceKind::Service, "nope").0,
            None
        );
    }

    fn probe_edge(req: usize, resp: usize, req_var: bool, resp_var: bool) -> Edge {
        Edge {
            from_node: "c".into(),
            from_tag: "v1".into(),
            to_node: "p".into(),
            to_tag: "v1".into(),
            interface: "svc".into(),
            link_id: "l".into(),
            origin: None,
            kind: InterfaceKind::Service,
            probe_request_size: req,
            probe_response_size: resp,
            request_variable: req_var,
            response_variable: resp_var,
        }
    }

    #[test]
    fn payload_note_marks_variable_and_degraded() {
        let edge = probe_edge(64, 4000, false, true);
        // The response side is a schema lower bound (`≥`); the producer honored
        // sized replies (returned the full size at least once), so no marker.
        assert_eq!(payload_note(&edge, true), "payload 64B → ≥4.0KB");
        // A producer that never honored the requested size predates sized
        // probes; flag it.
        assert!(payload_note(&edge, false).contains("rebuild producer"));
    }

    #[test]
    fn payload_note_no_marker_when_no_response_expected() {
        // An empty response schema (size 0) can't be "unhonored"; never flag it,
        // even if the producer replied empty.
        let edge = probe_edge(64, 0, false, false);
        assert!(!payload_note(&edge, false).contains("rebuild producer"));
    }
}
