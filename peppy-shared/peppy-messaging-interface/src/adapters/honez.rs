//! Honez-backed implementation of [`crate::MessengerBackend`].
//!
//! ## Why callback handlers, not FIFO
//!
//! Every receive-side honez API call in this module (`declare_subscriber`,
//! `declare_queryable`, `session.get`) uses `.callback(...)` rather than the
//! default FIFO reception handler. Honez's FIFO handler holds an internal
//! `flume::bounded` channel and logs
//! `honez::api::handlers::fifo: error=sending on a closed channel` at ERROR
//! whenever honez tries to deliver a sample/query/reply after the
//! receiver-side has been dropped, a routine event in this codebase (e.g. a
//! `QueryTarget::All` `call_service` keeps the query open until its
//! `NO_TIMEOUT_SENTINEL`, and sibling producers' late replies hit a
//! `ReplyStream` the consumer dropped after the first valid response).
//!
//! Callback handlers have no intermediate channel: each callback invocation
//! either forwards into our own `flume` channel (a subscriber, through the
//! [`crate::subscription_buffer`] sink that decides between backpressure and
//! a buffer that never waits; a queryable, where blocking `send` preserves
//! backpressure) or our own tokio mpsc
//! (`call_service`, where `try_send` silently drops on a closed/full receiver
//! because the caller only needs the first valid reply).
//!
//! The `tests/fifo_noise.rs` integration test pins this invariant: it
//! asserts zero `honez::api::handlers::fifo` ERROR events during a wildcard
//! service call with a late-replying sibling producer.

use crate::declared::DeclaredTopics;
use crate::error::{Error, Result};
use crate::honez_config::{
    DropWait, HonezConfigSpec, SessionMode, TlsConfig, connectable_host, peer_listen_endpoint,
    render_config,
};
#[cfg(feature = "router")]
use crate::router_id::RouterId;
use crate::subscription_buffer::{Buffering, queue_capacity, subscription_channel};
use crate::topic_stats::{Measured, PublishStream, TopicMeters};
use crate::types::{
    ClientPresence, CoreNodePresence, CoreNodePresenceList, FeedbackBuffer, Guard,
    HonezResponseToken, IncomingRequest, LivelinessEvent, LivelinessProbe, LivelinessToken,
    LivelinessWatch, Payload, PresenceScope, PublisherQoS, ReplyStream, ResponseToken,
    ServiceQueryable, ServiceReply, SubscriberBufferSizes, SubscriberQoS, TopicBuffer,
    TopicMessage, service_query_lifetime,
};
use crate::wire::honez_format::{
    HonezWireFormat, ReadAttachment, ServiceReplyAttachment, TopicAttachment,
};
use crate::wire::{
    ActionWireReceiver, ActionWireSender, Segment, ServiceQueryKind, ServiceWireReceiver,
    ServiceWireSender, TopicWireReceiver, TopicWireSender,
};
use config::namespace::Namespace;
use config::node::{RetentionDepth, TopicRetention};
use config::write_access::TurnId;
// `render_probe_config` and the `honezd` module (facade/health/config-path) are
// only used by the router-management paths; a `honez`-without-`router` build (the
// backend, which only renders configs and opens client sessions) does not see them.
#[cfg(feature = "router")]
use crate::honez_config::render_probe_config;
#[cfg(feature = "router")]
use crate::honezd;
use crate::honezd::{HonezEndpoint, HonezNetProtocol, unbracket_host};
#[cfg(feature = "router")]
use crate::{Messenger, MessengerAdapter};
use crate::{MessengerBackend, Subscription};

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use tracing::info;

#[cfg(feature = "router")]
const ADOPTION_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Honez-specific QoS settings derived from a `PublisherQoS` level.
#[derive(Debug)]
struct HonezQoS {
    priority: Priority,
    congestion_control: CongestionControl,
    express: bool,
}

impl From<PublisherQoS> for HonezQoS {
    fn from(qos: PublisherQoS) -> Self {
        match qos {
            PublisherQoS::BestEffort => Self {
                priority: Priority::DataLow,
                congestion_control: CongestionControl::Drop,
                express: true,
            },
            PublisherQoS::Standard => Self {
                priority: Priority::Data,
                congestion_control: CongestionControl::Drop,
                express: false,
            },
            PublisherQoS::Important => Self {
                priority: Priority::DataHigh,
                congestion_control: CongestionControl::Block,
                express: false,
            },
            PublisherQoS::Critical => Self {
                priority: Priority::RealTime,
                congestion_control: CongestionControl::Block,
                express: true,
            },
        }
    }
}

/// Picks a free port for a router that listens on `router_host`, and returns it
/// with the socket that holds it.
///
/// The socket is bound and never listens, so the port refuses connections
/// until the router listens on it. While the socket lives, the system gives the
/// port to no automatic bind (port 0), so no session of another process takes
/// it before the router does. The router can take it, because both set
/// `SO_REUSEADDR`.
///
/// macOS lets a listener name one address of a port that is held on every
/// address, and refuses it an address that is held itself. A router that
/// listens on every address gets its port with no socket there.
#[cfg(feature = "router")]
fn hold_ephemeral_port(router_host: &str) -> std::io::Result<(u16, Option<tokio::net::TcpSocket>)> {
    let socket = tokio::net::TcpSocket::new_v4()?;
    socket.set_reuseaddr(true)?;
    socket.bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))?;
    let port = socket.local_addr()?.port();
    let router_can_listen_beside =
        cfg!(target_os = "linux") || !listens_on_every_address(router_host);
    Ok((port, router_can_listen_beside.then_some(socket)))
}

#[cfg(feature = "router")]
fn listens_on_every_address(host: &str) -> bool {
    unbracket_host(host)
        .parse::<IpAddr>()
        .is_ok_and(|address| address.is_unspecified())
}

/// Result of starting a honezd router process.
///
/// The router is automatically stopped when this instance is dropped.
#[derive(Debug)]
#[cfg(feature = "router")]
pub struct HonezdInstance {
    messenger: Option<Messenger>,
    pub host: String,
    pub port: u16,
    /// Captured stdout and stderr of this router process.
    pub log_path: std::path::PathBuf,
}

#[cfg(feature = "router")]
impl HonezdInstance {
    /// Returns a mutable reference to the messenger.
    pub fn messenger(&mut self) -> &mut Messenger {
        self.messenger
            .as_mut()
            .expect("messenger was already taken")
    }

    /// Takes ownership of the messenger, preventing automatic cleanup on drop.
    pub fn take_messenger(&mut self) -> Messenger {
        self.messenger.take().expect("messenger was already taken")
    }
}

#[cfg(feature = "router")]
impl Drop for HonezdInstance {
    fn drop(&mut self) {
        let Some(mut messenger) = self.messenger.take() else {
            return;
        };
        let _ = std::thread::spawn(move || {
            if let Ok(rt) = tokio::runtime::Runtime::new() {
                let _ = rt.block_on(async move { messenger.stop_router().await });
            }
        })
        .join();
    }
}

use honez::Wait;
use honez::bytes::ZBytes;
use honez::handlers::FifoChannelHandler;
use honez::matching::{MatchingListener, MatchingStatus};
use honez::qos::{CongestionControl, Priority};
use honez::sample::{Sample, SampleFields, SampleKind};
use honez_ext::{
    AdvancedPublisher, AdvancedPublisherBuilderExt, AdvancedSubscriberBuilderExt, CacheConfig,
    HistoryConfig, RepliesConfig,
};

/// The settings of a node, daemon or client session.
/// [`honez_config`](Self::honez_config) renders the config that
/// [`start_session`](MessengerBackend::start_session) opens the session with.
#[derive(Debug)]
pub(crate) struct HonezClientConfig {
    host: String,
    port: u16,
    protocol: HonezNetProtocol,
    /// Resolved gossip seed endpoints (defaults to the router endpoint).
    seed_peers: Vec<String>,
    /// Whether gossip-based direct peer linking is enabled for this session.
    gossip: bool,
    /// Per-QoS subscriber channel buffer sizes for this session.
    buffer_sizes: SubscriberBufferSizes,
    /// Client TLS material for a `tls/` endpoint (`None` for plaintext).
    tls: Option<TlsConfig>,
    /// Workspace namespace of the session: the next session that opens takes
    /// it. Applied via [`HonezAdapter::with_namespace`]; `None` leaves the
    /// session namespace-free (probes, tests).
    namespace: Option<Namespace>,
    /// How long each link of the session holds a message that may drop: the
    /// next session that opens takes it. Applied via
    /// [`HonezAdapter::with_drop_wait`].
    drop_wait: DropWait,
}

impl HonezClientConfig {
    /// The settings of a session seeded by `host:port` (or `seed_peers` when
    /// non-empty), with no namespace and the wait of a deployed session.
    /// `buffer_sizes` are applied at the flume/mpsc layer (subscribe / listen
    /// / call).
    fn new(
        protocol: HonezNetProtocol,
        host: &str,
        port: u16,
        seed_peers: Vec<String>,
        gossip: bool,
        buffer_sizes: SubscriberBufferSizes,
        tls: Option<TlsConfig>,
    ) -> Self {
        let host = connectable_host(host).to_string();
        let seed_peers = if seed_peers.is_empty() {
            vec![format!("{protocol}/{host}:{port}")]
        } else {
            seed_peers
        };
        Self {
            host,
            port,
            protocol,
            seed_peers,
            gossip,
            buffer_sizes,
            tls,
            namespace: None,
            drop_wait: DropWait::Deployed,
        }
    }

    /// Renders the config the session opens with. A `reconnect` session
    /// retries its connection, and declares its subscriptions and queryables
    /// again, when the router restarts under it.
    fn honez_config(&self, reconnect: bool) -> honez::config::Config {
        let (mode, listen_endpoints) = if self.gossip {
            // A `peer` binds a wildcard listener and forms direct peer-to-peer
            // links via gossip; the endpoint must be non-loopback for honez
            // 1.10 to advertise it (see [`peer_listen_endpoint`]).
            (SessionMode::Peer, vec![peer_listen_endpoint(self.protocol)])
        } else {
            // A plain `client` routes only through the selected router (no
            // listener or peer discovery).
            (SessionMode::Client, Vec::new())
        };
        render_config(&HonezConfigSpec {
            mode,
            connect_endpoints: self.seed_peers.clone(),
            listen_endpoints,
            reconnect,
            gossip: self.gossip,
            tls: self.tls.clone(),
            namespace: self.namespace.clone(),
            // Application sessions are process-scoped and identified by their
            // declarations, not by a zid, so nothing pins one here.
            id: None,
            drop_wait: self.drop_wait,
        })
    }
}

/// A session that is open, with the namespace and the wait of a message that
/// may drop that it opened with. A later [`HonezAdapter::with_namespace`] or
/// [`HonezAdapter::with_drop_wait`] changes the next session only.
#[derive(Debug)]
struct OpenSession {
    session: Arc<honez::Session>,
    namespace: Option<Namespace>,
    drop_wait: DropWait,
}

impl OpenSession {
    /// The namespace of the session, which the proof of a signed call covers:
    /// empty for a session with no namespace.
    fn namespace(&self) -> &str {
        self.namespace.as_ref().map_or("", Namespace::as_str)
    }
}

#[derive(Debug)]
pub struct HonezAdapter {
    #[cfg(feature = "router")]
    honezd: Option<honezd::HonezdFacade>,
    client_config: HonezClientConfig,
    session: Option<OpenSession>,
    /// The publish keys the open session declared, and each retaining one's
    /// publisher. Emptied whenever the session starts or stops.
    declared: Mutex<DeclaredTopics<Arc<RetainingPublisher>>>,
    /// What the session measures of its topics. Emptied whenever the session
    /// starts or stops.
    meters: TopicMeters,
    /// When true, [`start_session`](MessengerBackend::start_session) opens a
    /// reconnecting session (it re-renders the client config with
    /// `reconnect: true`).
    reconnect_session: bool,
}

impl HonezAdapter {
    /// Creates a `HonezAdapter` that owns and manages a honezd router. `gossip`
    /// selects the daemon session's own routing model (peer vs router-relay) and
    /// `buffer_sizes` its subscriber channel capacities. The adapter renders the
    /// router config, spawns honezd, and reports an error if its port is busy.
    ///
    /// `connect_endpoints` *federates* the spawned router to upstream routers it
    /// dials (`<proto>/<host>:<port>` each): the daemon's plaintext local router
    /// dialing a project's `tls/` cloud router so the two honezd routers join
    /// one network. Empty is a standalone router. The connect-side trust and
    /// client identity for a `tls/` upstream ride in `tls` (a
    /// [`TlsConfig::mtls_client`]); they are written into the honezd config only
    /// and are inert for the daemon's own plaintext loopback session.
    ///
    /// `router_id` is the transport identity pinned into the rendered config, so
    /// the router keeps one identity across its own restarts. It is taken by
    /// value, not as an `Option`: see [`RouterId`].
    #[cfg(feature = "router")]
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is one setting of the session"
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the caller hands over the identity that it loaded for this router"
    )]
    pub fn with_router(
        protocol: HonezNetProtocol,
        host: &str,
        port: u16,
        gossip: bool,
        buffer_sizes: SubscriberBufferSizes,
        connect_endpoints: Vec<String>,
        tls: Option<TlsConfig>,
        router_id: RouterId,
    ) -> Result<Self> {
        Self::with_managed_router(
            protocol,
            host,
            port,
            gossip,
            buffer_sizes,
            connect_endpoints,
            tls,
            &router_id,
            DropWait::Deployed,
        )
    }

    /// [`with_router`](Self::with_router) with an explicit `drop_wait`, which
    /// the router and the adapter's own session both take.
    #[cfg(feature = "router")]
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is one setting of the router or of the session"
    )]
    fn with_managed_router(
        protocol: HonezNetProtocol,
        host: &str,
        port: u16,
        gossip: bool,
        buffer_sizes: SubscriberBufferSizes,
        connect_endpoints: Vec<String>,
        tls: Option<TlsConfig>,
        router_id: &RouterId,
        drop_wait: DropWait,
    ) -> Result<Self> {
        let honezd_config = honezd::router_config_file(
            protocol,
            host,
            port,
            connect_endpoints,
            tls.clone(),
            router_id,
            drop_wait,
        )?;
        let facade = honezd::HonezdFacade::managed(honezd_config)?;
        let client_config =
            Self::derive_client_config_from_honezd(&facade, gossip, buffer_sizes, tls);

        Ok(Self {
            honezd: Some(facade),
            client_config,
            session: None,
            declared: Mutex::default(),
            meters: TopicMeters::default(),
            reconnect_session: false,
        }
        .with_drop_wait(drop_wait))
    }

    /// Creates a `HonezAdapter` that adopts an already-running, operator-managed
    /// Honez router at `endpoint`.
    ///
    /// The endpoint is a dial locator in `tcp/<host>:<port>` form. Listen
    /// wildcards such as `tcp/0.0.0.0:7447` are rejected because clients cannot
    /// dial them. Peppy renders no router config, discovers no binary, and never
    /// starts, stops, or restarts this router. [`start_router`](MessengerBackend::start_router)
    /// verifies that the socket belongs to a responsive Honez router before
    /// marking it adopted.
    #[cfg(feature = "router")]
    pub fn with_external_router(
        endpoint: &str,
        gossip: bool,
        buffer_sizes: SubscriberBufferSizes,
    ) -> Result<Self> {
        let endpoint: HonezEndpoint = endpoint.parse()?;
        endpoint.validate_external_tcp()?;
        let facade = honezd::HonezdFacade::external(endpoint);
        let client_config =
            Self::derive_client_config_from_honezd(&facade, gossip, buffer_sizes, None);

        Ok(Self {
            honezd: Some(facade),
            client_config,
            session: None,
            declared: Mutex::default(),
            meters: TopicMeters::default(),
            reconnect_session: false,
        })
    }

    /// Creates a `HonezAdapter` that joins the mesh seeded by an existing honezd
    /// router, using the default discovery (gossip on, seed = `host:port`) and
    /// default subscriber buffers. The session runs in `peer` mode so data forms
    /// direct links instead of relaying through the router.
    pub fn connect_to(protocol: HonezNetProtocol, host: &str, port: u16) -> Result<Self> {
        Self::connect_to_with_discovery(
            protocol,
            host,
            port,
            Vec::new(),
            true,
            SubscriberBufferSizes::default(),
            None,
        )
    }

    /// Like [`connect_to`](Self::connect_to) but over TLS: opens a `tls/`
    /// **client** session to `host:port`, verifying the router against `tls`'s
    /// `root_ca_certificate` (with `verify_name_on_connect`). Unlike `connect_to`,
    /// this is **client** mode (`gossip = false`): all traffic routes through the
    /// router and the session binds no loopback peer listener, which is what we
    /// want for a remote router (a peer listener would also need its own server
    /// cert, which a pure client has no reason to hold). Use
    /// [`connect_to_with_discovery`](Self::connect_to_with_discovery) for control.
    ///
    /// This is the low-level TLS-client primitive: it is what the `tls/` transport
    /// tests dial a router with, and is available for a direct client→router
    /// session. The peppy daemon does **not** use it to reach the shared platform
    /// router: that is router-to-router federation (the local honezd dials the
    /// remote over a `tls/` `connect` endpoint; see [`Self::with_router`]).
    pub fn connect_to_tls(host: &str, port: u16, tls: TlsConfig) -> Result<Self> {
        Self::connect_to_with_discovery(
            HonezNetProtocol::Tls,
            host,
            port,
            Vec::new(),
            false,
            SubscriberBufferSizes::default(),
            Some(tls),
        )
    }

    /// Like [`connect_to`](Self::connect_to) but with an explicit gossip seed
    /// list, gossip toggle, and subscriber buffer sizes. The node runtime passes
    /// its `DiscoveryConfig` here. An empty `seed_peers` falls back to the single
    /// `host:port` seed.
    pub fn connect_to_with_discovery(
        protocol: HonezNetProtocol,
        host: &str,
        port: u16,
        seed_peers: Vec<String>,
        gossip: bool,
        buffer_sizes: SubscriberBufferSizes,
        tls: Option<TlsConfig>,
    ) -> Result<Self> {
        // Namespace-free by default; callers apply workspace routing with
        // [`Self::with_namespace`] (e.g. peppylib's `MessengerHandle::connect`
        // builder, which defaults the namespace to `local`).
        let client_config =
            HonezClientConfig::new(protocol, host, port, seed_peers, gossip, buffer_sizes, tls);

        Ok(Self {
            #[cfg(feature = "router")]
            honezd: None,
            client_config,
            session: None,
            declared: Mutex::default(),
            meters: TopicMeters::default(),
            reconnect_session: false,
        })
    }

    /// Marks this adapter's long-lived session as reconnecting: on
    /// [`start_session`](MessengerBackend::start_session) it uses a config that
    /// retries the connection (and re-declares its subscriptions/queryables) if
    /// the router is restarted under it. Used by the daemon so the router
    /// watchdog can respawn honezd without leaving the daemon's own session
    /// dead. CLI and short-lived adapters leave this off (fail-fast default).
    ///
    /// # `start_session` blocks for a client-mode session
    ///
    /// The retry is **foreground** in client mode and **background** in peer
    /// mode, so what this changes about `start_session` depends on which one
    /// the adapter builds:
    ///
    /// * A **peer** session ([`connect_to`](Self::connect_to), and any
    ///   `gossip = true` constructor) returns from `start_session` immediately
    ///   even when the seed is unreachable, and keeps dialing behind the
    ///   session.
    /// * A **client** session ([`connect_to_tls`](Self::connect_to_tls), and
    ///   any `gossip = false` constructor) does **not** return from
    ///   `start_session` until the router accepts it. There is no timeout to
    ///   fall back on: this config sets `connect.timeout_ms: -1`, which honez
    ///   reads as `Duration::MAX`.
    ///
    /// The asymmetry is honez's, not ours, and it is not what the config keys
    /// suggest: `connect.exit_on_failure: false` is what buys the peer session
    /// its background dial (`connect_peers_multiply_links`), and the
    /// client-mode path (`connect_peers_single_link`) never reads that key at
    /// all.
    ///
    /// So a caller whose router is remote, and may be down when the process
    /// starts, must not `await` `start_session` on its startup path: doing so
    /// hangs the process for exactly as long as the router is unreachable.
    /// Drive the open from a background task and treat the session as absent
    /// until it lands. [`is_linked`](Self::is_linked) is the signal for that.
    /// `reconnecting_client_open_blocks_until_the_router_accepts` pins both
    /// halves of this behaviour.
    #[must_use]
    pub fn with_session_reconnect(mut self) -> Self {
        self.reconnect_session = true;
        self
    }

    /// Whether this adapter's session currently holds a transport link to a
    /// router.
    ///
    /// A reconnecting session is deliberately tolerant: `honez::open` succeeds
    /// against an unreachable endpoint and retries in the background, so a
    /// query issued while the link is down returns *no replies* rather than an
    /// error. That makes "the transport is down" and "nothing is live"
    /// indistinguishable from the query result alone, and any caller that
    /// reports liveliness to a user has to tell those two apart. This is the
    /// signal that does it: `false` means an empty result carries no
    /// information, `true` means it means nothing is live.
    ///
    /// Answered from the session's current routing state, so it costs no
    /// round trip. `false` before [`start_session`](MessengerBackend::start_session).
    pub async fn is_linked(&self) -> bool {
        let Ok(session) = self.open_session() else {
            return false;
        };
        session.info().routers_zid().await.next().is_some()
    }

    /// The id of the open session in the honez network: the
    /// [`LinkedNode::id`] that a session linked to this one reports for it.
    pub fn session_id(&self) -> Result<NodeId> {
        Ok(NodeId(self.open_session()?.zid()))
    }

    /// Watches the transport links of the open session to other nodes: a
    /// [`LinkEvent::Opened`] when a link to a node opens, and a
    /// [`LinkEvent::Closed`] when it closes. Each link that is open when the
    /// watch starts also comes as `Opened`. honez sends those after the live
    /// events start, so a live event can come before or among them: a link can
    /// come as `Opened` two times, and a link that closes while the watch
    /// starts can come as `Closed` before its `Opened`. The event form of
    /// [`is_linked`](Self::is_linked), for a caller that waits until a link to
    /// a given node opens or closes.
    ///
    /// The channel is unbounded for the same reason as a liveliness watch: a
    /// link changes rarely, and the callback runs on a honez worker thread
    /// that must never block.
    pub async fn watch_links(&self) -> Result<LinkWatch> {
        let session = self.open_session()?;
        let (tx, rx) = flume::unbounded();
        let listener = session
            .info()
            .transport_events_listener()
            .history(true)
            .callback(move |event| {
                let node = LinkedNode {
                    id: NodeId(*event.transport().zid()),
                    role: NodeRole::from(event.transport().whatami()),
                };
                let _ = tx.send(match event.kind() {
                    SampleKind::Put => LinkEvent::Opened(node),
                    SampleKind::Delete => LinkEvent::Closed(node),
                });
            })
            .await
            .map_err(|e| Error::MessagingSessionError(e.to_string()))?;
        Ok(LinkWatch {
            rx,
            _guard: Box::new(listener),
        })
    }

    /// Starts a honezd router with an ephemeral port, retrying on bind failures.
    /// The hosted session is a namespace-free peer with default subscriber
    /// buffers; use
    /// [`start_router_ephemeral_in_mode`](Self::start_router_ephemeral_in_mode)
    /// to pick the session's gossip mode, buffer sizes and namespace.
    /// `drop_wait` is how long each link of the router, and of the hosted
    /// session, holds a message that may drop.
    #[cfg(feature = "router")]
    pub async fn start_router_ephemeral(
        host: &str,
        port: Option<u16>,
        drop_wait: DropWait,
    ) -> Result<HonezdInstance> {
        Self::start_router_ephemeral_in_mode(
            host,
            port,
            true,
            SubscriberBufferSizes::default(),
            None,
            drop_wait,
        )
        .await
    }

    /// Like [`start_router_ephemeral`](Self::start_router_ephemeral) but the
    /// hosted session's `gossip` (peer vs router-relay) and subscriber buffer
    /// sizes are explicit. Used by tests to exercise both messaging modes.
    ///
    /// `namespace` stamps a project namespace onto the hosted session
    /// (the same `with_router(...).with_namespace(...)` pairing the daemon uses),
    /// so a test that runs a core node off this session and spawns nodes under
    /// that workspace stays routing-consistent with them. `None` leaves the hosted
    /// session namespace-free (the default for client-vs-client tests).
    ///
    /// `drop_wait` is how long each link of the router, and of the hosted
    /// session, holds a message that may drop. A test harness asks for
    /// [`DropWait::Harness`]: the router then holds a message it relays for
    /// up to 1 s until the link has room, and drops the message after that.
    ///
    /// When `port` is `None`, automatically selects an available port and retries
    /// up to 32 times if the port becomes unavailable. When `port` is `Some`,
    /// attempts exactly once with that port.
    ///
    /// Returns a [`HonezdInstance`] that automatically stops the router when dropped.
    #[cfg(feature = "router")]
    pub async fn start_router_ephemeral_in_mode(
        host: &str,
        port: Option<u16>,
        gossip: bool,
        buffer_sizes: SubscriberBufferSizes,
        namespace: Option<Namespace>,
        drop_wait: DropWait,
    ) -> Result<HonezdInstance> {
        let max_attempts = if port.is_some() { 1 } else { 32 };

        for attempt in 0..max_attempts {
            // Held until this attempt ends: the router listens by then.
            let (port, _held) = match port {
                Some(port) => (port, None),
                None => {
                    hold_ephemeral_port(host).map_err(|e| Error::BackendError(e.to_string()))?
                }
            };

            let adapter = Self::with_managed_router(
                HonezNetProtocol::Tcp,
                host,
                port,
                gossip,
                buffer_sizes,
                Vec::new(),
                None,
                // An ephemeral router lives and dies with its caller, so it has
                // no identity to keep across restarts. A fresh one per attempt
                // also keeps two concurrent ephemeral routers distinct, which a
                // shared constant would not.
                &RouterId::generate(),
                drop_wait,
            )?
            .with_namespace(namespace.clone());
            // A lightweight client probe (no listener, no peer discovery) is the
            // cheapest reliable "router accepts sessions yet?" check.
            let probe_config = render_probe_config(HonezNetProtocol::Tcp, host, port, None);
            let log_path = adapter
                .honezd
                .as_ref()
                .and_then(honezd::HonezdFacade::managed_log_path)
                .expect("ephemeral routers own their log file")
                .to_path_buf();
            let mut messenger = Messenger::new(MessengerAdapter::Honez(adapter));

            match messenger.start_router().await {
                Ok(()) => {}
                Err(Error::BackendError(_)) if attempt + 1 < max_attempts => continue,
                Err(err) => return Err(err),
            }

            // Readiness signal: honezd's TCP listener can accept before the
            // protocol handshake is settled, so a real honez::open is the only
            // reliable signal that subsequent sessions will succeed. The probe
            // session is dropped immediately; the caller opens their own.
            match honez::open(probe_config).await {
                Ok(probe) => {
                    drop(probe);
                    return Ok(HonezdInstance {
                        messenger: Some(messenger),
                        host: host.to_string(),
                        port,
                        log_path,
                    });
                }
                Err(_) if attempt + 1 < max_attempts => {
                    // Drop messenger to stop the router; the next attempt
                    // takes a fresh port.
                    drop(messenger);
                }
                Err(e) => {
                    return Err(Error::BackendError(format!(
                        "Honez readiness probe failed: {e}"
                    )));
                }
            }
        }

        Err(Error::BackendError(format!(
            "Failed to start honez router after {max_attempts} attempts"
        )))
    }

    pub fn client_endpoint(&self) -> (&str, u16) {
        (self.client_config.host.as_str(), self.client_config.port)
    }

    /// Returns the complete locator used by this adapter's client session.
    /// Unlike [`client_endpoint`](Self::client_endpoint), this retains the
    /// transport protocol and can be persisted directly in daemon state.
    pub fn client_locator(&self) -> HonezEndpoint {
        HonezEndpoint::new(
            self.client_config.protocol,
            self.client_config.host.clone(),
            self.client_config.port,
        )
    }

    /// Builds a lock-free [`honezd::RouterHealthChecker`] bound to this adapter's router
    /// endpoint, for the router watchdog to probe liveness without holding the
    /// central messenger lock.
    #[cfg(feature = "router")]
    pub fn router_health_checker(&self) -> honezd::RouterHealthChecker {
        let probe_config = render_probe_config(
            self.client_config.protocol,
            &self.client_config.host,
            self.client_config.port,
            // Probe a `tls/` router over TLS using the same trust the adapter
            // holds; `None` for a plaintext router renders an unchanged config.
            self.client_config.tls.clone(),
        );
        honezd::RouterHealthChecker::new(probe_config)
    }

    /// Builds a lock-free [`honezd::RouterLinksProbe`] over this adapter's
    /// *managed* router: the bounded wait for the router's configured `connect`
    /// links (operator-pinned federation, an applied cloud upstream) to
    /// establish, run by the daemon before its boot-time presence check so the
    /// check sees the wired mesh instead of racing honezd's dials. `None` when
    /// there is nothing to wait for: no router, an external/adopted router
    /// (its config, and so its links, belong to the operator), or a managed
    /// config with no connect endpoints (the standalone default).
    #[cfg(feature = "router")]
    pub fn router_links_probe(&self) -> Option<honezd::RouterLinksProbe> {
        let honezd = self.honezd.as_ref()?;
        if honezd.is_external() {
            return None;
        }
        let probe_config = render_probe_config(
            self.client_config.protocol,
            &self.client_config.host,
            self.client_config.port,
            self.client_config.tls.clone(),
        );
        honezd::RouterLinksProbe::new(probe_config, &honezd.configured_connect_endpoints())
    }

    #[cfg(feature = "router")]
    pub fn router_is_adopted(&self) -> bool {
        self.honezd
            .as_ref()
            .is_some_and(honezd::HonezdFacade::is_adopted)
    }

    /// Whether the owned router runs under an operator-pinned `ZENOH_CONFIG`
    /// file rather than a config this adapter rendered. A pinned router's
    /// federation belongs to the operator, so the daemon reports it instead of
    /// claiming it. `false` for an external router and for an adapter that
    /// owns no router.
    #[cfg(feature = "router")]
    pub fn router_config_is_pinned(&self) -> bool {
        self.honezd
            .as_ref()
            .is_some_and(honezd::HonezdFacade::is_pinned)
    }

    #[cfg(feature = "router")]
    fn derive_client_config_from_honezd(
        honezd: &honezd::HonezdFacade,
        gossip: bool,
        buffer_sizes: SubscriberBufferSizes,
        tls: Option<TlsConfig>,
    ) -> HonezClientConfig {
        // Build the adapter session from the router endpoint carried by the
        // facade. `with_router` supplies a Peppy-managed router, while
        // `with_external_router` may supply a remote, operator-owned router.
        // `gossip` selects whether the session is a peer (direct links) or a
        // client (router relay). Both router constructors derive a
        // namespace-free session; callers apply workspace routing afterward
        // via [`Self::with_namespace`]. The readiness probe in
        // `start_router_ephemeral` builds its own client probe config.
        HonezClientConfig::new(
            honezd.honez_endpoint.protocol(),
            honezd.honez_endpoint.host(),
            honezd.honez_endpoint.port(),
            Vec::new(),
            gossip,
            buffer_sizes,
            tls,
        )
    }

    /// Applies a project namespace to this adapter's session. `None` leaves
    /// the session namespace-free. A session takes the namespace when it
    /// opens: a session that is open keeps the one it has, for its key
    /// expressions and for the proof of each signed call it makes or receives.
    /// To change the namespace, open a new session (the daemon rebuilds its
    /// whole generation).
    #[must_use]
    pub fn with_namespace(mut self, namespace: Option<Namespace>) -> Self {
        self.client_config.namespace = namespace;
        self
    }

    /// Sets how long each link of this adapter's session holds a message of a
    /// QoS profile that drops before it drops the message. A session takes
    /// the wait when it opens: a session that is open keeps the one it has.
    #[must_use]
    pub fn with_drop_wait(mut self, drop_wait: DropWait) -> Self {
        self.client_config.drop_wait = drop_wait;
        self
    }

    /// How long each link of the open session of this adapter holds a message
    /// of a QoS profile that drops: the wait the session opened with. `None`
    /// while no session is open.
    pub fn drop_wait(&self) -> Option<DropWait> {
        self.session.as_ref().map(|open| open.drop_wait)
    }
}

impl MessengerBackend for HonezAdapter {
    async fn start_session(&mut self) -> Result<()> {
        // The daemon's long-lived session uses a reconnecting config so it
        // re-establishes itself (and re-declares its subscriptions/queryables)
        // if the router is restarted under it, e.g. by the router watchdog.
        // Short-lived / CLI sessions keep the fail-fast default.
        let config = self.client_config.honez_config(self.reconnect_session);

        let session = honez::open(config)
            .await
            .map_err(|e| Error::BackendError(format!("Failed to create Honez session: {e}")))?;

        let mode = if self.client_config.gossip {
            "peer"
        } else {
            "client"
        };
        info!(
            "Honez {} session connected to {}://{}:{}",
            mode, &self.client_config.protocol, &self.client_config.host, &self.client_config.port
        );
        self.forget_topics_and_meters();
        self.session = Some(OpenSession {
            session: Arc::new(session),
            namespace: self.client_config.namespace.clone(),
            drop_wait: self.client_config.drop_wait,
        });
        Ok(())
    }

    async fn stop_session(&mut self) -> Result<()> {
        // A retaining publisher no handle holds undeclares while the session
        // is still open.
        self.forget_topics_and_meters();
        if let Some(OpenSession { session, .. }) = self.session.take() {
            // Close while honezd is still alive so the undeclare-face
            // messages reach the router. Drop's later close becomes a
            // no-op (primitives already taken), which is what keeps the
            // session's other Arc clones (e.g. HonezPublisher) from
            // spamming "Undefined face context" when they finally drop.
            if let Err(err) = session.close().await {
                tracing::warn!("Honez session close returned an error: {err}");
            }
        }
        Ok(())
    }

    async fn subscribe_topic(
        &self,
        recv: &TopicWireReceiver,
        qos: SubscriberQoS,
        retention: TopicRetention,
        buffer: TopicBuffer,
    ) -> Result<Subscription> {
        self.subscribe_keyexpr(
            HonezWireFormat::topic_subscribe(recv),
            qos,
            Buffering::Topic(buffer),
            Measured::Topic {
                drops_secondary: recv.drops_secondary_publishes(),
            },
            retention,
        )
        .await
    }

    async fn publish_topic(
        &mut self,
        sender: &TopicWireSender,
        payload: Payload,
        qos: PublisherQoS,
        is_primary: bool,
    ) -> Result<()> {
        let keyexpr = HonezWireFormat::topic_publish(sender);
        self.declared_topics().refuse_live_only(&keyexpr, qos)?;
        let stream = self.meters.kept_stream(&keyexpr);
        let route = PublishRoute::live(self.open_session()?, keyexpr, qos);
        stream
            .publish(is_primary, None, async |attachment| {
                route.put(payload.into_zbytes(), attachment).await
            })
            .await
    }

    async fn listen_service(&self, recv: &ServiceWireReceiver) -> Result<ServiceQueryable> {
        let open = self.opened()?;

        let (tx, rx) = flume::bounded::<IncomingRequest>(
            self.client_config
                .buffer_sizes
                .size_for(SubscriberQoS::Standard),
        );

        // One queryable per listen call: two for one address would
        // double-deliver each request via `QueryTarget::All`.
        let declare_keyexpr = HonezWireFormat::service_queryable_declare(recv);
        let recv_clone = recv.clone();
        let namespace = open.namespace().to_owned();
        // Probe replies are spawned onto the listener's runtime: the honez
        // callback runs on a honez worker thread that must not block, and
        // `listen_service` always executes inside the consumer's tokio
        // runtime, so the handle is available to capture here.
        let rt = tokio::runtime::Handle::current();
        let queryable = open
            .session
            .declare_queryable(&declare_keyexpr)
            .complete(true)
            .callback(move |query| {
                process_inbound_query(query, &recv_clone, &namespace, &tx, &rt);
            })
            .await
            .map_err(|e| Error::MessagingSessionError(e.to_string()))?;

        Ok(ServiceQueryable::new(rx, Box::new(queryable)))
    }

    async fn call_service(
        &self,
        sender: &ServiceWireSender,
        payload: Payload,
        kind: ServiceQueryKind,
        timeout: Option<std::time::Duration>,
    ) -> Result<ReplyStream> {
        let open = self.opened()?;
        let selector = HonezWireFormat::service_get_selector(sender);
        // Mandatory query attachment: carries the request kind (UserRequest
        // vs Probe), and the proof of a signed call. The producer refuses
        // queries with no attachment, so a caller without one sees
        // ServiceUnreachable instead of a request misclassified as a default.
        let (attachment, sent) = HonezWireFormat::service_get_selector_attachment(
            sender,
            open.namespace(),
            &selector,
            kind,
            &payload,
        );

        // The honez-side `.timeout(...)` is the query's wire lifetime, not
        // the caller's deadline; see `service_query_lifetime`.
        let timeout = service_query_lifetime(timeout);

        let (tx, rx) = tokio::sync::mpsc::channel::<ServiceReply>(
            self.client_config
                .buffer_sizes
                .size_for(SubscriberQoS::Standard),
        );

        // `try_send` (not `send`) because the callback runs synchronously on
        // a honez worker thread that we must not block. Two drop conditions
        // are tolerated here:
        //   1. receiver dropped: caller has the first valid reply and has
        //      released the `ReplyStream`; sibling producers' late replies
        //      go nowhere, which is intentional;
        //   2. channel full (capacity = the Standard subscriber buffer size):
        //      would only happen if the consumer's `poll_service` loop
        //      stalls for thousands of replies; in practice the consumer
        //      drains the channel as fast as honez fills it, so this branch
        //      is effectively unreachable. If it ever fires, the lost reply
        //      is acceptable: `QueryTarget::All` is best-effort fan-in, not
        //      a guaranteed-delivery API.
        // See the module-level "Why callback handlers, not FIFO" doc.
        open.session
            .get(&selector)
            .payload(payload.into_zbytes())
            .attachment(attachment)
            .target(honez::query::QueryTarget::All)
            .consolidation(honez::query::ConsolidationMode::None)
            .accept_replies(honez::query::ReplyKeyExpr::Any)
            .timeout(timeout)
            .callback(move |reply| {
                let sample = match reply.result() {
                    Ok(sample) => sample,
                    // Producers reply with samples only (a handler error rides
                    // in a sample's attachment), so an error reply is honez's
                    // own `Timeout`: the query's wire lifetime ended. The
                    // caller stopped waiting `LATE_REPLY_GRACE` earlier and
                    // has reported the outcome, and honez's routing layer
                    // warns about the expired query itself, so this is a
                    // diagnostic, not an event.
                    Err(err) => {
                        tracing::debug!(
                            reason = %String::from_utf8_lossy(&err.payload().to_bytes()),
                            "service query ended with a transport error reply"
                        );
                        return;
                    }
                };
                let key_expr = sample.key_expr().as_str();
                if tx.is_closed() {
                    tracing::trace!(
                        %key_expr,
                        "discarding service reply after caller stopped waiting"
                    );
                    return;
                }
                let zbytes = sample.payload().clone();
                let attachment_bytes = sample
                    .attachment()
                    .map_or_default(|z| z.to_bytes());
                let attachment = match ServiceReplyAttachment::decode(attachment_bytes.as_ref()) {
                    Ok(attachment) => attachment,
                    Err(err) => {
                        tracing::error!(%key_expr, %err, "dropping service reply with malformed attachment");
                        return;
                    }
                };
                match TopicMessage::from_zbytes(key_expr, zbytes) {
                    Ok(message) => {
                        let reply = ServiceReply::received(message, attachment, sent.as_deref());
                        let _ = tx.try_send(reply);
                    }
                    Err(err) => {
                        tracing::error!(%key_expr, %err, "failed to parse service reply keyexpr");
                    }
                }
            })
            .await
            .map_err(|e| Error::BackendError(e.to_string()))?;

        Ok(ReplyStream::new(rx, None))
    }

    async fn subscribe_action_feedback(
        &self,
        sender: &ActionWireSender,
        goal_id: &str,
        buffer: FeedbackBuffer,
    ) -> Result<Subscription> {
        // The feedback of a goal is published once, under the link_id slot
        // that its action is served under. So there are no secondaries to
        // drop, and a goal's feedback is not a topic the session measures.
        self.subscribe_keyexpr(
            HonezWireFormat::action_feedback_subscribe(sender, goal_id),
            // A feedback buffer takes its own bound, so the QoS tier, which
            // only sizes a topic's queue, plays no part.
            SubscriberQoS::Standard,
            Buffering::Feedback(buffer),
            Measured::Feedback,
            TopicRetention::LiveOnly,
        )
        .await
    }

    async fn declare_action_liveliness(
        &self,
        recv: &ActionWireReceiver,
    ) -> Result<LivelinessToken> {
        self.declare_liveliness_token(HonezWireFormat::action_liveliness_token(recv))
            .await
    }

    async fn watch_action_producer(&self, sender: &ActionWireSender) -> Result<LivelinessWatch> {
        self.watch_liveliness(HonezWireFormat::action_liveliness_watch(sender), |_| {
            Some(())
        })
        .await
    }

    async fn probe_action_producer(
        &self,
        sender: &ActionWireSender,
        timeout: std::time::Duration,
    ) -> Result<LivelinessProbe> {
        self.probe_liveliness(HonezWireFormat::action_liveliness_watch(sender), timeout)
            .await
    }

    async fn declare_client_presence(&self, client: &ClientPresence) -> Result<LivelinessToken> {
        self.declare_liveliness_token(HonezWireFormat::client_presence_token(client))
            .await
    }

    async fn watch_client_presence(&self, client: &ClientPresence) -> Result<LivelinessWatch> {
        self.watch_liveliness(HonezWireFormat::client_presence_token(client), |_| Some(()))
            .await
    }

    async fn probe_client_presence(
        &self,
        client: &ClientPresence,
        timeout: std::time::Duration,
    ) -> Result<LivelinessProbe> {
        self.probe_liveliness(HonezWireFormat::client_presence_token(client), timeout)
            .await
    }

    async fn declare_core_node_presence(
        &self,
        core_node: &Segment,
        instance_id: &Segment,
    ) -> Result<LivelinessToken> {
        self.declare_liveliness_token(HonezWireFormat::core_node_presence_token(
            core_node,
            instance_id,
        ))
        .await
    }

    async fn watch_core_node_presence(
        &self,
        core_node: Option<&Segment>,
    ) -> Result<LivelinessWatch<CoreNodePresence>> {
        self.watch_liveliness(
            HonezWireFormat::core_node_presence_filter(PresenceScope::Session, core_node),
            |sample| {
                let keyexpr = sample.key_expr().as_str();
                if let Ok(presence) =
                    HonezWireFormat::parse_core_node_presence(PresenceScope::Session, keyexpr)
                {
                    Some(presence)
                } else {
                    tracing::error!(%keyexpr, "failed to parse core-node presence keyexpr");
                    None
                }
            },
        )
        .await
    }

    async fn list_core_node_presence(
        &self,
        scope: PresenceScope<'_>,
        core_node: Option<&Segment>,
        timeout: std::time::Duration,
    ) -> Result<CoreNodePresenceList> {
        let session = self.open_session()?;
        let keyexpr = HonezWireFormat::core_node_presence_filter(scope, core_node);
        // Owned so the `'static` reply callback can strip exactly the prefix
        // the selector above wrote.
        let namespace = scope.to_namespace();
        // Use a callback rather than Honez's default FIFO handler (see the
        // module-level rationale). The callback-owned sender is dropped when
        // the query finalizes (at the latest after `timeout`), ending the
        // returned enumeration's `collect` after every reply was delivered.
        // Only issuance is awaited here, so callers can release any shared
        // lock before collecting.
        let (tx, rx) = flume::unbounded::<Result<CoreNodePresence>>();
        session
            .liveliness()
            .get(&keyexpr)
            .timeout(timeout)
            .callback(move |reply| {
                let scope = PresenceScope::from_namespace(namespace.as_ref());
                let presence = reply
                    .into_result()
                    .map_err(|err| Error::BackendError(err.to_string()))
                    .and_then(|sample| {
                        HonezWireFormat::parse_core_node_presence(scope, sample.key_expr().as_str())
                            .map_err(Into::into)
                    });
                let _ = tx.send(presence);
            })
            .await
            .map_err(|e| Error::MessagingSessionError(e.to_string()))?;
        Ok(CoreNodePresenceList::new(rx))
    }

    async fn start_router(&mut self) -> Result<()> {
        #[cfg(feature = "router")]
        {
            let health_checker = self.router_health_checker();
            let honezd = self
                .honezd
                .as_mut()
                .ok_or(Error::HonezDConfigurationNotFound)?;
            if honezd.is_external() {
                let ep = &honezd.honez_endpoint;
                if !honezd
                    .router_endpoint_reachable(ADOPTION_PROBE_TIMEOUT)
                    .await
                {
                    return Err(Error::BackendError(format!(
                        "external Honez router endpoint `{ep}` is not accepting TCP connections; \
                         start the router at that endpoint or configure peppy to manage honezd"
                    )));
                }
                if !health_checker
                    .is_router_responsive(ADOPTION_PROBE_TIMEOUT)
                    .await
                {
                    return Err(Error::BackendError(format!(
                        "external Honez router endpoint `{ep}` accepts TCP connections, but is not \
                         a responsive Honez router; verify the configured endpoint"
                    )));
                }
                honezd.adopt_external_router();
                return Ok(());
            }
            honezd.start_router().await?;
            Ok(())
        }
        // Client-only build: router management was not compiled in.
        #[cfg(not(feature = "router"))]
        {
            Err(Error::HonezDConfigurationNotFound)
        }
    }

    async fn stop_router(&mut self) -> Result<()> {
        #[cfg(feature = "router")]
        {
            let honezd = self
                .honezd
                .as_mut()
                .ok_or(Error::HonezDConfigurationNotFound)?;
            honezd.stop_router_async().await
        }
        // Client-only build: router management was not compiled in.
        #[cfg(not(feature = "router"))]
        {
            Err(Error::HonezDConfigurationNotFound)
        }
    }

    fn get_host(&self) -> SocketAddr {
        let host = &self.client_config.host;
        let port = self.client_config.port;
        // Honez locators bracket IPv6 literals (`tcp/[::1]:7448`), while
        // `IpAddr::from_str` expects the bare address, so the brackets come
        // off before parsing. `client_locator()` is the complete endpoint,
        // protocol included.
        let ip = unbracket_host(host)
            .parse()
            .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        SocketAddr::new(ip, port)
    }
}

impl HonezAdapter {
    /// Pre-bind a per-topic publisher for `sender`. Its `publish` is
    /// independent of the `Arc<Mutex<Messenger>>` global lock.
    pub fn declare_topic_publisher(
        &self,
        sender: &TopicWireSender,
        qos: PublisherQoS,
        retention: TopicRetention,
    ) -> Result<HonezPublisher> {
        self.declare_publisher_keyexpr(HonezWireFormat::topic_publish(sender), qos, retention)
    }

    /// Forgets the topic of `sender`, see
    /// [`Messenger::forget_topic`](crate::Messenger::forget_topic).
    pub fn forget_topic(&self, sender: &TopicWireSender) {
        self.declared_topics()
            .forget(&HonezWireFormat::topic_publish(sender));
    }

    /// Pre-bind a per-goal action-feedback publisher.
    pub fn declare_action_feedback_publisher(
        &self,
        recv: &ActionWireReceiver,
        goal_id: &str,
        qos: PublisherQoS,
    ) -> Result<HonezPublisher> {
        let session = self.open_session()?;
        Ok(HonezPublisher {
            route: PublishRoute::live(
                session,
                HonezWireFormat::action_feedback_publish(recv, goal_id),
                qos,
            ),
            // A goal's feedback is not a topic: no snapshot lists its stream.
            stream: self.meters.unlisted_stream(),
        })
    }

    fn declare_publisher_keyexpr(
        &self,
        topic: String,
        qos: PublisherQoS,
        retention: TopicRetention,
    ) -> Result<HonezPublisher> {
        let session = self.open_session()?;
        let declared = self
            .declared_topics()
            .declare(&topic, retention, qos, |depth| {
                declare_retaining_publisher(session, &topic, depth, qos)
            })?;
        let stream = self.meters.declared_stream(&topic);
        let route = match declared {
            Some(publisher) => PublishRoute::Retaining(publisher),
            None => PublishRoute::live(session, topic, qos),
        };
        Ok(HonezPublisher { route, stream })
    }

    /// What the session measures of its topics. The handle reads the
    /// measurements of the open session at any time, with no call to the
    /// adapter.
    pub fn topic_meters(&self) -> TopicMeters {
        self.meters.clone()
    }

    /// The session that is open, with the settings it opened with.
    fn opened(&self) -> Result<&OpenSession> {
        self.session
            .as_ref()
            .ok_or_else(Error::session_not_initialized)
    }

    fn open_session(&self) -> Result<&Arc<honez::Session>> {
        self.opened().map(|open| &open.session)
    }

    fn declared_topics(
        &self,
    ) -> std::sync::MutexGuard<'_, DeclaredTopics<Arc<RetainingPublisher>>> {
        self.declared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Forgets the topics the session declared and what it measured of its
    /// topics, as a session does when it starts and when it stops.
    fn forget_topics_and_meters(&mut self) {
        self.declared
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.meters.clear();
    }

    /// Waits until a subscriber whose key expression matches `keyexpr` is known
    /// to this session, or `timeout` elapses; returns whether a match was seen.
    ///
    /// Peer-mode gossip discovery is not instantaneous, so a freshly-connected
    /// publisher may not yet know about an existing subscriber and would drop
    /// its first send. Awaiting Honez's matching status (event-driven via the
    /// matching listener) makes that first reliable send deterministic. A
    /// short-lived publisher is declared purely to observe matching; the publish
    /// path itself is unchanged.
    pub async fn wait_for_matching_subscriber(
        &self,
        keyexpr: &str,
        timeout: std::time::Duration,
    ) -> Result<bool> {
        self.subscriber_match_wait(keyexpr.to_string())?
            .resolve(timeout)
            .await
    }

    /// Snapshot a detached [`SubscriberMatchWait`] for `keyexpr`. Cheap and
    /// non-blocking (clones the session handle); the wait itself happens in
    /// [`SubscriberMatchWait::resolve`], so callers sharing the adapter behind
    /// a lock can release it before waiting out the timeout (mirrors
    /// [`LivelinessProbe`]).
    fn subscriber_match_wait(&self, keyexpr: String) -> Result<SubscriberMatchWait> {
        let session = self.open_session()?;
        Ok(SubscriberMatchWait {
            session: Arc::clone(session),
            keyexpr,
        })
    }

    /// Shared body of the liveliness probes: is a token that matches
    /// `keyexpr` present? Only the issuance of the query is awaited.
    async fn probe_liveliness(
        &self,
        keyexpr: String,
        timeout: std::time::Duration,
    ) -> Result<LivelinessProbe> {
        let session = self.open_session()?;
        // The callback closure owns `tx`; honez drops it when the query
        // finalizes (at the latest after `timeout`), so the probe's
        // `resolve` observes `Disconnected` exactly when the query
        // completed with no matching token. Only issuance is awaited here.
        let (tx, rx) = flume::bounded::<()>(1);
        session
            .liveliness()
            .get(&keyexpr)
            .timeout(timeout)
            .callback(move |reply| {
                if reply.result().is_ok() {
                    let _ = tx.try_send(());
                }
            })
            .await
            .map_err(|e| Error::MessagingSessionError(e.to_string()))?;
        Ok(LivelinessProbe::new(rx))
    }

    /// Shared body of the liveliness declaration methods: token keyexprs
    /// differ per domain (action producers, core-node presence), the
    /// declaration mechanics don't.
    async fn declare_liveliness_token(&self, keyexpr: String) -> Result<LivelinessToken> {
        let session = self.open_session()?;
        let token = session
            .liveliness()
            .declare_token(keyexpr)
            .await
            .map_err(|e| Error::MessagingSessionError(e.to_string()))?;
        Ok(LivelinessToken::new(Box::new(token)))
    }

    /// Shared body of the liveliness watch methods. `extract` pulls the
    /// event value out of a sample (action watches carry `()`, presence
    /// watches parse the token key), returning `None` to drop the sample.
    ///
    /// The channel is unbounded: liveliness transitions are rare (producer
    /// restarts, router flaps) and the callback runs on a honez worker
    /// thread that must never block. See the module-level "Why callback
    /// handlers, not FIFO" doc. `history(true)` replays a token that was
    /// declared before this watch existed as an initial PUT, so "already
    /// alive" and "came alive" are observed identically.
    async fn watch_liveliness<T: Send + 'static>(
        &self,
        keyexpr: String,
        extract: impl Fn(&Sample) -> Option<T> + Send + Sync + 'static,
    ) -> Result<LivelinessWatch<T>> {
        let session = self.open_session()?;
        let (tx, rx) = flume::unbounded::<LivelinessEvent<T>>();
        let subscriber = session
            .liveliness()
            .declare_subscriber(&keyexpr)
            .history(true)
            .callback(move |sample| {
                let Some(value) = extract(&sample) else {
                    return;
                };
                let event = match sample.kind() {
                    SampleKind::Put => LivelinessEvent::Alive(value),
                    SampleKind::Delete => LivelinessEvent::Gone(value),
                };
                let _ = tx.send(event);
            })
            .await
            .map_err(|e| Error::MessagingSessionError(e.to_string()))?;
        Ok(LivelinessWatch::new(rx, Box::new(subscriber)))
    }

    /// [`wait_for_matching_subscriber`](Self::wait_for_matching_subscriber) for a
    /// topic, building the publish key expression from `sender`.
    pub async fn wait_for_topic_subscriber(
        &self,
        sender: &TopicWireSender,
        timeout: std::time::Duration,
    ) -> Result<bool> {
        self.topic_subscriber_wait(sender)?.resolve(timeout).await
    }

    /// Waits until this session knows a queryable whose key expression
    /// includes the key expression of the queryable that `receiver` declares,
    /// or `timeout` elapses; returns whether it saw one. The queryable of
    /// `receiver` counts, and so does a producer whose wildcards cover it.
    ///
    /// The service sibling of
    /// [`wait_for_topic_subscriber`](Self::wait_for_topic_subscriber): a
    /// session learns the queryables of other sessions through discovery, so
    /// a call made before then finds no producer. A call reaches each
    /// queryable whose key expression intersects its selector, while
    /// [`wait_for_matching_queryable`](Self::wait_for_matching_queryable)
    /// counts only a queryable whose key expression includes the one it
    /// waits on. So the wait is on the key expression of the queryable
    /// itself, and not on the selector of a call, whose wildcards no
    /// queryable includes.
    pub async fn wait_for_service_queryable(
        &self,
        receiver: &ServiceWireReceiver,
        timeout: std::time::Duration,
    ) -> Result<bool> {
        self.wait_for_matching_queryable(
            &HonezWireFormat::service_queryable_declare(receiver),
            timeout,
        )
        .await
    }

    /// Waits until this session knows a queryable whose key expression
    /// includes `keyexpr`, or `timeout` elapses; returns whether it saw one.
    ///
    /// The queryable sibling of
    /// [`wait_for_matching_subscriber`](Self::wait_for_matching_subscriber).
    /// Honez's matching status of a querier reports the event, and it counts
    /// only a queryable whose key expression includes the querier's. A
    /// short-lived querier is declared purely to observe matching; a call
    /// does not use it.
    pub async fn wait_for_matching_queryable(
        &self,
        keyexpr: &str,
        timeout: std::time::Duration,
    ) -> Result<bool> {
        let querier = self
            .open_session()?
            .declare_querier(keyexpr.to_string())
            .target(honez::query::QueryTarget::All)
            .await
            .map_err(|e| Error::MessagingSessionError(e.to_string()))?;
        wait_until_matching(&querier, timeout).await
    }

    /// `subscriber_match_wait` for a topic,
    /// building the publish key expression from `sender`.
    pub fn topic_subscriber_wait(&self, sender: &TopicWireSender) -> Result<SubscriberMatchWait> {
        self.subscriber_match_wait(HonezWireFormat::topic_publish(sender))
    }

    async fn subscribe_keyexpr(
        &self,
        keyexpr: String,
        qos: SubscriberQoS,
        buffering: Buffering,
        measured: Measured,
        retention: TopicRetention,
    ) -> Result<Subscription> {
        let (sink, rx) = subscription_channel(
            &keyexpr,
            queue_capacity(self.client_config.buffer_sizes.size_for(qos), retention),
            buffering,
        );
        let (intake, listed_meter) = self.meters.intake(&keyexpr, measured, retention, &sink);

        let session = self.open_session()?;

        // The callback runs on honez's reception thread. A full backpressure
        // buffer blocks that thread until the reader takes a message, so the
        // stall reaches the publisher; a keep-latest topic buffer and a goal's
        // feedback stream never block it. See `subscription_buffer` and the
        // module-level "Why callback handlers, not FIFO" doc.
        let subscriber = session
            .declare_subscriber(&keyexpr)
            .callback(move |sample| {
                let SampleFields {
                    key_expr,
                    payload,
                    attachment,
                    ..
                } = sample.into();
                let key_expr = key_expr.as_str();
                // The message is counted when it arrives, before it waits for
                // room in the buffer.
                let attachment = attachment.as_ref().map(ZBytes::to_bytes);
                let attachment = ReadAttachment::read(attachment.as_deref());
                if !intake.takes(key_expr, attachment) {
                    return;
                }
                match TopicMessage::from_zbytes(key_expr, payload) {
                    Ok(message) => sink.deliver(message.in_turn(attachment.turn())),
                    Err(err) => {
                        tracing::error!(
                            %key_expr,
                            %err,
                            "Failed to build ResponseMessage from sample"
                        );
                    }
                }
            });
        // A retaining topic's subscriber first asks each publisher for the
        // messages it keeps, and asks again when a publisher appears later.
        // The replayed messages pass through the callback above.
        let TopicRetention::Latest { depth } = retention else {
            let subscriber = subscriber
                .await
                .map_err(|e| Error::MessagingSessionError(e.to_string()))?;
            return Ok(Subscription::new(rx, Box::new((subscriber, listed_meter))));
        };
        // The subscriber orders retained and live messages by timestamp, per
        // publishing session, so it reads the retained messages of one key per
        // session. The order holds while the clocks of the machines on the
        // path agree to within 500 ms, the bound past which a hop stamps a
        // message again.
        let subscriber = subscriber
            .history(
                HistoryConfig::default()
                    .max_samples(depth.get())
                    .detect_late_publishers(),
            )
            .await
            .map_err(|e| Error::MessagingSessionError(e.to_string()))?;
        Ok(Subscription::new(rx, Box::new((subscriber, listed_meter))))
    }
}

/// The session's publisher for one retaining topic. Each put runs under the
/// order of the key's `PublishStream`: a message takes its timestamp, enters
/// the cache and goes out before the next one starts, so the cache and every
/// subscriber end on the same newest message.
#[derive(Debug)]
struct RetainingPublisher {
    publisher: AdvancedPublisher<'static>,
}

/// Declares the publisher of a retaining topic. It keeps its newest `depth`
/// messages and serves them to subscribers that join later, under the topic's
/// own QoS.
fn declare_retaining_publisher(
    session: &honez::Session,
    topic: &str,
    depth: RetentionDepth,
    qos: PublisherQoS,
) -> Result<Arc<RetainingPublisher>> {
    let qos = HonezQoS::from(qos);
    let replies = RepliesConfig::default()
        .congestion_control(qos.congestion_control)
        .priority(qos.priority)
        .express(qos.express);
    session
        .declare_publisher(topic.to_string())
        .congestion_control(qos.congestion_control)
        .priority(qos.priority)
        .express(qos.express)
        .cache(
            CacheConfig::default()
                .max_samples(depth.get())
                .replies_config(replies),
        )
        .publisher_detection()
        .wait()
        .map(|publisher| Arc::new(RetainingPublisher { publisher }))
        .map_err(|e| Error::PublisherCreationError(e.to_string()))
}

/// Per-query inbound handler. Parses the selector, verifies that its
/// `link_id` slot is one that the producer answers
/// (`ParsedInboundQuery::claims`), builds an [`IncomingRequest`] with a
/// [`ResponseToken::Honez`] (carrying the concrete reply keyexpr) and pushes
/// it onto `tx`.
///
/// The parser also re-validates concrete target core / instance slots against
/// this receiver. That is defensive: Honez's matcher should already have
/// filtered them out, but a stale peer-routing view must not let a pinned
/// action goal run on a sibling instance or endpoint. Queries for another
/// `link_id` slot are dropped silently for the same reason.
///
/// This runs inside honez's reception callback, so the function is sync:
/// `flume::Sender::send` blocks the honez worker thread when the buffer is
/// full so peppylib applies backpressure rather than losing requests, and
/// returns `Err` (silently ignored) only when the consumer has dropped the
/// `ServiceQueryable`.
fn process_inbound_query(
    query: honez::query::Query,
    recv: &ServiceWireReceiver,
    namespace: &str,
    tx: &flume::Sender<IncomingRequest>,
    rt: &tokio::runtime::Handle,
) {
    let attachment_bytes = query.attachment().map_or_default(|z| z.to_bytes());
    let parsed = match HonezWireFormat::parse_inbound_query(
        recv,
        query.key_expr().as_str(),
        attachment_bytes.as_ref(),
    ) {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!(
                query_keyexpr = %query.key_expr().as_str(),
                %err,
                "failed to parse inbound service query selector",
            );
            return;
        }
    };

    if !parsed.claims(recv) {
        tracing::trace!(
            query_keyexpr = %query.key_expr().as_str(),
            parsed_link_id = %parsed.link_id,
            "dropping an inbound query for another link_id slot",
        );
        return;
    }

    let reply_keyexpr =
        HonezWireFormat::service_reply_keyexpr(recv, &parsed.caller_core, &parsed.caller_inst);
    // honez removes the namespace of the session from the key expression of
    // an inbound query, so this is the selector that its caller built.
    let key_expr = query.key_expr().as_str().to_owned();

    let payload = match query.payload() {
        Some(zb) => Payload::from_zbytes(zb.clone()),
        None => Payload::from_bytes(bytes::Bytes::new()),
    };

    let token = ResponseToken::Honez(HonezResponseToken::new(query, reply_keyexpr));

    // Probes (liveness, discovery, benchmark sized-probes) are answered
    // right here in the dispatch path and never reach the endpoint channel:
    // the endpoint's recv loop only runs while the producer task is parked
    // in it, so answering there would starve discovery whenever user code
    // is executing a handler or goal. The reply MUST be Response-kind
    // (never Ack): the consumer's discover-then-pin loop pins identity
    // off the first non-Ack reply. The reply is spawned (not awaited):
    // this callback runs on a honez worker thread that must not block.
    if parsed.kind == ServiceQueryKind::Probe {
        let response = crate::probe::probe_response_body(payload.as_bytes().as_ref());
        rt.spawn(async move {
            if let Err(err) = token.respond_response(Payload::from_bytes(response)).await {
                tracing::warn!(%err, "failed to publish probe response");
            }
        });
        return;
    }

    let request = IncomingRequest {
        payload,
        kind: parsed.kind,
        caller_core: parsed.caller_core,
        caller_inst: parsed.caller_inst,
        key_expr,
        namespace: namespace.to_owned(),
        proof: parsed.proof,
        token,
    };

    let _ = tx.send(request);
}

/// Honez-side per-topic publisher returned by
/// [`HonezAdapter::declare_topic_publisher`]. Its `publish` takes no adapter
/// lock.
#[derive(Debug)]
pub struct HonezPublisher {
    route: PublishRoute,
    /// Numbers and counts the messages of the publish key, in the order they
    /// go out.
    stream: Arc<PublishStream>,
}

#[derive(Debug)]
enum PublishRoute {
    /// A live-only topic: each publish is one `session.put()`, and no Honez
    /// publisher is declared.
    Live {
        session: Arc<honez::Session>,
        topic: String,
        qos: HonezQoS,
    },
    /// A retaining topic: the session's one publisher for the key, which
    /// keeps its newest messages for subscribers that join later.
    Retaining(Arc<RetainingPublisher>),
}

impl PublishRoute {
    /// The route of a live-only key: each publish is one `session.put()`.
    fn live(session: &Arc<honez::Session>, topic: String, qos: PublisherQoS) -> Self {
        Self::Live {
            session: Arc::clone(session),
            topic,
            qos: HonezQoS::from(qos),
        }
    }

    /// Puts one message on the wire with `attachment`.
    async fn put(&self, payload: ZBytes, attachment: TopicAttachment) -> Result<()> {
        let attachment = ZBytes::from(attachment.encode());
        let published = match self {
            Self::Live {
                session,
                topic,
                qos,
            } => {
                session
                    .put(topic, payload)
                    .attachment(attachment)
                    .congestion_control(qos.congestion_control)
                    .priority(qos.priority)
                    .express(qos.express)
                    .await
            }
            Self::Retaining(retaining) => {
                retaining
                    .publisher
                    .put(payload)
                    .attachment(attachment)
                    .await
            }
        };
        published.map_err(|e| Error::PublishError {
            topic: e.to_string(),
        })
    }
}

/// The role of a node in the honez network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeRole {
    Router,
    Peer,
    Client,
}

impl From<honez::config::WhatAmI> for NodeRole {
    fn from(whatami: honez::config::WhatAmI) -> Self {
        match whatami {
            honez::config::WhatAmI::Router => Self::Router,
            honez::config::WhatAmI::Peer => Self::Peer,
            honez::config::WhatAmI::Client => Self::Client,
        }
    }
}

/// The id of a node in the honez network (its zid). Only honez gives one:
/// [`HonezAdapter::session_id`] for the open session, and [`LinkedNode::id`]
/// for a node that a session holds a link to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(honez::session::ZenohId);

impl std::fmt::Display for NodeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// A node that a session holds a transport link to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedNode {
    /// The id of the node's session, as [`HonezAdapter::session_id`] gives it.
    pub id: NodeId,
    pub role: NodeRole,
}

/// A transport link of a session that opened or closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkEvent {
    Opened(LinkedNode),
    Closed(LinkedNode),
}

/// The watch of the transport links of a session, issued by
/// [`HonezAdapter::watch_links`]. Dropping it ends the watch.
#[derive(Debug)]
pub struct LinkWatch {
    pub rx: flume::Receiver<LinkEvent>,
    _guard: Guard,
}

/// In-flight wait for a matching subscriber, issued by
/// [`HonezAdapter::topic_subscriber_wait`]. Owns its session handle, so
/// [`resolve`](Self::resolve) runs detached from the adapter and callers can
/// release any shared adapter lock before waiting out the timeout, the same
/// issue-then-resolve split as
/// [`LivelinessProbe`].
#[derive(Debug)]
pub struct SubscriberMatchWait {
    session: Arc<honez::Session>,
    keyexpr: String,
}

impl SubscriberMatchWait {
    /// Waits until a subscriber whose key expression matches is known to the
    /// session, or `timeout` elapses; returns whether a match was seen.
    pub async fn resolve(self, timeout: std::time::Duration) -> Result<bool> {
        let publisher = self
            .session
            .declare_publisher(self.keyexpr)
            .await
            .map_err(|e| Error::MessagingSessionError(e.to_string()))?;
        wait_until_matching(&publisher, timeout).await
    }
}

/// A honez entity with a matching status: a publisher matches subscribers, a
/// querier matches queryables.
trait MatchingStatusSource {
    /// Whether the entity matches now.
    async fn is_matching(&self) -> Result<bool>;

    /// A listener of each change of the matching status.
    async fn matching_changes(
        &self,
    ) -> Result<MatchingListener<FifoChannelHandler<MatchingStatus>>>;
}

/// Implements [`MatchingStatusSource`] for each honez entity that it names.
/// honez gives a publisher and a querier the same `matching_status` and
/// `matching_listener` methods, and no trait over them.
macro_rules! matching_status_source {
    ($($entity:ty),+ $(,)?) => {$(
        impl MatchingStatusSource for $entity {
            async fn is_matching(&self) -> Result<bool> {
                self.matching_status()
                    .await
                    .map(|status| status.matching())
                    .map_err(|e| Error::BackendError(e.to_string()))
            }

            async fn matching_changes(
                &self,
            ) -> Result<MatchingListener<FifoChannelHandler<MatchingStatus>>> {
                self.matching_listener()
                    .await
                    .map_err(|e| Error::BackendError(e.to_string()))
            }
        }
    )+};
}

matching_status_source!(honez::pubsub::Publisher<'_>, honez::query::Querier<'_>);

/// Waits until `source` matches, or `timeout` elapses; returns whether a
/// match was seen.
async fn wait_until_matching(
    source: &impl MatchingStatusSource,
    timeout: std::time::Duration,
) -> Result<bool> {
    if source.is_matching().await? {
        return Ok(true);
    }
    // Subscribe to changes, then re-check once: this closes the race where a
    // match appears between the first query and the listener being installed.
    let listener = source.matching_changes().await?;
    if source.is_matching().await? {
        return Ok(true);
    }

    let matched = tokio::time::timeout(timeout, async {
        loop {
            match listener.recv_async().await {
                Ok(status) if status.matching() => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
    })
    .await
    .unwrap_or(false);
    Ok(matched)
}

impl HonezPublisher {
    pub(crate) async fn publish(&self, payload: bytes::Bytes, turn: Option<TurnId>) -> Result<()> {
        // A pre-bound publisher has one keyexpr, so each publish is the only
        // one of its emit and is marked primary.
        self.stream
            .publish(true, turn, async |attachment| {
                self.route.put(ZBytes::from(payload), attachment).await
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::honez_config::{HARNESS_DROP_WAIT, honez_wait_before_drop, wait_before_drop_in};
    #[cfg(feature = "router")]
    use std::net::{TcpListener, TcpStream};

    /// The router listens on the port while the socket still holds it, so the
    /// port is free for another process at no moment in between.
    /// `TcpListener::bind` sets `SO_REUSEADDR` on Unix, as honez does.
    #[cfg(feature = "router")]
    #[tokio::test]
    async fn a_picked_port_refuses_connections_until_the_router_listens_on_it() {
        for (router_host, held_on_macos) in [("127.0.0.1", true), ("0.0.0.0", false)] {
            let (port, held) = hold_ephemeral_port(router_host).expect("a free port");
            assert_eq!(
                held.is_some(),
                cfg!(target_os = "linux") || held_on_macos,
                "{router_host}"
            );
            let refused = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap_err();
            assert_eq!(
                refused.kind(),
                std::io::ErrorKind::ConnectionRefused,
                "{router_host}: {refused}"
            );

            let _router = TcpListener::bind((router_host, port)).expect("the router listens");
            TcpStream::connect((Ipv4Addr::LOCALHOST, port)).expect("the router answers");
        }
    }

    #[cfg(feature = "router")]
    #[test]
    fn only_a_wildcard_host_listens_on_every_address() {
        for host in ["0.0.0.0", "::", "[::]"] {
            assert!(listens_on_every_address(host), "{host}");
        }
        for host in ["127.0.0.1", "192.0.2.1", "[::1]", "localhost"] {
            assert!(!listens_on_every_address(host), "{host}");
        }
    }

    /// The value the rendered `config` holds under `key`, as JSON text.
    fn rendered(config: &honez::config::Config, key: &str) -> String {
        config.get_json(key).expect("a key of the rendered config")
    }

    /// The settings of a session seeded by `127.0.0.1:7448` alone, with the
    /// default buffers and no TLS.
    fn loopback_client_config(gossip: bool) -> HonezClientConfig {
        HonezClientConfig::new(
            HonezNetProtocol::Tcp,
            "127.0.0.1",
            7448,
            Vec::new(),
            gossip,
            SubscriberBufferSizes::default(),
            None,
        )
    }

    #[test]
    fn client_config_rewrites_wildcard_host_and_defaults_the_seed() {
        // `0.0.0.0` must be rewritten to a connectable loopback host, and an
        // empty seed list falls back to the single `host:port` endpoint.
        let config = HonezClientConfig::new(
            HonezNetProtocol::Tcp,
            "0.0.0.0",
            7448,
            Vec::new(),
            true,
            SubscriberBufferSizes::default(),
            None,
        );
        assert_eq!(config.host, "127.0.0.1");
        assert_eq!(config.seed_peers, vec!["tcp/127.0.0.1:7448".to_string()]);
        assert!(config.gossip);
    }

    #[test]
    fn client_config_honors_an_explicit_seed_list_and_buffer_sizes() {
        let cfg = HonezClientConfig::new(
            HonezNetProtocol::Tcp,
            "127.0.0.1",
            7448,
            vec!["tcp/10.0.0.2:7448".to_string()],
            false,
            SubscriberBufferSizes {
                standard: 64,
                high_throughput: 4096,
            },
            None,
        );
        assert_eq!(cfg.seed_peers, vec!["tcp/10.0.0.2:7448".to_string()]);
        assert!(!cfg.gossip);
        assert_eq!(cfg.buffer_sizes.standard, 64);
        assert_eq!(cfg.buffer_sizes.high_throughput, 4096);
    }

    #[test]
    fn client_config_renders_a_listening_gossip_peer_or_a_plain_client() {
        let render = |gossip| loopback_client_config(gossip).honez_config(false);

        // A gossip peer dials the seed and listens on a wildcard port of its
        // own, so other peers can link to it directly.
        let peer = render(true);
        assert_eq!(rendered(&peer, "mode"), r#""peer""#);
        assert_eq!(
            rendered(&peer, "connect/endpoints"),
            r#"["tcp/127.0.0.1:7448"]"#
        );
        assert_eq!(
            rendered(&peer, "listen/endpoints"),
            r#"{"peer":["tcp/0.0.0.0:0"]}"#
        );
        assert_eq!(rendered(&peer, "scouting/gossip/enabled"), "true");
        assert_eq!(rendered(&peer, "id"), "null");

        // A plain client dials the seed and keeps Honez's default listen
        // endpoints, which a client does not bind.
        let client = render(false);
        assert_eq!(rendered(&client, "mode"), r#""client""#);
        assert_eq!(
            rendered(&client, "connect/endpoints"),
            r#"["tcp/127.0.0.1:7448"]"#
        );
        assert_eq!(
            rendered(&client, "listen/endpoints"),
            rendered(&honez::config::Config::default(), "listen/endpoints")
        );
        assert_eq!(rendered(&client, "scouting/gossip/enabled"), "false");
        assert_eq!(rendered(&client, "id"), "null");
    }

    /// A session opens with the wait and the namespace it was given, the
    /// first time and each time it connects again, in whichever order the two
    /// were set. A session that was given no wait keeps honez's own.
    #[test]
    fn an_adapter_renders_its_drop_wait_and_namespace_each_time_its_session_opens() {
        let namespace =
            Namespace::parse("550e8400-e29b-41d4-a716-446655440000").expect("a valid namespace");
        let adapter = || {
            HonezAdapter::connect_to(HonezNetProtocol::Tcp, "127.0.0.1", 7448)
                .expect("build a client adapter")
        };
        let harness_wait = HARNESS_DROP_WAIT.as_micros().to_string();
        let honez_wait = honez_wait_before_drop();
        assert_ne!(harness_wait, honez_wait);

        let wait_first = adapter()
            .with_drop_wait(DropWait::Harness)
            .with_namespace(Some(namespace.clone()));
        let namespace_first = adapter()
            .with_namespace(Some(namespace.clone()))
            .with_drop_wait(DropWait::Harness);
        for adapter in [wait_first, namespace_first] {
            for reconnect in [false, true] {
                let config = adapter.client_config.honez_config(reconnect);
                assert_eq!(wait_before_drop_in(&config), harness_wait);
                assert_eq!(
                    rendered(&config, "namespace"),
                    format!("\"{}\"", namespace.as_str())
                );
            }
        }

        let deployed = adapter();
        for reconnect in [false, true] {
            let config = deployed.client_config.honez_config(reconnect);
            assert_eq!(wait_before_drop_in(&config), honez_wait);
        }
    }

    /// A router that peppy starts gets the wait it was given in the config
    /// file that honezd reads, and the session of its adapter gets the same
    /// wait. Building the adapter writes the file and starts no process.
    #[cfg(feature = "router")]
    #[test]
    fn a_managed_router_and_its_session_take_the_drop_wait_they_were_given() {
        let config_of_router_and_session = |drop_wait| {
            let adapter = HonezAdapter::with_managed_router(
                HonezNetProtocol::Tcp,
                "127.0.0.1",
                7448,
                true,
                SubscriberBufferSizes::default(),
                Vec::new(),
                None,
                &RouterId::generate(),
                drop_wait,
            )
            .expect("build an adapter that manages a router");
            assert!(
                !adapter.router_config_is_pinned(),
                "the test renders the router config: run it with no ZENOH_CONFIG"
            );
            let router_config_path = adapter
                .honezd
                .as_ref()
                .and_then(honezd::HonezdFacade::managed_config_path)
                .expect("a managed router has a config file");
            let router_config = honez::config::Config::from_file(router_config_path)
                .expect("honez reads the config file of the router");
            (router_config, adapter.client_config.honez_config(false))
        };

        let (router, session) = config_of_router_and_session(DropWait::Harness);
        let harness_wait = HARNESS_DROP_WAIT.as_micros().to_string();
        assert_eq!(wait_before_drop_in(&router), harness_wait, "the router");
        assert_eq!(wait_before_drop_in(&session), harness_wait, "the session");

        let (router, session) = config_of_router_and_session(DropWait::Deployed);
        let honez_wait = honez_wait_before_drop();
        assert_eq!(wait_before_drop_in(&router), honez_wait, "the router");
        assert_eq!(wait_before_drop_in(&session), honez_wait, "the session");
    }

    /// An adapter reports no wait while no session is open: the wait belongs
    /// to a session, and the adapter opened none.
    #[test]
    fn an_adapter_with_no_open_session_reports_no_drop_wait() {
        let adapter = HonezAdapter::connect_to(HonezNetProtocol::Tcp, "127.0.0.1", 7448)
            .expect("build a client adapter")
            .with_drop_wait(DropWait::Harness);
        assert_eq!(adapter.drop_wait(), None);
    }

    /// Every operation that needs the session refuses to run before
    /// `start_session` opened it. Building the adapter opens nothing, so no
    /// router is needed.
    #[tokio::test]
    async fn operations_before_start_session_report_the_missing_session() {
        use crate::error::test_support::assert_session_not_initialized;
        use crate::wire::{SenderTarget, ServiceKind};

        let mut adapter = HonezAdapter::connect_to(HonezNetProtocol::Tcp, "127.0.0.1", 7447)
            .expect("build a client adapter");
        let node = SenderTarget::node("arm", "v1").expect("node target");
        let topic_sender = TopicWireSender::new("core", "instance", node.clone(), None, "joints")
            .expect("valid topic sender");
        let topic_receiver = TopicWireReceiver::new(
            "core",
            "instance",
            None,
            None,
            Some(node.clone()),
            None,
            "joints",
        )
        .expect("valid topic receiver");
        let service_receiver = ServiceWireReceiver::new(
            "core",
            "instance",
            node.clone(),
            "ping",
            ServiceKind::Service,
        )
        .expect("valid service receiver");
        let service_sender = ServiceWireSender::new(
            "caller_core",
            "caller_instance",
            None,
            node.clone(),
            "ping",
            ServiceKind::Service,
        )
        .expect("valid service sender");
        let action_receiver = ActionWireReceiver::new("core", "instance", node.clone(), "move")
            .expect("valid action receiver");
        let action_sender =
            ActionWireSender::new("caller_core", "caller_instance", None, node, "move")
                .expect("valid action sender");
        let core_node = "core".parse::<Segment>().expect("valid segment");
        let instance = "instance".parse::<Segment>().expect("valid segment");
        let timeout = std::time::Duration::from_secs(1);
        let payload = || Payload::from_bytes(bytes::Bytes::from_static(b"payload"));

        assert_session_not_initialized(
            "publish_topic",
            adapter
                .publish_topic(&topic_sender, payload(), PublisherQoS::Standard, true)
                .await,
        );
        assert_session_not_initialized(
            "subscribe_topic",
            adapter
                .subscribe_topic(
                    &topic_receiver,
                    SubscriberQoS::Standard,
                    TopicRetention::LiveOnly,
                    TopicBuffer::Backpressure,
                )
                .await,
        );
        assert_session_not_initialized(
            "declare_topic_publisher",
            adapter.declare_topic_publisher(
                &topic_sender,
                PublisherQoS::Standard,
                TopicRetention::LiveOnly,
            ),
        );
        assert_session_not_initialized(
            "topic_subscriber_wait",
            adapter.topic_subscriber_wait(&topic_sender),
        );
        assert_session_not_initialized(
            "wait_for_service_queryable",
            adapter
                .wait_for_service_queryable(&service_receiver, timeout)
                .await,
        );
        assert_session_not_initialized("session_id", adapter.session_id());
        assert_session_not_initialized("watch_links", adapter.watch_links().await);
        assert_session_not_initialized(
            "listen_service",
            adapter.listen_service(&service_receiver).await,
        );
        assert_session_not_initialized(
            "call_service",
            adapter
                .call_service(
                    &service_sender,
                    payload(),
                    ServiceQueryKind::UserRequest,
                    None,
                )
                .await,
        );
        assert_session_not_initialized(
            "declare_action_liveliness",
            adapter.declare_action_liveliness(&action_receiver).await,
        );
        assert_session_not_initialized(
            "watch_action_producer",
            adapter.watch_action_producer(&action_sender).await,
        );
        assert_session_not_initialized(
            "probe_action_producer",
            adapter.probe_action_producer(&action_sender, timeout).await,
        );
        assert_session_not_initialized(
            "declare_core_node_presence",
            adapter
                .declare_core_node_presence(&core_node, &instance)
                .await,
        );
        assert_session_not_initialized(
            "watch_core_node_presence",
            adapter.watch_core_node_presence(None).await,
        );
        assert_session_not_initialized(
            "list_core_node_presence",
            adapter
                .list_core_node_presence(PresenceScope::Session, None, timeout)
                .await,
        );
    }

    #[cfg(feature = "router")]
    #[test]
    fn external_ipv6_locator_yields_its_socket_address() {
        let adapter = HonezAdapter::with_external_router(
            "tcp/[::1]:17448",
            false,
            SubscriberBufferSizes::default(),
        )
        .expect("build IPv6 external router adapter");

        assert_eq!(
            adapter.get_host(),
            "[::1]:17448".parse().expect("parse expected socket")
        );
        assert_eq!(adapter.client_locator().to_string(), "tcp/[::1]:17448");
    }
}
