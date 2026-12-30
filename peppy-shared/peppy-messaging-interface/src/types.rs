use super::adapters::mock::{MockAdapter, MockPublisher};
use super::call_proof::{CallProof, SignedCall};
use super::error::{Error, Result};
use super::failure::Failure;
use super::response_proof::{ResponseEvidence, ResponseSigning, SentCall};
use super::topic_stats::TopicMeters;
use super::wire::honez_format::{HonezWireFormat, ServiceReplyAttachment};
use super::wire::{
    ActionWireReceiver, ActionWireSender, Segment, SenderTarget, ServiceQueryKind,
    ServiceReplyKind, ServiceWireReceiver, ServiceWireSender, TopicWireReceiver, TopicWireSender,
};
use config::namespace::Namespace;
use config::node::{QoSProfile, TopicRetention};
use config::runtime::{EndpointRef, ProducerRef};
use config::write_access::TurnId;
#[cfg(feature = "honez")]
use honez::bytes::ZBytes;
use std::borrow::Cow;
use std::collections::HashSet;
use std::net::SocketAddr;

#[cfg(feature = "honez")]
use super::adapters::honez::{HonezAdapter, HonezPublisher};
#[cfg(feature = "router")]
use super::honezd::{RouterHealthChecker, RouterLinksProbe};

/// QoS settings for publishing messages
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublisherQoS {
    /// Best effort delivery with minimal latency
    /// - Priority: `DataLow`
    /// - Congestion: Drop
    /// - Express: true
    BestEffort,

    /// Standard reliable delivery for regular messages
    /// - Priority: Data
    /// - Congestion: Drop
    /// - Express: false
    #[default]
    Standard,

    /// Important messages that should be prioritized
    /// - Priority: `DataHigh`
    /// - Congestion: Block
    /// - Express: false
    Important,

    /// Critical real-time messages (e.g., safety-critical commands)
    /// - Priority: `RealTime`
    /// - Congestion: Block
    /// - Express: true
    Critical,
}

impl From<QoSProfile> for PublisherQoS {
    fn from(qos: QoSProfile) -> Self {
        match qos {
            QoSProfile::Standard => Self::Standard,
            QoSProfile::Reliable => Self::Important,
            QoSProfile::SensorData => Self::BestEffort,
            QoSProfile::Critical => Self::Critical,
        }
    }
}

/// QoS settings for subscribing to messages
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriberQoS {
    /// Standard reliable reception for regular messages
    #[default]
    Standard,

    /// High throughput reliable reception (e.g., sensor data streams)
    HighThroughput,
}

/// Per-QoS subscriber channel buffer sizes (flume / mpsc capacities).
///
/// `Default` takes the config model's defaults,
/// [`DEFAULT_STANDARD_BUFFER_SIZE`](config::peppy_config::DEFAULT_STANDARD_BUFFER_SIZE)
/// (128) and
/// [`DEFAULT_HIGH_THROUGHPUT_BUFFER_SIZE`](config::peppy_config::DEFAULT_HIGH_THROUGHPUT_BUFFER_SIZE)
/// (1024), the same constants that size a node's session when its runtime
/// config sets no sizes. The daemon overrides these from `peppy_config.json5`,
/// mainly to tune local sessions under either managed topology. The setting
/// matters most in peer mode, where there is no router relay to buffer between
/// a publisher and a subscriber.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscriberBufferSizes {
    pub standard: usize,
    pub high_throughput: usize,
}

impl Default for SubscriberBufferSizes {
    fn default() -> Self {
        Self {
            standard: config::peppy_config::DEFAULT_STANDARD_BUFFER_SIZE,
            high_throughput: config::peppy_config::DEFAULT_HIGH_THROUGHPUT_BUFFER_SIZE,
        }
    }
}

impl SubscriberBufferSizes {
    /// The channel buffer size for the given subscriber QoS tier.
    pub fn size_for(&self, qos: SubscriberQoS) -> usize {
        match qos {
            SubscriberQoS::Standard => self.standard,
            SubscriberQoS::HighThroughput => self.high_throughput,
        }
    }
}

/// How a topic subscription holds the messages its reader has not taken yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopicBuffer {
    /// Wait for room. A message that arrives while the queue is full waits
    /// until the reader takes one, and the transport's reception waits with
    /// it, so the stall reaches the publisher. The wait holds up every
    /// message that arrives over the same connection, not only the topic's.
    /// For a reader that consumes the stream, such as a node that follows a
    /// dependency's topic.
    Backpressure,
    /// Keep the newest messages, up to the queue capacity of the topic's QoS
    /// tier (or its retention depth, when that is larger). A message that
    /// arrives while the queue is full drops the oldest unread one, so the
    /// transport never waits for the reader. For a reader that can read late
    /// or not at all, such as a test that observes a node: its unread
    /// messages never hold up the other messages to its session.
    KeepLatest,
}

/// How many unread feedback messages a goal's caller keeps. A caller that
/// falls behind by more unread messages than its bound loses the stream: see
/// [`FeedbackBuffer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedbackBound(std::num::NonZeroUsize);

impl FeedbackBound {
    pub const fn new(unread_messages: std::num::NonZeroUsize) -> Self {
        Self(unread_messages)
    }

    pub const fn get(self) -> usize {
        self.0.get()
    }
}

/// How a goal's feedback subscription holds the messages its reader has not
/// taken yet: every message, until the reader takes it, up to the bound of
/// unread messages. The buffer never makes the transport wait for the
/// reader, so an unread feedback stream never holds up the other messages to
/// the same session, such as the goal's result. The end of the stream is
/// always kept.
///
/// A message that arrives while the reader is behind by the bound overflows
/// the buffer: the buffer drops every unread message, takes no message after
/// it, and raises its [`FeedbackOverflow`], so the reader learns of the loss
/// instead of missing a message without notice.
#[derive(Debug, Clone)]
pub struct FeedbackBuffer {
    bound: FeedbackBound,
    overflow: FeedbackOverflow,
}

impl FeedbackBuffer {
    pub fn new(bound: FeedbackBound) -> Self {
        Self {
            bound,
            overflow: FeedbackOverflow::default(),
        }
    }

    pub fn bound(&self) -> FeedbackBound {
        self.bound
    }

    /// The signal the buffer raises when it overflows.
    pub fn overflow(&self) -> FeedbackOverflow {
        self.overflow.clone()
    }
}

/// Raised once, when a goal's feedback buffer overflows. Clones share the
/// same signal.
#[derive(Debug, Clone, Default)]
pub struct FeedbackOverflow(std::sync::Arc<FeedbackOverflowState>);

#[derive(Debug, Default)]
struct FeedbackOverflowState {
    raised: std::sync::atomic::AtomicBool,
    notify: tokio::sync::Notify,
}

impl FeedbackOverflow {
    pub fn is_raised(&self) -> bool {
        self.0.raised.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Resolves once the buffer overflowed; pends while it has not.
    pub async fn raised(&self) {
        loop {
            let mut notified = std::pin::pin!(self.0.notify.notified());
            // Register interest before the check, so a raise between the
            // check and the wait is not missed.
            notified.as_mut().enable();
            if self.is_raised() {
                return;
            }
            notified.await;
        }
    }

    pub(crate) fn raise(&self) {
        self.0
            .raised
            .store(true, std::sync::atomic::Ordering::Release);
        self.0.notify.notify_waiters();
    }
}

// The daemon resolves buffer sizes as config types (config must not
// depend on pmi), so the field mapping lives here on pmi's side of the boundary
// instead of being re-inlined at each session-construction call site.
impl From<config::peppy_config::SubscriberBufferConfig> for SubscriberBufferSizes {
    fn from(config: config::peppy_config::SubscriberBufferConfig) -> Self {
        Self {
            standard: config.standard_buffer_size,
            high_throughput: config.high_throughput_buffer_size,
        }
    }
}

impl From<&config::runtime::DiscoveryConfig> for SubscriberBufferSizes {
    fn from(discovery: &config::runtime::DiscoveryConfig) -> Self {
        Self {
            standard: discovery.standard_buffer_size,
            high_throughput: discovery.high_throughput_buffer_size,
        }
    }
}

impl From<QoSProfile> for SubscriberQoS {
    fn from(qos: QoSProfile) -> Self {
        match qos {
            QoSProfile::SensorData => Self::HighThroughput,
            _ => Self::Standard,
        }
    }
}

/// Sentinel used by adapters when [`MessengerBackend::call_service`] is
/// invoked with `timeout: None`. Honez's `get` builder demands a finite
/// `Duration`; one day is far longer than any in-process or interactive
/// test wait, so it stands in for "wait indefinitely" without forcing
/// each adapter to track its own value.
///
/// The window must also cover the slowest legitimate user service handler:
/// once the consumer receives `Ack`, the honez query must stay open long
/// enough for the producer's `Response` reply. Shortening this would
/// silently cap how long a service handler may run.
pub(crate) const NO_TIMEOUT_SENTINEL: std::time::Duration = std::time::Duration::from_hours(24);

/// How long a service query stays open on the wire after its caller stopped
/// waiting for a reply.
///
/// The caller's deadline and the query's wire lifetime are two different
/// bounds. The deadline is the caller's: peppylib's `poll_service` stops
/// waiting when it passes and reports the outcome. The wire lifetime is the
/// transport's: every hop (the calling session, the router, the producer's
/// session) keeps the query pending until it completes or the lifetime ends,
/// and once it ends honez sends its own `Timeout` error reply, rejects any
/// later reply as unknown, and logs the rejection at every hop. Letting the
/// lifetime outlive the deadline by this grace means a reply that lands after
/// the caller gave up is delivered to the dropped reply stream and discarded
/// quietly, so a producer that stalled for a few seconds (a swapped-out
/// container VM, a saturated host) costs the caller one missed call and
/// nothing else. Only a query that stays unanswered past the grace is a
/// transport anomaly that honez reports. Ten seconds is honez's own default
/// query lifetime.
pub(crate) const LATE_REPLY_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// Wire lifetime of a service query whose caller waits `timeout` for a reply:
/// the caller's deadline plus [`LATE_REPLY_GRACE`], or [`NO_TIMEOUT_SENTINEL`]
/// when the caller waits indefinitely.
pub(crate) fn service_query_lifetime(timeout: Option<std::time::Duration>) -> std::time::Duration {
    timeout.map_or(NO_TIMEOUT_SENTINEL, |deadline| {
        deadline.saturating_add(LATE_REPLY_GRACE)
    })
}

/// Defines the messaging interface.
///
/// All methods take addressing structs from `crate::wire` rather than raw
/// keyexpressions. Each adapter is responsible for formatting them into its
/// own wire form internally. Only `wire::honez_format` is authorized to
/// produce raw keyexpressions.
pub trait MessengerBackend {
    /// Initialize the pubsub session.
    fn start_session(&mut self) -> impl Future<Output = Result<()>> + Send;

    /// Gracefully shuts down the pubsub session. For transports with a separate
    /// router process (e.g. Honez) this MUST be called while the router is
    /// still reachable: the close handshake undeclares every face on the
    /// router side, and skipping it leaves honez logging `Undefined face
    /// context` when the session Drop later tries to close over a dead
    /// transport.
    fn stop_session(&mut self) -> impl Future<Output = Result<()>> + Send;

    // ─── Topics ───────────────────────────────────────────────────────────

    /// Subscribe to a topic. With [`TopicRetention::Latest`] the subscription
    /// also receives the messages each publisher retains, oldest first.
    /// `buffer` holds the messages the reader has not taken yet.
    fn subscribe_topic(
        &self,
        recv: &TopicWireReceiver,
        qos: SubscriberQoS,
        retention: TopicRetention,
        buffer: TopicBuffer,
    ) -> impl Future<Output = Result<Subscription>> + Send;

    /// Publish a one-shot topic message. `is_primary` rides on the topic
    /// attachment (see `TopicAttachment` in `wire::honez_format`): a
    /// subscriber that wildcards the `link_id` slot drops a publish marked
    /// secondary. The session numbers the messages it publishes on one key as
    /// one stream until it stops. Refused on a topic the session retains.
    fn publish_topic(
        &mut self,
        sender: &TopicWireSender,
        payload: Payload,
        qos: PublisherQoS,
        is_primary: bool,
    ) -> impl Future<Output = Result<()>> + Send;

    // ─── Services ─────────────────────────────────────────────────────────

    /// Declare the producer's service queryable and return the handle that
    /// receives its [`IncomingRequest`]s. One queryable serves every bound
    /// `link_id`: its keyexpr has `*` at the `link_id` slot, and the adapter
    /// claims the default `_` segment for each query.
    fn listen_service(
        &self,
        recv: &ServiceWireReceiver,
    ) -> impl Future<Output = Result<ServiceQueryable>> + Send;

    /// Issue a service `get` and return a stream of replies (ACK + final
    /// response, possibly fanned out across multiple matching producers).
    /// `kind` rides on the query attachment so the producer can
    /// discriminate user requests from discovery probes without inspecting
    /// payload bytes. Query/reply correlation is internal to Honez, so no
    /// `request_id` is threaded through the wire format. `timeout` is how long
    /// the caller waits for a reply; the query itself stays open on the wire
    /// for `service_query_lifetime` of it, which outlives the caller's
    /// deadline by `LATE_REPLY_GRACE` and stands in for "indefinitely"
    /// with `NO_TIMEOUT_SENTINEL` when `timeout` is `None`.
    fn call_service(
        &self,
        sender: &ServiceWireSender,
        payload: Payload,
        kind: ServiceQueryKind,
        timeout: Option<std::time::Duration>,
    ) -> impl Future<Output = Result<ReplyStream>> + Send;

    // ─── Actions ──────────────────────────────────────────────────────────

    /// Subscribe to a specific goal's feedback stream, held in `buffer` until
    /// the reader takes it.
    fn subscribe_action_feedback(
        &self,
        sender: &ActionWireSender,
        goal_id: &str,
        buffer: FeedbackBuffer,
    ) -> impl Future<Output = Result<Subscription>> + Send;

    /// Declare the liveliness token advertising that `recv`'s action
    /// producer instance is alive. The token is removed by the transport
    /// when the producing session closes (gracefully or by hard process
    /// death), which is what lets consumers detect a producer that died
    /// without closing its goals. Dropping the returned
    /// [`LivelinessToken`] undeclares it explicitly.
    fn declare_action_liveliness(
        &self,
        recv: &ActionWireReceiver,
    ) -> impl Future<Output = Result<LivelinessToken>> + Send;

    /// Watch the liveliness of the producer instance `sender` targets.
    /// The returned watch immediately reports
    /// [`LivelinessEvent::Alive`] for a token that already exists
    /// (history), then streams `Alive` / `Gone` transitions as the
    /// producer's token appears and disappears.
    fn watch_action_producer(
        &self,
        sender: &ActionWireSender,
    ) -> impl Future<Output = Result<LivelinessWatch>> + Send;

    /// One-shot probe: is the liveliness token of the producer instance
    /// `sender` targets currently present? Issuing the query is fast (the
    /// returned future only awaits declaration); the answer is awaited via
    /// [`LivelinessProbe::resolve`], so callers can release any
    /// shared lock before waiting out the probe `timeout`.
    fn probe_action_producer(
        &self,
        sender: &ActionWireSender,
        timeout: std::time::Duration,
    ) -> impl Future<Output = Result<LivelinessProbe>> + Send;

    // ─── Client presence ─────────────────────────────────────────

    /// Declares the liveliness token of one process that sends goals.
    /// Holding the returned token advertises `client` until the token is
    /// dropped or the declaring session disappears.
    fn declare_client_presence(
        &self,
        client: &ClientPresence,
    ) -> impl Future<Output = Result<LivelinessToken>> + Send;

    /// Watches the liveliness token of one process that sends goals. A
    /// token that already exists is replayed as [`LivelinessEvent::Alive`]
    /// before live transitions are streamed.
    fn watch_client_presence(
        &self,
        client: &ClientPresence,
    ) -> impl Future<Output = Result<LivelinessWatch>> + Send;

    /// One-shot probe: is the liveliness token of `client` present? Issuing
    /// the query is fast; the answer is awaited via
    /// [`LivelinessProbe::resolve`].
    fn probe_client_presence(
        &self,
        client: &ClientPresence,
        timeout: std::time::Duration,
    ) -> impl Future<Output = Result<LivelinessProbe>> + Send;

    // ─── Core-node presence ──────────────────────────────────────

    /// Declares a liveliness token for one daemon generation. Holding the
    /// returned token advertises `(core_node, instance_id)` until the token is
    /// dropped or the declaring session disappears.
    fn declare_core_node_presence(
        &self,
        core_node: &Segment,
        instance_id: &Segment,
    ) -> impl Future<Output = Result<LivelinessToken>> + Send;

    /// Watches daemon presence, optionally restricted to one core-node name.
    /// Existing tokens are replayed as [`LivelinessEvent::Alive`] before live
    /// transitions are streamed.
    fn watch_core_node_presence(
        &self,
        core_node: Option<&Segment>,
    ) -> impl Future<Output = Result<LivelinessWatch<CoreNodePresence>>> + Send;

    /// Enumerates every currently live daemon token in `scope`, optionally
    /// restricted to one core-node name. Multiple instance ids for one name are
    /// intentionally preserved so callers can detect active name collisions.
    /// Issuing the query is fast; the replies are awaited via
    /// [`CoreNodePresenceList::collect`], so callers can release any shared
    /// lock before waiting out the query `timeout`.
    ///
    /// A session opened under a namespace uses [`PresenceScope::Session`]. A
    /// namespace-free session enumerating one workspace uses
    /// [`PresenceScope::Namespace`]; the query stays scoped to that workspace,
    /// so no other workspace's tokens are ever pulled.
    fn list_core_node_presence(
        &self,
        scope: PresenceScope<'_>,
        core_node: Option<&Segment>,
        timeout: std::time::Duration,
    ) -> impl Future<Output = Result<CoreNodePresenceList>> + Send;

    // ─── Router lifecycle ─────────────────────────────────────────────────

    /// Starts the router in background and immediately returns for engines
    /// that use a router. Only relevant when the library is brokering between
    /// nodes; client-only adapters can no-op.
    fn start_router(&mut self) -> impl Future<Output = Result<()>> + Send;

    /// Stops the router.
    fn stop_router(&mut self) -> impl Future<Output = Result<()>> + Send;

    /// Returns the socket address (host and port) of this messenger backend.
    fn get_host(&self) -> SocketAddr;
}

/// Opaque drop-guard returned by adapters. The handle's `Drop` releases the
/// backing messenger entity (honez's `Subscriber<()>` / `Queryable<()>`,
/// which undeclare on drop; or [`AbortOnDrop`] for the mock adapter, which
/// drives the messaging surface with a spawned forwarder task).
///
/// Crate-private because only adapter modules construct guards; the `Any`
/// bound is an implementation detail used to erase heterogeneous adapter
/// types, not a downcast surface for callers.
pub(crate) type Guard = Box<dyn std::any::Any + Send + Sync>;

/// Wraps a tokio task handle so dropping the wrapper cancels the task.
/// `AbortHandle` alone does not abort on drop (only the explicit `.abort()`
/// call does), so adapters that need that semantics wrap their handle in
/// this type before stashing it in a [`Guard`].
pub(crate) struct AbortOnDrop(tokio::task::AbortHandle);

impl AbortOnDrop {
    pub(crate) fn new(handle: tokio::task::AbortHandle) -> Self {
        Self(handle)
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Caller-side handle for a topic or goal-feedback subscription. The
/// adapter-owned `_guard` keeps the underlying messenger entity (honez
/// `Subscriber<()>`, mock registration token, etc.) alive for the lifetime of
/// this struct and releases it cleanly on drop.
///
/// The channel is a `flume` channel rather than `tokio::sync::mpsc` because
/// honez's reception callback runs synchronously inside honez's tokio
/// runtime, where `tokio::sync::mpsc::Sender::blocking_send` panics. A
/// topic's channel is bounded. With [`TopicBuffer::Backpressure`] a full one
/// blocks the reception thread, which carries the backpressure to the
/// publisher; with [`TopicBuffer::KeepLatest`] it drops its oldest unread
/// message instead. A goal's feedback channel never blocks it either: see
/// [`FeedbackBuffer`] and the `subscription_buffer` module.
#[derive(Debug)]
pub struct Subscription {
    pub rx: flume::Receiver<TopicMessage>,
    _guard: Guard,
}

impl Subscription {
    pub(crate) fn new(rx: flume::Receiver<TopicMessage>, guard: Guard) -> Self {
        Self { rx, _guard: guard }
    }

    pub async fn on_next_message(&mut self) -> Option<TopicMessage> {
        self.rx.recv_async().await.ok()
    }
}

/// Opaque liveliness token returned by declaration APIs. Holding it keeps the
/// token advertised; dropping it (or losing the declaring session, however
/// that happens) removes the token, which watchers observe as
/// [`LivelinessEvent::Gone`].
#[derive(Debug)]
pub struct LivelinessToken {
    _guard: Guard,
}

impl LivelinessToken {
    pub(crate) fn new(guard: Guard) -> Self {
        Self { _guard: guard }
    }
}

/// One live core-node daemon generation advertised through the presence
/// primitive. The core-node name is the identity; `instance_id` distinguishes
/// concurrent claims of that name and successive daemon generations.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CoreNodePresence {
    pub core_node: String,
    pub instance_id: String,
}

impl CoreNodePresence {
    pub fn new(core_node: impl Into<String>, instance_id: impl Into<String>) -> Self {
        Self {
            core_node: core_node.into(),
            instance_id: instance_id.into(),
        }
    }
}

/// One process that sends goals: the core node and instance id it sends as,
/// and a generation unique to the process. A provider watches the
/// liveliness token of each sender of its goals, to cancel the goals of a
/// sender that is gone.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClientPresence {
    pub core_node: Segment,
    pub instance_id: Segment,
    pub generation: Segment,
}

/// Which workspace a presence query enumerates.
///
/// The two variants are genuinely different observations, not one observation
/// with a flag, which is why this is a type rather than an `Option`. A
/// namespaced session never sees its own prefix (honez prepends it on egress
/// and strips it on ingress), so [`Self::Session`] is the only scope such a
/// session can express. A namespace-free observer sees keys exactly as they
/// travel the wire, prefix included, and so must name the workspace it wants
/// with [`Self::Namespace`]; its query stays scoped to that one workspace and
/// never enumerates another's tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresenceScope<'a> {
    /// The namespace the querying session itself was opened under.
    Session,
    /// One named project namespace, observed from a namespace-free session.
    Namespace(&'a Namespace),
}

impl<'a> PresenceScope<'a> {
    /// Rebuilds a scope from a borrowed namespace. Paired with
    /// [`Self::to_namespace`] so a `'static` transport reply callback can carry
    /// the scope its selector was built with.
    pub fn from_namespace(namespace: Option<&'a Namespace>) -> Self {
        match namespace {
            Some(namespace) => Self::Namespace(namespace),
            None => Self::Session,
        }
    }

    /// Clones out the scope's namespace so it can be moved into a `'static`
    /// transport reply callback. See [`Self::from_namespace`].
    pub fn to_namespace(self) -> Option<Namespace> {
        match self {
            Self::Session => None,
            Self::Namespace(namespace) => Some(namespace.clone()),
        }
    }
}

/// A liveliness transition and the transport-neutral value represented by the
/// token. Action-producer watches use the default `T = ()`; core-node presence
/// watches carry a [`CoreNodePresence`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LivelinessEvent<T = ()> {
    /// The token is (or became) present.
    Alive(T),
    /// The token disappeared. For action producers this is a raw transport
    /// signal: peppylib confirms with
    /// [`MessengerBackend::probe_action_producer`] before declaring the
    /// producer dead, since a router bounce can surface a transient `Gone`
    /// for a still-alive producer.
    Gone(T),
}

/// Consumer-side liveliness watch. The channel is unbounded:
/// liveliness transitions are rare (bounded by producer restarts and router
/// flaps) and the producing side runs inside the transport's reception
/// callback, which must never block.
#[derive(Debug)]
pub struct LivelinessWatch<T = ()> {
    pub rx: flume::Receiver<LivelinessEvent<T>>,
    _guard: Guard,
}

impl<T> LivelinessWatch<T> {
    pub(crate) fn new(rx: flume::Receiver<LivelinessEvent<T>>, guard: Guard) -> Self {
        Self { rx, _guard: guard }
    }
}

/// In-flight liveliness probe issued by
/// [`MessengerBackend::probe_action_producer`]. The transport sends `()`
/// when a matching token is found and drops its sender when the query
/// finalizes, so [`resolve`](Self::resolve) maps "channel yielded" to
/// alive and "channel disconnected" to gone.
#[derive(Debug)]
pub struct LivelinessProbe {
    rx: flume::Receiver<()>,
}

impl LivelinessProbe {
    pub(crate) fn new(rx: flume::Receiver<()>) -> Self {
        Self { rx }
    }

    /// Waits for the probe's answer: `true` iff the producer's liveliness
    /// token is currently present. Bounded by the `timeout` the probe was
    /// issued with (the transport finalizes the query then).
    pub async fn resolve(self) -> bool {
        self.rx.recv_async().await.is_ok()
    }
}

/// In-flight presence enumeration issued by
/// [`MessengerBackend::list_core_node_presence`]. The transport sends one
/// parsed token per reply and drops its sender when the query finalizes,
/// so [`collect`](Self::collect) ends exactly when every reply was
/// delivered.
#[derive(Debug)]
pub struct CoreNodePresenceList {
    rx: flume::Receiver<Result<CoreNodePresence>>,
}

impl CoreNodePresenceList {
    pub(crate) fn new(rx: flume::Receiver<Result<CoreNodePresence>>) -> Self {
        Self { rx }
    }

    /// Waits for the enumeration's replies. Bounded by the `timeout` the
    /// query was issued with (the transport finalizes the query then).
    /// Duplicate replies for the same logical token are collapsed: a routed
    /// liveliness query can observe one declaration through multiple matching
    /// paths, but presence is a set rather than a multiset.
    pub async fn collect(self) -> Result<Vec<CoreNodePresence>> {
        let mut presences = Vec::new();
        let mut seen = HashSet::new();
        while let Ok(presence) = self.rx.recv_async().await {
            match presence {
                Ok(presence) if seen.insert(presence.clone()) => presences.push(presence),
                Ok(_) => {}
                Err(err) => {
                    tracing::error!(%err, "dropping malformed core-node presence result");
                }
            }
        }
        Ok(presences)
    }
}

/// Server-side handle yielded by [`MessengerBackend::listen_service`] for a
/// service or action sub-service. The adapter-owned `_guard` keeps the
/// producer's one queryable (a Honez `Queryable<()>`, or the mock's
/// forwarder task) alive. Dropping the handle undeclares it.
///
/// Like [`Subscription`], the channel uses `flume` so the honez reception
/// callback can `send` synchronously with backpressure rather than dropping
/// inbound requests when the consumer falls behind.
#[derive(Debug)]
pub struct ServiceQueryable {
    pub rx: flume::Receiver<IncomingRequest>,
    _guard: Guard,
}

impl ServiceQueryable {
    pub(crate) fn new(rx: flume::Receiver<IncomingRequest>, guard: Guard) -> Self {
        Self { rx, _guard: guard }
    }
}

/// One reply delivered by [`MessengerBackend::call_service`]. Pairs the
/// topic-shape reply [`TopicMessage`] (caller-visible payload + responder
/// identity, parsed from the reply keyexpr) with the [`ServiceReplyKind`]
/// the producer set on the reply attachment. The consumer's poll loop
/// matches on `kind` to skip ACKs, return regular responses, and surface
/// handler errors without inspecting payload bytes.
#[derive(Debug)]
pub struct ServiceReply {
    message: TopicMessage,
    kind: ServiceReplyKind,
}

impl ServiceReply {
    /// The reply `message` with `attachment`, to the call that `sent` signed
    /// when the call is signed.
    pub(crate) fn received(
        message: TopicMessage,
        attachment: ServiceReplyAttachment,
        sent: Option<&SentCall>,
    ) -> Self {
        let evidence = sent
            .zip(attachment.proof)
            .map(|(sent, proof)| Box::new(sent.evidence(&message, proof)));
        Self {
            message: TopicMessage {
                evidence,
                ..message
            },
            kind: attachment.kind,
        }
    }

    pub fn message(&self) -> &TopicMessage {
        &self.message
    }

    pub fn into_message(self) -> TopicMessage {
        self.message
    }

    pub fn kind(&self) -> ServiceReplyKind {
        self.kind
    }
}

/// Caller-side reply stream returned by [`MessengerBackend::call_service`]. A
/// single in-flight service call may receive multiple replies: at minimum an
/// ACK followed by the real response, plus additional replies from sibling
/// producers when a wildcard-scoped call (a discovery probe or a
/// core-node-scoped infra call) reaches several producers. Each
/// [`ServiceReply`] carries the producer-set kind on its attachment so
/// peppylib can discriminate without inspecting payload bytes.
#[derive(Debug)]
pub struct ReplyStream {
    pub rx: tokio::sync::mpsc::Receiver<ServiceReply>,
    _guard: Option<Guard>,
}

impl ReplyStream {
    pub(crate) fn new(rx: tokio::sync::mpsc::Receiver<ServiceReply>, guard: Option<Guard>) -> Self {
        Self { rx, _guard: guard }
    }
}

/// A single service request delivered to the responder. `token` is the
/// only legal way to send replies: peppylib calls `respond_ack` first
/// (lets the consumer distinguish `ServiceUnreachable` from `ServiceTimeout`),
/// then exactly one terminal `respond_response` / `respond_failure`.
#[derive(Debug)]
pub struct IncomingRequest {
    pub payload: Payload,
    /// Whether this is a user request (handler should run) or a discovery
    /// probe (the framework auto-replies with [`ServiceReplyKind::Response`]
    /// and an empty payload, never invoking the user handler). Decoded
    /// from the mandatory query attachment.
    pub kind: ServiceQueryKind,
    /// Caller's `core_node` segment, parsed from the inbound query selector.
    pub caller_core: String,
    /// Caller's `instance_id` segment, parsed from the inbound query selector.
    pub caller_inst: String,
    /// The key expression of the query, without the namespace: what the
    /// signature of a signed call covers, with the namespace, the kind and
    /// the payload.
    pub key_expr: String,
    /// The namespace of the session that received the query.
    pub namespace: String,
    /// The proof of the sender, when the call is signed.
    pub proof: Option<CallProof>,
    pub token: ResponseToken,
}

impl IncomingRequest {
    /// What the proof of this request signs, over `payload`, the bytes of
    /// its payload.
    pub fn signed_call<'a>(&'a self, payload: &'a [u8]) -> SignedCall<'a> {
        SignedCall {
            namespace: &self.namespace,
            key_expr: &self.key_expr,
            kind: self.kind,
            payload,
        }
    }
}

/// Opaque handle that lets the responder send replies back to a specific
/// in-flight caller. One token per [`IncomingRequest`]. Constructed inside
/// the adapter; peppylib stores it on a `ServiceResponder`.
///
/// The reply protocol is two-step: `respond_ack` is non-consuming and runs
/// first, then exactly one terminal `respond_response` or
/// `respond_failure` consumes the token. Consuming the token drops
/// the underlying Honez `Query` (or mock reply channel), closing the
/// consumer's reply stream after the final reply is observed.
#[derive(Debug)]
pub enum ResponseToken {
    #[cfg(feature = "honez")]
    Honez(HonezResponseToken),
    Mock(MockResponseToken),
}

impl ResponseToken {
    /// Sends the ACK reply (empty payload, `ServiceReplyKind::Ack` on the
    /// reply attachment). Non-consuming so the same token can deliver the
    /// terminal response afterward. The consumer's poll loop uses the ACK
    /// to distinguish `ServiceUnreachable` (no ACK at all) from
    /// `ServiceTimeout` (ACK received but handler didn't reply in time).
    pub async fn respond_ack(&self) -> Result<()> {
        let empty = Payload::from_bytes(bytes::Bytes::new());
        self.respond_with_kind(empty, ServiceReplyKind::Ack, None)
            .await
    }

    /// Sends the terminal user response (`ServiceReplyKind::Response`).
    /// Consumes the token so no further replies can be sent for this
    /// request. Also used for the producer's transparent reply to a
    /// `ServiceQueryKind::Probe` query, with an empty payload. Probes
    /// must NOT use [`Self::respond_ack`] because the consumer's poll
    /// loop would otherwise skip the only reply the probe path produces.
    pub async fn respond_response(self, payload: Payload) -> Result<()> {
        self.respond_with_kind(payload, ServiceReplyKind::Response, None)
            .await
    }

    /// As [`Self::respond_response`], with the proof of the daemon that
    /// `signing` gives.
    pub async fn respond_signed_response(
        self,
        payload: Payload,
        signing: &ResponseSigning,
    ) -> Result<()> {
        self.respond_with_kind(payload, ServiceReplyKind::Response, Some(signing))
            .await
    }

    /// Sends an error reply: the wire form of `failure` rides in the
    /// payload, with `ServiceReplyKind::Failure` on the attachment so the
    /// consumer's poll loop surfaces the failure instead of returning the
    /// bytes as a normal response. Consumes the token.
    pub async fn respond_failure(self, failure: &Failure) -> Result<()> {
        let payload = Payload::from_bytes(failure.encode());
        self.respond_with_kind(payload, ServiceReplyKind::Failure, None)
            .await
    }

    /// Sends one reply of `kind`, signed when `signing` is given, through the
    /// transport that delivered the request.
    async fn respond_with_kind(
        &self,
        payload: Payload,
        kind: ServiceReplyKind,
        signing: Option<&ResponseSigning>,
    ) -> Result<()> {
        let proof = signing.map(|signing| signing.prove(self.reply_keyexpr(), &payload.as_bytes()));
        let attachment = ServiceReplyAttachment { kind, proof };
        match self {
            #[cfg(feature = "honez")]
            Self::Honez(token) => token.respond(payload, &attachment).await,
            Self::Mock(token) => token.respond(payload, attachment).await,
        }
    }

    fn reply_keyexpr(&self) -> &str {
        match self {
            #[cfg(feature = "honez")]
            Self::Honez(token) => &token.reply_keyexpr,
            Self::Mock(token) => &token.reply_keyexpr,
        }
    }
}

/// Honez-backed variant of [`ResponseToken`]. Carries the inbound `Query`
/// plus a precomputed concrete reply keyexpr (topic-shape, with caller and
/// responder identities filled in) so `parse_topic_keyexpr` on the caller
/// side surfaces the responder's `(core_node, instance_id)` to the user.
#[derive(Debug)]
#[cfg(feature = "honez")]
pub struct HonezResponseToken {
    query: honez::query::Query,
    reply_keyexpr: String,
}

#[cfg(feature = "honez")]
impl HonezResponseToken {
    pub(crate) fn new(query: honez::query::Query, reply_keyexpr: String) -> Self {
        Self {
            query,
            reply_keyexpr,
        }
    }

    async fn respond(&self, payload: Payload, attachment: &ServiceReplyAttachment) -> Result<()> {
        self.query
            .reply(self.reply_keyexpr.as_str(), payload.into_zbytes())
            .attachment(attachment.encode())
            .await
            .map_err(|e| Error::BackendError(e.to_string()))?;
        Ok(())
    }
}

/// The half of the reply channel of a mock query that its producers write to.
pub(crate) type MockReplySender = tokio::sync::mpsc::Sender<(TopicMessage, ServiceReplyAttachment)>;

/// In-process variant of [`ResponseToken`]. Holds the reply channel half
/// the mock's `call_service` is reading from, so each reply pushes one
/// message and its attachment back to the caller.
#[derive(Debug)]
pub struct MockResponseToken {
    reply_tx: MockReplySender,
    reply_keyexpr: String,
}

impl MockResponseToken {
    pub(crate) fn new(reply_tx: MockReplySender, reply_keyexpr: String) -> Self {
        Self {
            reply_tx,
            reply_keyexpr,
        }
    }

    async fn respond(&self, payload: Payload, attachment: ServiceReplyAttachment) -> Result<()> {
        let message = TopicMessage::new(&self.reply_keyexpr, payload)?;
        self.reply_tx
            .send((message, attachment))
            .await
            .map_err(|_| Error::BackendError("mock reply channel closed".into()))?;
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Payload {
    inner: PayloadInner,
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum PayloadInner {
    Bytes(bytes::Bytes),
    #[cfg(feature = "honez")]
    Honez(ZBytes),
}

/// This payload struct avoids copy/cloning until it's needed
impl Payload {
    pub fn from_bytes(bytes: bytes::Bytes) -> Self {
        Self {
            inner: PayloadInner::Bytes(bytes),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn len(&self) -> usize {
        match &self.inner {
            PayloadInner::Bytes(b) => b.len(),
            #[cfg(feature = "honez")]
            PayloadInner::Honez(z) => z.len(),
        }
    }

    /// Returns a borrowed view of the payload when it is contiguous, or an owned buffer otherwise.
    pub fn as_bytes(&self) -> Cow<'_, [u8]> {
        match &self.inner {
            PayloadInner::Bytes(b) => Cow::Borrowed(b.as_ref()),
            #[cfg(feature = "honez")]
            PayloadInner::Honez(z) => z.to_bytes(),
        }
    }

    /// Returns the payload as a contiguous buffer if possible.
    /// This may allocate when the underlying storage is non-contiguous (e.g. Honez multi-slice).
    pub fn to_bytes(&self) -> bytes::Bytes {
        match &self.inner {
            PayloadInner::Bytes(b) => b.clone(),
            #[cfg(feature = "honez")]
            PayloadInner::Honez(z) => contiguous_honez_bytes(z),
        }
    }

    /// Converts the payload into a contiguous buffer, consuming self.
    /// This is zero-copy when the payload was already backed by `bytes::Bytes`.
    pub fn into_bytes(self) -> bytes::Bytes {
        match self.inner {
            PayloadInner::Bytes(b) => b,
            #[cfg(feature = "honez")]
            PayloadInner::Honez(z) => contiguous_honez_bytes(&z),
        }
    }

    #[cfg(feature = "honez")]
    pub fn from_zbytes(zbytes: ZBytes) -> Self {
        Self {
            inner: PayloadInner::Honez(zbytes),
        }
    }

    #[cfg(feature = "honez")]
    pub fn into_zbytes(self) -> ZBytes {
        match self.inner {
            PayloadInner::Bytes(b) => ZBytes::from(b),
            PayloadInner::Honez(z) => z,
        }
    }
}

/// Copies a honez payload into one owned buffer: a single slice is copied out
/// of the buffer honez holds, and several slices are gathered in order.
#[cfg(feature = "honez")]
fn contiguous_honez_bytes(zbytes: &ZBytes) -> bytes::Bytes {
    match zbytes.to_bytes() {
        Cow::Borrowed(slice) => bytes::Bytes::copy_from_slice(slice),
        Cow::Owned(vec) => bytes::Bytes::from(vec),
    }
}

impl From<bytes::Bytes> for Payload {
    fn from(value: bytes::Bytes) -> Self {
        Self::from_bytes(value)
    }
}

impl PartialEq<bytes::Bytes> for Payload {
    fn eq(&self, other: &bytes::Bytes) -> bool {
        match &self.inner {
            PayloadInner::Bytes(b) => b == other,
            #[cfg(feature = "honez")]
            PayloadInner::Honez(z) => z.to_bytes().as_ref() == other.as_ref(),
        }
    }
}

impl PartialEq<Payload> for bytes::Bytes {
    fn eq(&self, other: &Payload) -> bool {
        other == self
    }
}

/// Envelope for messages travelling through the transport layer.
#[derive(Debug, Clone)]
pub struct TopicMessage {
    key_expr: String,
    instance_id: String,
    core_node: String,
    link_id: String,
    payload: Payload,
    turn: Option<TurnId>,
    evidence: Option<Box<ResponseEvidence>>,
}

impl TopicMessage {
    pub fn new(key_expr: &str, payload: impl Into<Payload>) -> Result<Self> {
        let parsed = HonezWireFormat::parse_topic_keyexpr(key_expr)?;
        Ok(Self {
            key_expr: key_expr.to_string(),
            instance_id: parsed.instance_id,
            core_node: parsed.core_node,
            link_id: parsed.link_id,
            payload: payload.into(),
            turn: None,
            evidence: None,
        })
    }

    /// The message as its sender emitted it under `turn`.
    #[must_use]
    pub(crate) fn in_turn(self, turn: Option<TurnId>) -> Self {
        Self { turn, ..self }
    }

    /// Build a `TopicMessage` from already-parsed sender identity. Used for
    /// messages whose source isn't a topic keyexpr, such as the service
    /// request path, where the caller's `core_node` and `instance_id` come
    /// out of the Honez queryable selector and round-tripping them through
    /// a synthetic keyexpr only to re-parse would be wasted work. The
    /// internal `key_expr` and `link_id` fields are left empty since no
    /// consumer reads them for this path.
    pub fn from_parts(core_node: String, instance_id: String, payload: impl Into<Payload>) -> Self {
        Self {
            key_expr: String::new(),
            instance_id,
            core_node,
            link_id: String::new(),
            payload: payload.into(),
            turn: None,
            evidence: None,
        }
    }

    #[cfg(feature = "honez")]
    pub fn from_zbytes(key_expr: &str, zbytes: ZBytes) -> Result<Self> {
        Self::new(key_expr, Payload::from_zbytes(zbytes))
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub fn core_node(&self) -> &str {
        &self.core_node
    }

    /// Producer's bound `link_id`, parsed out of the inbound keyexpr at
    /// segment 8 of the topic publish format (a service reply carries the
    /// responder's claimed `link_id` at the same segment): the endpoint of a
    /// contract. Empty for a message built with [`Self::from_parts`], such as
    /// a service request.
    pub fn link_id(&self) -> &str {
        &self.link_id
    }

    /// The address of the sender as a producer of `target`: with the endpoint
    /// that it answers or publishes under when `target` is a contract.
    pub fn producer_of(&self, target: &SenderTarget) -> Result<ProducerRef> {
        let producer = ProducerRef::new(&*self.core_node, &*self.instance_id);
        if !target.is_contract() {
            return Ok(producer);
        }
        let endpoint = EndpointRef::from_wire_segment(&self.link_id)
            .map_err(|error| Error::BackendError(error.to_string()))?;
        Ok(producer.at(endpoint))
    }

    /// The turn under which a consumer of a contract emitted the message to a
    /// device; `None` on every other message.
    pub fn turn(&self) -> Option<TurnId> {
        self.turn
    }

    /// The evidence of the daemon that gave the message, for a response that
    /// its daemon signed; `None` on every other message.
    pub fn into_evidence(self) -> Option<ResponseEvidence> {
        self.evidence.map(|evidence| *evidence)
    }

    pub fn payload(&self) -> &Payload {
        &self.payload
    }

    pub fn into_payload(self) -> Payload {
        self.payload
    }

    /// Raw keyexpr the message arrived on. Empty for a message built with
    /// [`Self::from_parts`]. The wire format belongs to
    /// `wire::honez_format::HonezWireFormat`, so consumers read the parsed
    /// identity getters rather than this string.
    pub fn key_expr(&self) -> &str {
        &self.key_expr
    }
}

/// Dispatches the Messenger calls to the appropriate backend without using the heap
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "the adapter dispatches without a heap allocation, so no variant is boxed"
)]
pub enum MessengerAdapter {
    #[cfg(feature = "honez")]
    Honez(HonezAdapter),
    Mock(MockAdapter),
}

/// Main messaging implementation
#[derive(Debug)]
pub struct Messenger {
    pub adapter: MessengerAdapter,
}

impl Messenger {
    pub fn new(adapter: MessengerAdapter) -> Self {
        Self { adapter }
    }

    pub fn messaging_port(&self) -> u16 {
        self.get_host().port()
    }

    /// Returns the complete Honez locator used by this messenger, including its
    /// transport protocol. Mock messengers have no network locator.
    #[cfg(feature = "honez")]
    pub fn messaging_locator(&self) -> Option<crate::HonezEndpoint> {
        match &self.adapter {
            MessengerAdapter::Honez(adapter) => Some(adapter.client_locator()),
            MessengerAdapter::Mock(_) => None,
        }
    }

    /// Returns a lock-free [`RouterHealthChecker`] for the router watchdog, or
    /// `None` for backends without a Honez router (e.g. the mock).
    #[cfg(feature = "router")]
    pub fn router_health_checker(&self) -> Option<RouterHealthChecker> {
        match &self.adapter {
            MessengerAdapter::Honez(adapter) => Some(adapter.router_health_checker()),
            MessengerAdapter::Mock(_) => None,
        }
    }

    /// Returns a lock-free [`RouterLinksProbe`] waiting on the managed router's
    /// configured `connect` links, or `None` when there is nothing to wait for
    /// (mock backend, no/external router, or no connect endpoints configured).
    /// The daemon runs it (bounded, fail-open) before its boot-time presence
    /// check so the check sees the wired mesh instead of racing honezd's dials.
    #[cfg(feature = "router")]
    pub fn router_links_probe(&self) -> Option<RouterLinksProbe> {
        match &self.adapter {
            MessengerAdapter::Honez(adapter) => adapter.router_links_probe(),
            MessengerAdapter::Mock(_) => None,
        }
    }

    /// Returns whether the Honez router was adopted from an operator-managed
    /// process. Mock backends never adopt a router.
    #[cfg(feature = "router")]
    pub fn router_is_adopted(&self) -> bool {
        match &self.adapter {
            MessengerAdapter::Honez(adapter) => adapter.router_is_adopted(),
            MessengerAdapter::Mock(_) => false,
        }
    }

    /// Whether the owned router runs under an operator-pinned `ZENOH_CONFIG`
    /// file. Mock backends and external routers are never pinned. See
    /// [`crate::HonezAdapter::router_config_is_pinned`].
    #[cfg(feature = "router")]
    pub fn router_config_is_pinned(&self) -> bool {
        match &self.adapter {
            MessengerAdapter::Honez(adapter) => adapter.router_config_is_pinned(),
            MessengerAdapter::Mock(_) => false,
        }
    }

    /// What the session measures of the topics it publishes and subscribes
    /// to. The handle reads the measurements at any time, with no call to
    /// the messenger.
    pub fn topic_meters(&self) -> TopicMeters {
        match &self.adapter {
            #[cfg(feature = "honez")]
            MessengerAdapter::Honez(adapter) => adapter.topic_meters(),
            MessengerAdapter::Mock(adapter) => adapter.topic_meters(),
        }
    }

    /// Pre-bind a per-topic publisher. The returned [`MessengerPublisher`]
    /// publishes to the same wire keyexpr as [`MessengerBackend::publish_topic`]
    /// for the same `sender`, but skips the central `Arc<Mutex<Messenger>>`
    /// lock that all other operations contend on, which suits periodic or
    /// per-frame publish loops.
    ///
    /// With [`TopicRetention::Latest`] the session keeps the topic's newest
    /// messages until it stops, for subscribers that join later. Once a topic
    /// retains, a declaration with another retention or QoS is refused.
    pub fn declare_topic_publisher(
        &self,
        sender: &TopicWireSender,
        qos: PublisherQoS,
        retention: TopicRetention,
    ) -> Result<MessengerPublisher> {
        match &self.adapter {
            #[cfg(feature = "honez")]
            MessengerAdapter::Honez(adapter) => Ok(MessengerPublisher::Honez(
                adapter.declare_topic_publisher(sender, qos, retention)?,
            )),
            MessengerAdapter::Mock(adapter) => Ok(MessengerPublisher::Mock(
                adapter.declare_topic_publisher(sender, qos, retention)?,
            )),
        }
    }

    /// Forgets what this session declared on the topic of `sender`, for an
    /// endpoint that ended. A subscriber that joins later gets no message that
    /// the topic retained, once each publisher of it is dropped too.
    pub fn forget_topic(&self, sender: &TopicWireSender) {
        match &self.adapter {
            #[cfg(feature = "honez")]
            MessengerAdapter::Honez(adapter) => adapter.forget_topic(sender),
            MessengerAdapter::Mock(adapter) => adapter.forget_topic(sender),
        }
    }

    /// Pre-bind a per-goal action-feedback publisher. Mirrors
    /// [`declare_topic_publisher`](Self::declare_topic_publisher) for action
    /// feedback streams keyed by `goal_id`.
    pub fn declare_action_feedback_publisher(
        &self,
        recv: &ActionWireReceiver,
        goal_id: &str,
        qos: PublisherQoS,
    ) -> Result<MessengerPublisher> {
        match &self.adapter {
            #[cfg(feature = "honez")]
            MessengerAdapter::Honez(adapter) => Ok(MessengerPublisher::Honez(
                adapter.declare_action_feedback_publisher(recv, goal_id, qos)?,
            )),
            MessengerAdapter::Mock(adapter) => Ok(MessengerPublisher::Mock(
                adapter.declare_action_feedback_publisher(recv, goal_id, qos)?,
            )),
        }
    }
}

/// Per-topic publisher handle that bypasses the central `Messenger` mutex.
/// Construct via [`Messenger::declare_topic_publisher`] (or
/// [`Messenger::declare_action_feedback_publisher`] for action feedback).
#[derive(Debug)]
pub enum MessengerPublisher {
    #[cfg(feature = "honez")]
    Honez(HonezPublisher),
    Mock(MockPublisher),
}

impl MessengerPublisher {
    pub async fn publish(&self, payload: bytes::Bytes) -> Result<()> {
        self.publish_in_turn(payload, None).await
    }

    /// Publishes a message under `turn`, which a consumer of a contract holds
    /// on the device it emits to.
    pub async fn publish_in_turn(&self, payload: bytes::Bytes, turn: Option<TurnId>) -> Result<()> {
        match self {
            #[cfg(feature = "honez")]
            Self::Honez(p) => p.publish(payload, turn).await,
            Self::Mock(p) => p.publish(payload, turn).await,
        }
    }
}

macro_rules! dispatch {
    ($adapter:expr, $method:ident $(, $arg:expr)*) => {
        match $adapter {
            #[cfg(feature = "honez")]
            MessengerAdapter::Honez(adapter) => adapter.$method($($arg),*).await,
            MessengerAdapter::Mock(adapter) => adapter.$method($($arg),*).await,
        }
    };
}

macro_rules! dispatch_sync {
    ($adapter:expr, $method:ident $(, $arg:expr)*) => {
        match $adapter {
            #[cfg(feature = "honez")]
            MessengerAdapter::Honez(adapter) => adapter.$method($($arg),*),
            MessengerAdapter::Mock(adapter) => adapter.$method($($arg),*),
        }
    };
}

impl MessengerBackend for Messenger {
    async fn start_session(&mut self) -> Result<()> {
        dispatch!(&mut self.adapter, start_session)
    }

    async fn stop_session(&mut self) -> Result<()> {
        dispatch!(&mut self.adapter, stop_session)
    }

    async fn subscribe_topic(
        &self,
        recv: &TopicWireReceiver,
        qos: SubscriberQoS,
        retention: TopicRetention,
        buffer: TopicBuffer,
    ) -> Result<Subscription> {
        dispatch!(&self.adapter, subscribe_topic, recv, qos, retention, buffer)
    }

    async fn publish_topic(
        &mut self,
        sender: &TopicWireSender,
        payload: Payload,
        qos: PublisherQoS,
        is_primary: bool,
    ) -> Result<()> {
        dispatch!(
            &mut self.adapter,
            publish_topic,
            sender,
            payload,
            qos,
            is_primary
        )
    }

    async fn listen_service(&self, recv: &ServiceWireReceiver) -> Result<ServiceQueryable> {
        dispatch!(&self.adapter, listen_service, recv)
    }

    async fn call_service(
        &self,
        sender: &ServiceWireSender,
        payload: Payload,
        kind: ServiceQueryKind,
        timeout: Option<std::time::Duration>,
    ) -> Result<ReplyStream> {
        dispatch!(&self.adapter, call_service, sender, payload, kind, timeout)
    }

    async fn subscribe_action_feedback(
        &self,
        sender: &ActionWireSender,
        goal_id: &str,
        buffer: FeedbackBuffer,
    ) -> Result<Subscription> {
        dispatch!(
            &self.adapter,
            subscribe_action_feedback,
            sender,
            goal_id,
            buffer
        )
    }

    async fn declare_action_liveliness(
        &self,
        recv: &ActionWireReceiver,
    ) -> Result<LivelinessToken> {
        dispatch!(&self.adapter, declare_action_liveliness, recv)
    }

    async fn watch_action_producer(&self, sender: &ActionWireSender) -> Result<LivelinessWatch> {
        dispatch!(&self.adapter, watch_action_producer, sender)
    }

    async fn probe_action_producer(
        &self,
        sender: &ActionWireSender,
        timeout: std::time::Duration,
    ) -> Result<LivelinessProbe> {
        dispatch!(&self.adapter, probe_action_producer, sender, timeout)
    }

    async fn declare_client_presence(&self, client: &ClientPresence) -> Result<LivelinessToken> {
        dispatch!(&self.adapter, declare_client_presence, client)
    }

    async fn watch_client_presence(&self, client: &ClientPresence) -> Result<LivelinessWatch> {
        dispatch!(&self.adapter, watch_client_presence, client)
    }

    async fn probe_client_presence(
        &self,
        client: &ClientPresence,
        timeout: std::time::Duration,
    ) -> Result<LivelinessProbe> {
        dispatch!(&self.adapter, probe_client_presence, client, timeout)
    }

    async fn declare_core_node_presence(
        &self,
        core_node: &Segment,
        instance_id: &Segment,
    ) -> Result<LivelinessToken> {
        dispatch!(
            &self.adapter,
            declare_core_node_presence,
            core_node,
            instance_id
        )
    }

    async fn watch_core_node_presence(
        &self,
        core_node: Option<&Segment>,
    ) -> Result<LivelinessWatch<CoreNodePresence>> {
        dispatch!(&self.adapter, watch_core_node_presence, core_node)
    }

    async fn list_core_node_presence(
        &self,
        scope: PresenceScope<'_>,
        core_node: Option<&Segment>,
        timeout: std::time::Duration,
    ) -> Result<CoreNodePresenceList> {
        dispatch!(
            &self.adapter,
            list_core_node_presence,
            scope,
            core_node,
            timeout
        )
    }

    async fn start_router(&mut self) -> Result<()> {
        dispatch!(&mut self.adapter, start_router)
    }

    async fn stop_router(&mut self) -> Result<()> {
        dispatch!(&mut self.adapter, stop_router)
    }

    fn get_host(&self) -> SocketAddr {
        dispatch_sync!(&self.adapter, get_host)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CoreNodePresence, CoreNodePresenceList, HonezWireFormat, Payload, PresenceScope,
        ServiceReply, ServiceReplyAttachment, SubscriberBufferSizes, SubscriberQoS, TopicMessage,
    };
    use crate::error::Error;
    use crate::wire::ServiceReplyKind;
    #[cfg(feature = "honez")]
    use honez::bytes::ZBytes;
    use std::assert_matches;
    use std::borrow::Cow;

    /// A buffer large enough that a copy would land at a different address:
    /// small allocations can be recycled onto the same block, which would make
    /// the pointer comparisons below pass for the wrong reason.
    const WIRE_BUFFER_LEN: usize = 64 * 1024;

    /// Pointer identity is the only way to see a copy from outside `Payload`;
    /// a value comparison passes either way. `as_ptr` on the `Cow` reads
    /// through its `Deref`, so a `Cow::Owned` would report the copy's address.
    fn buffer_address(payload: &Payload) -> *const u8 {
        payload.as_bytes().as_ptr()
    }

    /// The receive path builds a `Payload` over a buffer the transport already
    /// owns, so reading it must borrow rather than copy, and cloning it must be
    /// a refcount bump. Every subscription and service handler depends on this.
    #[test]
    fn reading_and_cloning_an_in_process_payload_never_copies_the_buffer() {
        let source = bytes::Bytes::from(vec![7u8; WIRE_BUFFER_LEN]);
        let wire_address = source.as_ptr();
        let payload = Payload::from_bytes(source);

        assert_matches!(payload.as_bytes(), Cow::Borrowed(_));
        assert_eq!(buffer_address(&payload), wire_address);
        assert_eq!(buffer_address(&payload), wire_address);
        // On this arm the owned accessor clones the `Bytes` handle, so it is a
        // refcount bump too. That is why the mock adapter hides the cost the
        // honez arm pays, which
        // `reading_a_honez_payload_borrows_the_wire_buffer_but_owning_it_copies`
        // pins.
        assert_eq!(payload.to_bytes().as_ptr(), wire_address);
    }

    /// The deployed arm. `as_bytes` borrows the honez buffer while `to_bytes`
    /// cannot, so it allocates and memcpys the whole payload. This asymmetry is
    /// why receive paths read through `as_bytes`.
    #[cfg(feature = "honez")]
    #[test]
    fn reading_a_honez_payload_borrows_the_wire_buffer_but_owning_it_copies() {
        let payload = Payload::from_zbytes(ZBytes::from(vec![9u8; WIRE_BUFFER_LEN]));
        let wire_address = buffer_address(&payload);

        assert_matches!(payload.as_bytes(), Cow::Borrowed(_));
        assert_eq!(buffer_address(&payload), wire_address);
        assert_ne!(payload.to_bytes().as_ptr(), wire_address);
        assert_eq!(payload.to_bytes().as_ref(), payload.as_bytes().as_ref());
    }

    /// `into_bytes` cannot take over the buffer honez holds either, so owning
    /// a honez payload copies it, like `to_bytes`.
    #[cfg(feature = "honez")]
    #[test]
    fn owning_a_honez_payload_copies_the_wire_buffer() {
        let payload = Payload::from_zbytes(ZBytes::from(vec![9u8; WIRE_BUFFER_LEN]));
        let wire_address = buffer_address(&payload);

        let owned = payload.clone().into_bytes();
        assert_ne!(owned.as_ptr(), wire_address);
        assert_eq!(owned.as_ref(), payload.as_bytes().as_ref());
    }

    /// A payload that arrives in several honez slices has no contiguous buffer
    /// to borrow: reading it gathers the slices in order, and both owned
    /// accessors return the gathered bytes.
    #[cfg(feature = "honez")]
    #[test]
    fn a_multi_slice_honez_payload_reads_and_owns_its_slices_in_order() {
        let mut writer = ZBytes::writer();
        writer.append(ZBytes::from(vec![1u8, 2]));
        writer.append(ZBytes::from(vec![3u8]));
        let payload = Payload::from_zbytes(writer.finish());

        assert_matches!(payload.as_bytes(), Cow::Owned(_));
        assert_eq!(payload.to_bytes().as_ref(), [1u8, 2, 3]);
        assert_eq!(payload.into_bytes().as_ref(), [1u8, 2, 3]);
    }

    /// Envelope clones ride the payload's refcount. Bindings that outlive the
    /// receive call clone the whole message rather than copy the body out.
    #[test]
    fn cloning_a_topic_message_does_not_copy_the_payload() {
        let source = bytes::Bytes::from(vec![5u8; WIRE_BUFFER_LEN]);
        let wire_address = source.as_ptr();
        let message = TopicMessage::from_parts(
            "core_node".to_string(),
            "instance".to_string(),
            Payload::from_bytes(source),
        );

        let cloned = message;
        assert_eq!(buffer_address(cloned.payload()), wire_address);
    }

    /// A session built without explicit sizes gets 128 for `Standard` and 1024
    /// for `HighThroughput`.
    #[test]
    fn default_buffer_sizes_are_128_and_1024() {
        let sizes = SubscriberBufferSizes::default();
        assert_eq!(sizes.size_for(SubscriberQoS::Standard), 128);
        assert_eq!(sizes.size_for(SubscriberQoS::HighThroughput), 1024);
    }

    #[test]
    fn custom_buffer_sizes_map_per_qos() {
        let sizes = SubscriberBufferSizes {
            standard: 64,
            high_throughput: 4096,
        };
        assert_eq!(sizes.size_for(SubscriberQoS::Standard), 64);
        assert_eq!(sizes.size_for(SubscriberQoS::HighThroughput), 4096);
    }

    #[test]
    fn subscriber_buffer_config_maps_each_qos_capacity() {
        let sizes = SubscriberBufferSizes::from(config::peppy_config::SubscriberBufferConfig {
            standard_buffer_size: 17,
            high_throughput_buffer_size: 2049,
        });
        assert_eq!(sizes.size_for(SubscriberQoS::Standard), 17);
        assert_eq!(sizes.size_for(SubscriberQoS::HighThroughput), 2049);
    }

    #[test]
    fn payload_from_bytes_exposes_len_emptiness_and_views() {
        let payload = Payload::from_bytes(bytes::Bytes::from_static(b"frame"));
        assert_eq!(payload.len(), 5);
        assert!(!payload.is_empty());
        assert_eq!(payload.as_bytes().as_ref(), b"frame");
        assert_eq!(payload.to_bytes(), bytes::Bytes::from_static(b"frame"));
        // into_bytes is zero-copy for the Bytes-backed payload but still yields
        // the same contents.
        assert_eq!(payload.into_bytes(), bytes::Bytes::from_static(b"frame"));

        let empty = Payload::from_bytes(bytes::Bytes::new());
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
    }

    #[test]
    fn payload_equality_with_raw_bytes_is_symmetric() {
        let raw = bytes::Bytes::from_static(b"ping");
        let payload = Payload::from_bytes(raw.clone());
        assert_eq!(payload, raw);
        assert_eq!(raw, payload);
        assert_ne!(payload, bytes::Bytes::from_static(b"pong"));
    }

    #[test]
    fn topic_message_from_parts_sets_identity_and_leaves_wire_fields_empty() {
        // The non-keyexpr service path: caller identity comes straight from the
        // queryable selector, so key_expr and link_id are intentionally empty
        // and no keyexpr parsing happens.
        let message = TopicMessage::from_parts(
            "caller_core".to_string(),
            "caller_inst".to_string(),
            bytes::Bytes::from_static(b"body"),
        );
        assert_eq!(message.core_node(), "caller_core");
        assert_eq!(message.instance_id(), "caller_inst");
        assert_eq!(message.key_expr(), "");
        assert_eq!(message.link_id(), "");
        assert_eq!(message.payload().as_bytes().as_ref(), b"body");
    }

    #[test]
    fn service_reply_exposes_kind_and_borrows_then_consumes_its_message() {
        let message = TopicMessage::from_parts(
            "responder_core".to_string(),
            "responder_inst".to_string(),
            bytes::Bytes::from_static(b"pong"),
        );
        let attachment = ServiceReplyAttachment {
            kind: ServiceReplyKind::Response,
            proof: None,
        };
        let reply = ServiceReply::received(message, attachment, None);
        assert_eq!(reply.kind(), ServiceReplyKind::Response);
        // message() borrows without consuming...
        assert_eq!(reply.message().core_node(), "responder_core");
        // ...then into_message() hands ownership to the caller.
        let consumed = reply.into_message();
        assert_eq!(consumed.payload().as_bytes().as_ref(), b"pong");
    }

    #[tokio::test]
    async fn core_node_presence_list_skips_malformed_entries() {
        let (tx, rx) = flume::unbounded();
        tx.send(Ok(CoreNodePresence::new("daemon_a", "generation_1")))
            .expect("first presence should send");
        tx.send(
            HonezWireFormat::parse_core_node_presence(PresenceScope::Session, "malformed")
                .map_err(Error::from),
        )
        .expect("malformed presence should send");
        tx.send(Ok(CoreNodePresence::new("daemon_b", "generation_2")))
            .expect("second presence should send");
        drop(tx);

        let presences = CoreNodePresenceList::new(rx)
            .collect()
            .await
            .expect("malformed entries should not fail collection");
        assert_eq!(
            presences,
            vec![
                CoreNodePresence::new("daemon_a", "generation_1"),
                CoreNodePresence::new("daemon_b", "generation_2"),
            ]
        );
    }

    /// A router may deliver the same liveliness token through more than one
    /// matching route. Presence is a set of logical tokens, so callers must not
    /// mistake duplicate transport replies for simultaneous daemon claims.
    #[tokio::test]
    async fn core_node_presence_list_deduplicates_logical_tokens() {
        let (tx, rx) = flume::unbounded();
        let candidate = CoreNodePresence::new("daemon_a", ".claim.generation_1");
        tx.send(Ok(candidate.clone()))
            .expect("first route should send");
        tx.send(Ok(candidate.clone()))
            .expect("duplicate route should send");
        drop(tx);

        let presences = CoreNodePresenceList::new(rx)
            .collect()
            .await
            .expect("presence collection should succeed");
        assert_eq!(presences, vec![candidate]);
    }

    mod service_query_lifetime {
        use crate::types::{LATE_REPLY_GRACE, NO_TIMEOUT_SENTINEL, service_query_lifetime};
        use std::time::Duration;

        #[test]
        fn outlives_the_callers_deadline_by_the_grace() {
            let deadline = Duration::from_secs(3);
            assert_eq!(
                service_query_lifetime(Some(deadline)),
                deadline + LATE_REPLY_GRACE
            );
        }

        #[test]
        fn saturates_for_a_deadline_near_the_maximum() {
            assert_eq!(service_query_lifetime(Some(Duration::MAX)), Duration::MAX);
        }

        #[test]
        fn is_the_sentinel_when_the_caller_waits_indefinitely() {
            assert_eq!(service_query_lifetime(None), NO_TIMEOUT_SENTINEL);
        }
    }
}
