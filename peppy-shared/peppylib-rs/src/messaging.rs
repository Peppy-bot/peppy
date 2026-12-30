#[cfg(test)]
mod deadline_tests;
#[cfg(all(test, feature = "honez"))]
mod tests;

mod actions;
mod bound_set;
mod call_check;
mod discovery;
mod lifetime;
mod non_empty;
mod presence;
mod services;
mod topics;

// `unwrap_result_outcome` / `unwrap_goal_ack` are intentionally not
// re-exported: unlike their public siblings (`wrap_result_outcome` /
// `wrap_goal_accepted` / `wrap_goal_refused` / `encode_cancel_ack`, which the
// integration tests use to assert the wire codec), they are only used inside
// `actions` and its unit tests, so they stay `pub(crate)`.
pub use actions::{
    ActionCreation, ActionFeedbackPublisher, ActionFeedbackPublisherFactory, ActionGoalHandle,
    ActionGoalReply, ActionMessenger, ActionResultReply, CancelCause, CancelLink, CancelOnDrop,
    CancelState, ConcurrentAction, DEFAULT_FEEDBACK_BOUND, DeclaredFeedback, EmptyPayloadError,
    GoalAnswer, GoalContext, GoalOutcome, NonEmptyPayload, PendingGoal, ResultStatus, SenderGrace,
    decode_cancel_ack, encode_cancel_ack, generate_goal_id, unwrap_goal_payload,
    wrap_goal_accepted, wrap_goal_payload, wrap_goal_refused, wrap_goal_request,
    wrap_result_outcome,
};
pub use bound_set::{BoundSetState, NonEmptyMembers, NonEmptyProducers};
pub use call_check::{CallCheck, CallerKind, ReceivedCall, VerifiedCaller};
pub(crate) use lifetime::Lifetime;
pub use non_empty::NonEmpty;
pub use presence::CoreNodePresenceMessenger;
pub use services::{
    ServiceAnswer, ServiceEndpoint, ServiceMessenger, ServiceRequestContext, ServiceResponder,
    ServiceTarget,
};
pub use topics::{Subscription, TopicMessenger, TopicPublisher};

// Fully-qualified producer address, re-exported from the config model: the
// wire addresses a producer by the `(core_node, instance_id)` pair. Every
// consumer dep slot is bound to an ordered producer set sized by its declared
// cardinality: the launcher validator stamps the plan's set, and the daemon
// replaces a set slot's whole set over `binding_update` as a join grows it or
// a removal shrinks it. Wire operations stay per-producer: a bound-set topic
// subscription opens one pinned subscription per member, and poll / send_goal
// take the single selected member.
pub use config::runtime::{BoundMember, CopyTag, EndpointRef, ProducerRef};

// Curated pmi re-exports. peppylib is a thin layer over PMI, so these types are
// the shared vocabulary of its public messaging API rather than hidden
// implementation details (every consumer also depends on pmi directly).
// `SenderTarget` / `SenderTargetError` appear in nearly every messaging
// signature and are emitted by the code generator. `ContractIdentifier` /
// `NodeIdentifier` / `ActionWireSender` / `LivelinessToken` are surfaced
// for the Python bindings, which cache an `ActionWireSender` to drive
// cancel / result calls without re-locking and name `LivelinessToken` as
// the type of the public `ActionCreation::liveliness_token` field. The other
// wire structs (TopicWire*, ServiceWire*, ActionWireReceiver) are internal to
// peppylib's own messaging implementation; each submodule imports them directly
// from `pmi::`.
pub use pmi::{
    ActionWireSender, ClientPresence, ContractIdentifier, CoreNodePresence, Failure, FeedbackBound,
    FeedbackBuffer, LivelinessEvent, LivelinessToken, LivelinessWatch, NodeIdentifier,
    ResponseEvidence, SenderTarget, SenderTargetError, ServedTarget, TopicBuffer,
};
// The name of a failure kind, which a [`Failure`] holds. Generated code
// builds it from the kinds its member declares, and a generated crate
// depends on peppylib alone.
pub use config::failure_kind::FailureKindName;

use crate::error::{Error, Result};
use crate::types::{Message, Payload};
use config::node::{QoSProfile, TopicRetention};
use pmi::{
    ActionWireReceiver, CallSigner, CallSigning, HonezAdapter, HonezNetProtocol, Messenger,
    MessengerAdapter, MessengerBackend, MessengerPublisher, Namespace, PresenceScope, PublisherQoS,
    ReplyStream, Segment, ServiceQueryKind, ServiceReply, ServiceReplyKind, ServiceWireReceiver,
    ServiceWireSender, Subscription as PmiSubscription, TopicWireReceiver, TopicWireSender,
};
use sha2::{Digest, Sha256};
use std::fmt;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::{
    sync::Mutex,
    time::{Duration, Instant, sleep, timeout_at},
};

// services
pub const NODE_HEALTH_SERVICE: &str = "node_health";
pub const NODE_READY_SERVICE: &str = "node_ready";
/// Framework service a node exposes when its manifest declares
/// `execution.endpoints`: the daemon reads the sockets the node bound during
/// setup, one per declared label, and turns them into the URLs it reports.
/// Registered post-setup next to `node_health`, once the set is sealed.
pub const NODE_ENDPOINTS_SERVICE: &str = "node_endpoints";
pub const SHUTDOWN_SERVICE: &str = "shutdown";
/// Framework service every node exposes: the daemon delivers absolute
/// producer-binding state (a consumer slot's whole producer set) over it.
/// Registered pre-setup: a node may block in its `setup_fn` forever, and
/// binding delivery must not depend on user code. Triggers no user code.
pub const BINDING_UPDATE_SERVICE: &str = "binding_update";

/// Timeout for a single reachability probe sent by `is_reachable`.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// Budget for the wildcard discover-then-pin step of core-node infra calls
/// (capped by the caller's own timeout). Larger than [`PROBE_TIMEOUT`]
/// because a freshly-connected peer learns producers' queryables via gossip,
/// which is not instantaneous: `poll_service` re-issues the discovery probe
/// of `discover_producer` within this budget, so a discovery-scoped `poll`
/// waits for discovery to settle instead of failing the moment it runs
/// ahead of it.
pub(crate) const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub struct MessengerHandle {
    messenger: Arc<Mutex<Messenger>>,
    client_presence: Arc<ClientPresenceTokens>,
    /// Signs each user request that this handle sends to a daemon, and each
    /// response that an endpoint of this handle gives to a call that carries a
    /// machine proof.
    call_signer: Option<Arc<CallSigner>>,
    /// Verifies the sender of each call that an endpoint of this handle
    /// receives, before its handler reads it.
    call_check: Option<Arc<dyn CallCheck>>,
}

impl fmt::Debug for MessengerHandle {
    /// Shows whether the handle signs and checks calls: the signer holds a
    /// key, and the check is a trait object, which has no text.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MessengerHandle")
            .field("signs_calls", &self.call_signer.is_some())
            .field("checks_calls", &self.call_check.is_some())
            .finish_non_exhaustive()
    }
}

/// The liveliness tokens of the identities a handle sends goals as, one per
/// `(core_node, instance_id)`, declared at the first goal the handle sends
/// as that identity. The provider of each goal watches the token of its
/// sender and cancels the goals of a sender that is gone. `generation` is
/// unique to the handle, and each goal carries it, so a process that starts
/// again under the same identity never hides the end of the previous one.
struct ClientPresenceTokens {
    generation: Segment,
    tokens: Mutex<std::collections::HashMap<(Segment, Segment), LivelinessToken>>,
}

impl ClientPresenceTokens {
    fn new() -> Self {
        let generation = Segment::try_from(generate_short_id("client_presence"))
            .expect("a hex id is a valid wire segment");
        Self {
            generation,
            tokens: Mutex::new(std::collections::HashMap::new()),
        }
    }
}

/// 16 hex chars (64 bits) of correlation entropy, salted with `domain` so
/// IDs from different namespaces (request, goal, ...) cannot collide on a
/// timestamp + `thread_id` tie. A process-wide counter is folded in to keep
/// IDs unique even when two calls land on the same thread within a single
/// clock tick.
pub(crate) fn generate_short_id(domain: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or_default(|d| d.as_nanos());
    let thread_id = std::thread::current().id();
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);

    let mut hasher = Sha256::new();
    hasher.update(domain.as_bytes());
    hasher.update(timestamp.to_le_bytes());
    hasher.update(format!("{thread_id:?}").as_bytes());
    hasher.update(counter.to_le_bytes());
    let result = hasher.finalize();

    use std::fmt::Write;
    let mut hex = String::with_capacity(16);
    for b in result.iter().take(8) {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// Transport for a [`MessengerConnect`]: plaintext TCP (`tcp/`, the default) or
/// TLS (`tls/`), the latter validated against a [`pmi::TlsConfig`].
#[derive(Debug)]
enum Transport {
    Tcp,
    Tls(pmi::TlsConfig),
}

/// Discovery parameters pulled from a node's
/// [`DiscoveryConfig`](config::runtime::DiscoveryConfig) by
/// [`SessionScope::Discovery`]: the gossip seed list, the gossip toggle, and
/// subscriber buffer sizing. The workspace namespace travels on
/// [`MessengerConnect`] itself, not here.
#[derive(Debug)]
struct DiscoveryParams {
    seed_peers: Vec<String>,
    gossip: bool,
    buffer_sizes: pmi::SubscriberBufferSizes,
}

/// How a [`MessengerConnect`] session attaches to the messaging fabric at
/// `host:port`. Selected by [`MessengerConnect::scope`]; the default is
/// [`SessionKind::GossipPeer`].
#[derive(Debug)]
enum SessionKind {
    /// Gossip peer: binds a wildcard listener and forms direct links with
    /// peers discovered via gossip seeded by `host:port`.
    GossipPeer,
    /// Pure client: no listener and no peer discovery; every message relays
    /// through the router at `host:port`.
    Client,
    /// Peer or client per a node's
    /// [`DiscoveryConfig`](config::runtime::DiscoveryConfig) gossip toggle,
    /// with its seed list and subscriber buffer sizing applied.
    Discovery(DiscoveryParams),
}

/// How a [`MessengerConnect`] session resolves its workspace namespace, and
/// which `SessionKind` it opens. Passed to [`MessengerConnect::scope`]. The
/// two cases are mutually exclusive *by construction*: a session is either
/// pinned to an explicit namespace or driven by a node's discovery config,
/// never both.
#[derive(Debug)]
pub enum SessionScope<'a> {
    /// Open a pure client session under an explicit workspace namespace
    /// instead of the `local` default: no listener, no gossip
    /// discovery, every request relayed through the router it dialed. Used by
    /// a CLI control session so it reaches the daemon/node services under the
    /// same namespace the daemon runs, and so a one-shot (non-reconnecting)
    /// connect fails promptly when that router is down instead of timing out
    /// per request.
    Namespace(Namespace),
    /// Apply the node's [`DiscoveryConfig`](config::runtime::DiscoveryConfig): an
    /// explicit gossip seed list (falling back to `host:port`), the gossip
    /// toggle, subscriber buffer sizing, and the workspace namespace stamped
    /// by the daemon in `cfg.namespace`. Used by the node
    /// runtime so peers form direct links per the daemon-supplied discovery
    /// settings and stay routing-isolated under the daemon's namespace.
    Discovery(&'a config::runtime::DiscoveryConfig),
}

/// Fluent builder for opening a [`MessengerHandle`] session, returned by
/// [`MessengerHandle::connect`]. Await it directly (it implements
/// [`IntoFuture`]) to perform the connect. Every
/// builder method is infallible; the only failure point is the awaited connect,
/// which yields `Result<MessengerHandle>`.
#[derive(Debug)]
pub struct MessengerConnect {
    host: String,
    port: u16,
    reconnect: bool,
    namespace: Namespace,
    transport: Transport,
    kind: SessionKind,
    drop_wait: pmi::DropWait,
}

impl MessengerConnect {
    /// Opt into a *reconnecting* session: if the router is restarted under it
    /// (e.g. the daemon's watchdog respawning honezd), the session re-establishes
    /// and re-declares its subscriptions/queryables instead of going dead. Used
    /// by long-lived node processes; short-lived / CLI connections leave it off
    /// so a dead daemon fails fast rather than blocking on connection retries.
    #[must_use]
    pub fn reconnecting(mut self) -> Self {
        self.reconnect = true;
        self
    }

    /// Dial the router over TLS (`tls/`), validating its certificate against the
    /// trust configured in `tls`, instead of the plaintext `tcp/` default. Used
    /// by an out-of-band prober that connects to a router's `tls/` listener.
    #[must_use]
    pub fn tls(mut self, tls: pmi::TlsConfig) -> Self {
        self.transport = Transport::Tls(tls);
        self
    }

    /// Set how long each link of the session holds a message of a QoS profile
    /// that drops (`sensor_data` and `standard`) before it drops the message.
    /// Left unset, the session has [`pmi::DropWait::Deployed`], 1 ms. A test
    /// harness opens each session of its mesh with
    /// [`pmi::DropWait::Harness`], 1 s: on a host with no free core, a link
    /// then drops a message only when it gets no room for that whole second.
    #[must_use]
    pub fn drop_wait(mut self, drop_wait: pmi::DropWait) -> Self {
        self.drop_wait = drop_wait;
        self
    }

    /// Set how the session resolves its workspace namespace, and which
    /// `SessionKind` it opens. The two cases, an explicit
    /// [`Namespace`](SessionScope::Namespace) or a node's
    /// [`DiscoveryConfig`](SessionScope::Discovery), are mutually exclusive by
    /// construction, so a session can never request both at once. Left unset, the
    /// session opens under the `local` default namespace as a gossip peer.
    #[must_use]
    pub fn scope(mut self, scope: SessionScope<'_>) -> Self {
        match scope {
            SessionScope::Namespace(ns) => {
                // A namespace-scoped control session relays every request
                // through the router it dialed, so it opens as a pure client:
                // no listener, no discovery. Overwriting the kind also drops
                // any params a prior `scope(Discovery(..))` call may have set,
                // keeping the two modes mutually exclusive across chained
                // calls.
                self.namespace = ns;
                self.kind = SessionKind::Client;
            }
            SessionScope::Discovery(cfg) => {
                // A stamped namespace is already validated by runtime-config
                // parsing. Absence is legitimate standalone operation and
                // resolves to `local`.
                self.namespace = cfg.namespace.clone().unwrap_or_else(Namespace::local);
                self.kind = SessionKind::Discovery(DiscoveryParams {
                    seed_peers: cfg.seed_peers.clone(),
                    gossip: cfg.gossip,
                    buffer_sizes: pmi::SubscriberBufferSizes::from(cfg),
                });
            }
        }
        self
    }
}

impl IntoFuture for MessengerConnect {
    type Output = Result<MessengerHandle>;
    type IntoFuture = std::pin::Pin<Box<dyn Future<Output = Result<MessengerHandle>> + Send>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let adapter = match (self.transport, self.kind) {
                (Transport::Tcp, SessionKind::GossipPeer) => {
                    HonezAdapter::connect_to(HonezNetProtocol::Tcp, &self.host, self.port)?
                }
                // Empty seeds fall back to `host:port`; `gossip = false`
                // selects client mode, so no listener is bound.
                (Transport::Tcp, SessionKind::Client) => HonezAdapter::connect_to_with_discovery(
                    HonezNetProtocol::Tcp,
                    &self.host,
                    self.port,
                    Vec::new(),
                    false,
                    pmi::SubscriberBufferSizes::default(),
                    None,
                )?,
                // TLS sessions are always client mode, whichever kind the
                // builder holds.
                (Transport::Tls(tls), SessionKind::GossipPeer | SessionKind::Client) => {
                    HonezAdapter::connect_to_tls(&self.host, self.port, tls)?
                }
                (Transport::Tcp, SessionKind::Discovery(d)) => {
                    HonezAdapter::connect_to_with_discovery(
                        HonezNetProtocol::Tcp,
                        &self.host,
                        self.port,
                        d.seed_peers,
                        d.gossip,
                        d.buffer_sizes,
                        None,
                    )?
                }
                (Transport::Tls(_), SessionKind::Discovery(_)) => {
                    return Err(Error::ConfigurationError(
                        "TLS transport with discovery is not supported".into(),
                    ));
                }
            };
            let adapter = if self.reconnect {
                adapter.with_session_reconnect()
            } else {
                adapter
            };
            let adapter = adapter
                .with_namespace(Some(self.namespace))
                .with_drop_wait(self.drop_wait);
            let messenger = MessengerHandle::new_session(adapter).await?;
            Ok(MessengerHandle::from_shared(Arc::new(Mutex::new(
                messenger,
            ))))
        })
    }
}

/// Waits for a service await until the caller's absolute deadline.
///
/// The deadline bounds the wait, never the outcome: a future that is ready
/// when polled completes even when the caller's task resumes after the
/// deadline, so a reply the producer already sent is never discarded for the
/// caller's own scheduling latency. `None` when the deadline passes with the
/// future still pending, which drops it.
async fn within_service_deadline<F: Future>(
    deadline: Option<Instant>,
    future: F,
) -> Option<F::Output> {
    match deadline {
        Some(deadline) => timeout_at(deadline, future).await.ok(),
        None => Some(future.await),
    }
}

/// Whether the caller's deadline has passed, so no query may be issued for it
/// any more.
fn service_deadline_passed(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

/// The call never reached the producer of `sender`'s service.
fn service_unreachable(sender: &ServiceWireSender) -> Error {
    Error::ServiceUnreachable {
        instance_id: sender.target_instance_id().map(str::to_string),
        service_name: sender.to_service_name().to_string(),
    }
}

/// The producer of `sender`'s service acknowledged the call but sent no
/// terminal reply in time.
fn service_timed_out(sender: &ServiceWireSender) -> Error {
    Error::ServiceTimeout {
        instance_id: sender.target_instance_id().map(str::to_string),
        service_name: sender.to_service_name().to_string(),
    }
}

/// How one service query attempt ends when it ends without an error.
enum QueryAttempt {
    /// The first `Response` or `Failure` reply of the attempt.
    Terminal(ServiceReply),
    /// The query finalized with no reply and no `Ack` before it, so the
    /// target was never reached and the caller may issue the query again.
    NotReached,
}

/// Receives the replies of one query attempt up to its first terminal reply,
/// skipping the `Ack` that the producer sends before its handler runs. An
/// `Ack` proves the target was reached, so after one a deadline expiry or a
/// closed stream is a `ServiceTimeout`; before one a deadline expiry is
/// `ServiceUnreachable`.
async fn receive_terminal_reply(
    replies: &mut ReplyStream,
    deadline: Option<Instant>,
    sender: &ServiceWireSender,
) -> Result<QueryAttempt> {
    let mut received_ack = false;
    loop {
        let received = within_service_deadline(deadline, replies.rx.recv())
            .await
            .ok_or_else(|| {
                if received_ack {
                    service_timed_out(sender)
                } else {
                    service_unreachable(sender)
                }
            })?;

        // `None`: the query finalized with no reply.
        let Some(reply) = received else {
            if received_ack {
                return Err(service_timed_out(sender));
            }
            return Ok(QueryAttempt::NotReached);
        };
        match reply.kind() {
            ServiceReplyKind::Ack => {
                received_ack = true;
                tracing::trace!(
                    service_name = %sender.to_service_name(),
                    target_instance_id = ?sender.target_instance_id(),
                    "service request acknowledged"
                );
            }
            ServiceReplyKind::Response | ServiceReplyKind::Failure => {
                return Ok(QueryAttempt::Terminal(reply));
            }
        }
    }
}

impl MessengerHandle {
    /// Build a handle from an already-shared `pmi::Messenger`. This is the
    /// escape hatch for consumers that construct and own the messenger
    /// themselves (peppy and core-node-internal both do); the [`connect`](Self::connect)
    /// builder is the normal path for opening a fresh session.
    pub fn from_shared(messenger: Arc<Mutex<Messenger>>) -> Self {
        Self {
            messenger,
            client_presence: Arc::new(ClientPresenceTokens::new()),
            call_signer: None,
            call_check: None,
        }
    }

    /// This handle, signing with `signer` each user request that it sends to
    /// a daemon: a raw service or action of a daemon, or a member of a daemon
    /// interface. The daemon refuses such a call without a signature. The
    /// endpoints of this handle sign their response to each call that carries
    /// a machine proof, which is how a daemon proves itself to its caller.
    #[must_use]
    pub fn signing_calls_with(mut self, signer: CallSigner) -> Self {
        self.call_signer = Some(Arc::new(signer));
        self
    }

    /// This handle, running `check` on each call that an endpoint of the
    /// handle receives, before its handler reads it. A daemon gives its
    /// session the check of its senders.
    #[must_use]
    pub fn checking_calls_with(mut self, check: Arc<dyn CallCheck>) -> Self {
        self.call_check = Some(check);
        self
    }

    /// `sender`, signed by this handle, when the call is a user request to a
    /// daemon and the handle has a signer.
    fn signed_for_daemon(
        &self,
        sender: &ServiceWireSender,
        kind: ServiceQueryKind,
    ) -> Option<ServiceWireSender> {
        let signer = self.call_signer.as_ref()?;
        if kind != ServiceQueryKind::UserRequest {
            return None;
        }
        let receiver = call_check::daemon_receiver(sender)?;
        Some(
            sender
                .clone()
                .signed(CallSigning::new(Arc::clone(signer), receiver)),
        )
    }

    /// The presence of this handle as the sender `(core_node, instance_id)`:
    /// declares its liveliness token at the first call for that identity,
    /// and holds it for the life of the handle and its clones. A goal is
    /// sent only after this returns, so its provider can find the token.
    pub(crate) async fn client_presence(
        &self,
        core_node: &str,
        instance_id: &str,
    ) -> Result<ClientPresence> {
        let client = ClientPresence {
            core_node: core_node
                .parse::<Segment>()
                .map_err(SenderTargetError::from)?,
            instance_id: instance_id
                .parse::<Segment>()
                .map_err(SenderTargetError::from)?,
            generation: self.client_presence.generation.clone(),
        };
        let identity = (client.core_node.clone(), client.instance_id.clone());
        let mut tokens = self.client_presence.tokens.lock().await;
        if let std::collections::hash_map::Entry::Vacant(entry) = tokens.entry(identity) {
            let token = {
                let messenger = self.messenger.lock().await;
                messenger.declare_client_presence(&client).await?
            };
            entry.insert(token);
        }
        Ok(client)
    }

    pub(crate) async fn watch_client_presence(
        &self,
        client: &ClientPresence,
    ) -> Result<LivelinessWatch> {
        let messenger = self.messenger.lock().await;
        messenger
            .watch_client_presence(client)
            .await
            .map_err(Error::PeppyMessagingInterface)
    }

    /// One-shot probe of a sender's liveliness token. The central messenger
    /// lock is held only for query issuance.
    pub(crate) async fn probe_client_presence(
        &self,
        client: &ClientPresence,
        timeout: Duration,
    ) -> Result<bool> {
        let probe = {
            let messenger = self.messenger.lock().await;
            messenger.probe_client_presence(client, timeout).await?
        };
        Ok(probe.resolve().await)
    }

    /// How long each link of the session of this handle holds a message of a
    /// QoS profile that drops before it drops the message: the wait the open
    /// session opened with. `None` while no session is open, and for a
    /// session with no transport, which drops no message for a full link.
    pub async fn drop_wait(&self) -> Option<pmi::DropWait> {
        let messenger = self.messenger.lock().await;
        match &messenger.adapter {
            #[cfg(feature = "honez")]
            MessengerAdapter::Honez(adapter) => adapter.drop_wait(),
            _ => None,
        }
    }

    /// What the session of this handle measures of the topics it publishes
    /// and subscribes to. Locks the messenger once to take the handle, which
    /// then reads the measurements at any time without it.
    pub async fn topic_meters(&self) -> pmi::TopicMeters {
        self.messenger.lock().await.topic_meters()
    }

    /// Pre-bind a per-topic publisher. Locks the messenger once at
    /// declaration to extract the per-adapter handle, then never again: the
    /// returned [`pmi::MessengerPublisher`] holds its own state (an
    /// `Arc<honez::Session>` clone or `Arc<Mutex<HashMap>>` clones for the
    /// mock) and `publish` skips the central messenger mutex.
    pub(crate) async fn declare_topic_publisher(
        &self,
        sender: &TopicWireSender,
        qos: PublisherQoS,
        retention: TopicRetention,
    ) -> Result<MessengerPublisher> {
        let messenger = self.messenger.lock().await;
        messenger
            .declare_topic_publisher(sender, qos, retention)
            .map_err(Error::PeppyMessagingInterface)
    }

    /// Forgets what the session declared on `topic`, whose endpoint ended.
    async fn forget_topic(&self, topic: &TopicWireSender) {
        self.messenger.lock().await.forget_topic(topic);
    }

    /// Pre-bind a per-goal action-feedback publisher.
    pub(crate) async fn declare_action_feedback_publisher(
        &self,
        recv: &ActionWireReceiver,
        goal_id: &str,
        qos: PublisherQoS,
    ) -> Result<MessengerPublisher> {
        let messenger = self.messenger.lock().await;
        messenger
            .declare_action_feedback_publisher(recv, goal_id, qos)
            .map_err(Error::PeppyMessagingInterface)
    }

    pub async fn messaging_port(&self) -> u16 {
        let messenger = self.messenger.lock().await;
        messenger.get_host().port()
    }

    pub async fn messaging_endpoint(&self) -> Option<(String, u16)> {
        let messenger = self.messenger.lock().await;
        match &messenger.adapter {
            #[cfg(feature = "honez")]
            MessengerAdapter::Honez(adapter) => {
                let (host, port) = adapter.client_endpoint();
                (!host.is_empty() && port != 0).then(|| (host.to_string(), port))
            }
            _ => None,
        }
    }

    /// One entry point for opening a session to a router at `host:port`.
    ///
    /// Returns a [`MessengerConnect`] builder, awaited directly to perform the
    /// connect. Defaults: plaintext TCP peer (gossip) mode, one-shot (no
    /// reconnect), the [`Namespace::local()`] namespace, and the wait of a
    /// deployed session for a message that may drop. Opt into the other axes
    /// fluently:
    ///
    /// ```ignore
    /// MessengerHandle::connect(host, port)
    ///     .reconnecting()                          // re-establishing session for long-lived nodes
    ///     .scope(SessionScope::Namespace(ns))      // client-mode control session under an explicit namespace
    ///     .scope(SessionScope::Discovery(&cfg))    // gossip/seed peers + namespace from a node's DiscoveryConfig
    ///     .tls(cfg)                                // TLS client transport
    ///     .drop_wait(pmi::DropWait::Harness)       // a session of a test harness
    ///     .await                                   // -> Result<MessengerHandle>
    /// ```
    pub fn connect(host: &str, port: u16) -> MessengerConnect {
        MessengerConnect {
            host: host.to_string(),
            port,
            reconnect: false,
            namespace: Namespace::local(),
            transport: Transport::Tcp,
            kind: SessionKind::GossipPeer,
            drop_wait: pmi::DropWait::Deployed,
        }
    }

    async fn new_session(adapter: HonezAdapter) -> Result<Messenger> {
        let mut messenger = Messenger::new(MessengerAdapter::Honez(adapter));
        messenger.start_session().await?;

        Ok(messenger)
    }

    async fn subscribe_to_topic(
        &self,
        recv: &TopicWireReceiver,
        qos: QoSProfile,
        retention: TopicRetention,
        buffer: TopicBuffer,
    ) -> Result<PmiSubscription> {
        let messenger = self.messenger.lock().await;
        messenger
            .subscribe_topic(recv, qos.into(), retention, buffer)
            .await
            .map_err(Error::PeppyMessagingInterface)
    }

    /// Waits (deterministically, via the backend's matching status) until a
    /// subscriber for `sender`'s topic is known to this session, or `timeout`
    /// elapses; returns whether a match was observed. A freshly-connected peer
    /// learns remote subscriptions through gossip, which is not instantaneous,
    /// so its first reliable publish can be dropped before discovery
    /// propagates; awaiting a match closes that window without a fixed sleep.
    /// Both backends wait outside the central messenger lock (mirroring
    /// [`probe_action_producer`](Self::probe_action_producer)): a wait bounded
    /// only by `timeout` held under it would starve every other messenger
    /// call. In mock tests that share the handle between publisher and
    /// subscriber, that includes the very subscribe being awaited.
    pub(crate) async fn wait_for_matching_subscriber(
        &self,
        sender: &TopicWireSender,
        timeout: Duration,
    ) -> Result<bool> {
        let subscription_map = {
            let messenger = self.messenger.lock().await;
            match &messenger.adapter {
                #[cfg(feature = "honez")]
                MessengerAdapter::Honez(adapter) => {
                    let wait = adapter.topic_subscriber_wait(sender)?;
                    drop(messenger);
                    return wait
                        .resolve(timeout)
                        .await
                        .map_err(Error::PeppyMessagingInterface);
                }
                MessengerAdapter::Mock(adapter) => adapter.subscription_map(),
            }
        };
        let deadline = Instant::now() + timeout;
        loop {
            if pmi::MockAdapter::topic_has_matching_subscriber(&subscription_map, sender) {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            sleep(Duration::from_millis(5)).await;
        }
    }

    pub(crate) async fn expose_service(
        &self,
        recv: &ServiceWireReceiver,
    ) -> Result<ServiceEndpoint> {
        let queryable = {
            let messenger = self.messenger.lock().await;
            messenger.listen_service(recv).await?
        };
        Ok(ServiceEndpoint::new(
            Arc::clone(&self.messenger),
            queryable,
            self.call_check.clone(),
            self.call_signer.clone(),
        ))
    }

    pub(crate) async fn poll_service(
        &self,
        sender: &ServiceWireSender,
        request_payload: Payload,
        kind: ServiceQueryKind,
        response_timeout: impl Into<Option<Duration>>,
    ) -> Result<Message> {
        let (message, _) = self
            .poll_service_with_evidence(sender, request_payload, kind, response_timeout)
            .await?;
        Ok(message)
    }

    /// As [`Self::poll_service`], with the evidence of the daemon that gave
    /// the response, when it signs it.
    pub(crate) async fn poll_service_with_evidence(
        &self,
        sender: &ServiceWireSender,
        request_payload: Payload,
        kind: ServiceQueryKind,
        response_timeout: impl Into<Option<Duration>>,
    ) -> Result<(Message, Option<ResponseEvidence>)> {
        let response_timeout: Option<Duration> = response_timeout.into();
        let signed = self.signed_for_daemon(sender, kind);
        let sender = signed.as_ref().unwrap_or(sender);

        // Re-issue the query (cheap `Bytes` clone per attempt) on a cold-start
        // miss; see the retry rationale below.
        let request_bytes = request_payload.into_inner();
        const COLD_START_BACKOFF: Duration = Duration::from_millis(50);
        let deadline = response_timeout.map(|t| Instant::now() + t);

        // Each attempt issues the query and waits for its first terminal reply.
        // The producer sends `Ack` immediately on receiving a real user request
        // (before the handler runs) and a terminal `Response` / `Failure`
        // once the handler returns. Probes get a single `Response` (no Ack).
        //
        // Cold-start retry (peer mode): a freshly-connected caller may not have
        // learned the target's queryable yet, so the query finalizes with no
        // reply (a closed stream) the instant it runs ahead of discovery. When that
        // happens before any Ack, the target was never reached: re-issue the
        // query within the caller's remaining budget so the call deterministically
        // waits for discovery to settle instead of failing immediately. Once an
        // Ack arrives the target is reachable, so a later miss is a genuine
        // `ServiceTimeout`, never a retry. This adds no happy-path overhead:
        // retries only fire on an actual cold-start miss.
        let reply = loop {
            let mut replies = {
                let messenger = within_service_deadline(deadline, self.messenger.lock())
                    .await
                    .ok_or_else(|| service_unreachable(sender))?;
                // A query is issued only while the caller still waits for it. A
                // lock acquired past the deadline (a contended lock, a retry
                // backoff that ran late) would otherwise put a request on the
                // wire that the producer executes while this caller reports it
                // as unreachable.
                if service_deadline_passed(deadline) {
                    return Err(service_unreachable(sender));
                }
                let attempt_timeout = deadline.map(|d| d.saturating_duration_since(Instant::now()));
                within_service_deadline(
                    deadline,
                    messenger.call_service(
                        sender,
                        request_bytes.clone().into(),
                        kind,
                        attempt_timeout,
                    ),
                )
                .await
                .ok_or_else(|| service_unreachable(sender))?
                .map_err(Error::PeppyMessagingInterface)?
            };

            match receive_terminal_reply(&mut replies, deadline, sender).await? {
                QueryAttempt::Terminal(reply) => break reply,
                QueryAttempt::NotReached => {
                    // Cold-start retry only makes sense against a bounded
                    // budget. With no timeout there is nothing to bound the
                    // retry, so fail fast rather than re-probing forever.
                    let Some(deadline) = deadline else {
                        return Err(service_unreachable(sender));
                    };
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(service_unreachable(sender));
                    }
                    sleep(COLD_START_BACKOFF.min(remaining)).await;
                }
            }
        };

        let kind = reply.kind();
        let (message, evidence) = reply.into_message_and_evidence();
        let message = Message::from(message);
        match kind {
            ServiceReplyKind::Failure => {
                let failure = Failure::decode(message.payload_bytes().as_ref()).map_err(|err| {
                    Error::InternalEncodingError {
                        identifier: sender.to_service_name().to_string(),
                        reason: format!("the error reply is not a failure: {err}"),
                    }
                })?;
                Err(Error::ServiceFailed {
                    instance_id: sender.target_instance_id().map(str::to_string),
                    service_name: sender.to_service_name().to_string(),
                    failure,
                })
            }
            ServiceReplyKind::Response => Ok((message, evidence)),
            ServiceReplyKind::Ack => unreachable!("ACK replies are skipped above"),
        }
    }

    pub(crate) async fn expose_action(&self, recv: &ActionWireReceiver) -> Result<ActionCreation> {
        let goal_service = self.expose_service(&recv.goal_service()).await?;
        let cancel_service = self.expose_service(&recv.cancel_service()).await?;
        let result_service = self.expose_service(&recv.result_service()).await?;

        // Advertise this producer instance's liveliness for the lifetime of
        // the action endpoint. The transport removes the token when the
        // producing session dies (gracefully or by hard process death), so
        // consumers can detect a producer that vanished without closing its
        // goals (see `ActionGoalHandle::on_next_feedback`).
        let liveliness_token = self.declare_action_liveliness(recv).await?;

        // Per-goal feedback uses `Important` (Block on congestion, DataHigh
        // priority) rather than `Standard`. The publisher is declared inside
        // the goal handler: the moment a fast server's first feedback
        // publish fires, the local routing tables may not yet have the client's
        // subscription propagated through the router. Empirically, `Standard`
        // (Drop, Data) loses the first publish in tight in-process tests;
        // `Important` is delivered reliably. Block also keeps a congested link
        // from dropping feedback or the end of the stream on the way. A
        // caller that reads slowly does not slow the publisher: its feedback
        // buffer never waits (see `pmi::FeedbackBuffer`).
        let feedback_publisher_factory = ActionFeedbackPublisherFactory::new(
            self.clone(),
            recv.clone(),
            PublisherQoS::Important,
        );

        Ok(ActionCreation {
            goal_service,
            cancel_service,
            feedback_publisher_factory,
            result_service,
            liveliness_token,
        })
    }

    pub(crate) async fn subscribe_action_feedback(
        &self,
        sender: &ActionWireSender,
        goal_id: &str,
        buffer: FeedbackBuffer,
    ) -> Result<PmiSubscription> {
        let messenger = self.messenger.lock().await;
        messenger
            .subscribe_action_feedback(sender, goal_id, buffer)
            .await
            .map_err(Error::PeppyMessagingInterface)
    }

    pub(crate) async fn declare_action_liveliness(
        &self,
        recv: &ActionWireReceiver,
    ) -> Result<LivelinessToken> {
        let messenger = self.messenger.lock().await;
        messenger
            .declare_action_liveliness(recv)
            .await
            .map_err(Error::PeppyMessagingInterface)
    }

    pub(crate) async fn watch_action_producer(
        &self,
        sender: &ActionWireSender,
    ) -> Result<LivelinessWatch> {
        let messenger = self.messenger.lock().await;
        messenger
            .watch_action_producer(sender)
            .await
            .map_err(Error::PeppyMessagingInterface)
    }

    /// One-shot probe of the targeted producer's liveliness token. The
    /// central messenger lock is held only for query issuance; the wait for
    /// the answer (bounded by `timeout`) happens after it is released.
    pub(crate) async fn probe_action_producer(
        &self,
        sender: &ActionWireSender,
        timeout: Duration,
    ) -> Result<bool> {
        let probe = {
            let messenger = self.messenger.lock().await;
            messenger.probe_action_producer(sender, timeout).await?
        };
        Ok(probe.resolve().await)
    }

    pub(crate) async fn declare_core_node_presence(
        &self,
        core_node: &Segment,
        instance_id: &Segment,
    ) -> Result<LivelinessToken> {
        let messenger = self.messenger.lock().await;
        messenger
            .declare_core_node_presence(core_node, instance_id)
            .await
            .map_err(Error::PeppyMessagingInterface)
    }

    pub(crate) async fn watch_core_node_presence(
        &self,
        core_node: Option<&Segment>,
    ) -> Result<LivelinessWatch<CoreNodePresence>> {
        let messenger = self.messenger.lock().await;
        messenger
            .watch_core_node_presence(core_node)
            .await
            .map_err(Error::PeppyMessagingInterface)
    }

    /// Enumerates live core-node daemon tokens. The central messenger lock
    /// is held only for query issuance; the wait for the replies (bounded by
    /// `timeout`) happens after it is released, mirroring
    /// [`probe_action_producer`](Self::probe_action_producer).
    pub(crate) async fn list_core_node_presence(
        &self,
        core_node: Option<&Segment>,
        timeout: Duration,
    ) -> Result<Vec<CoreNodePresence>> {
        let list = {
            let messenger = self.messenger.lock().await;
            messenger
                .list_core_node_presence(PresenceScope::Session, core_node, timeout)
                .await?
        };
        list.collect().await.map_err(Error::PeppyMessagingInterface)
    }
}
