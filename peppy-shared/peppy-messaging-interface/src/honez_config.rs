//! Generation of Honez session and router configs.
//!
//! A typed [`HonezConfigSpec`] describes every config shape peppy renders (the
//! fail-fast client, the reconnecting client, the watchdog probe, and the
//! router) and keeps the mode / connect / listen / scouting / timestamping
//! settings in one place, so adding a knob touches one struct.
//!
//! ## Discovery model: gossip-only, multicast off
//!
//! Every generated config disables multicast scouting and relies on gossip
//! seeded by the configured connect endpoints (the router). Nodes open a `peer`
//! session that connects to the router, learn each other's locators via gossip,
//! and then form direct peer-to-peer links so data does not relay through the
//! router. Multicast is left off on purpose: on a shared host it bridges
//! otherwise-independent peer groups (and would cross-link unrelated test runs),
//! and with a known seed it adds nothing gossip does not already cover.

use crate::honezd::HonezNetProtocol;
use crate::router_id::RouterId;
use config::namespace::Namespace;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The longest wait between two attempts of a session to reach its router
/// again: a session reconnects within this long of the router accepting
/// connections.
pub const SESSION_RECONNECT_PERIOD_MAX_MS: u64 = 4000;

/// How long a link gives a message of a QoS profile that drops (`sensor_data`
/// and `standard`) to find room in its transmit queue. A link whose queue
/// stays full for longer drops the message, and tells neither its publisher
/// nor its subscriber.
///
/// By honez's own config the transmit queue of a link holds two batches for
/// each priority, and a `sensor_data` message takes a batch of its own. So a
/// message finds no room while the task that writes the batches to the link
/// does not run, as on a host with no free core, and while the reader at the
/// other end of the link takes no message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DropWait {
    /// Honez's own wait, 1 ms: a deployed session or router sheds the
    /// messages a link cannot carry in time.
    #[default]
    Deployed,
    /// [`HARNESS_DROP_WAIT`], 1 s: a session or a router of a test harness
    /// waits that long for its link to have room, so the load of the host
    /// slows a test and does not change the messages the test and its node
    /// receive. A link that gets no room for the whole wait drops the
    /// message, as a deployed one does.
    Harness,
    /// A wait of the caller's choice. A test that proves that a link holds a
    /// message until the link has room gives a wait that only a failure of
    /// the test reaches, so the result does not depend on the speed of the
    /// host. Honez's config holds a wait of `i64::MAX` microseconds at most,
    /// about 292,000 years: a longer wait renders as that one.
    UpTo(Duration),
}

/// The wait of [`DropWait::Harness`], a thousand times honez's own.
///
/// It is long against the time a host with no free core takes to run the
/// task that empties a transmit queue, which is the wait a harness is for: a
/// message leaves the moment its link has room.
///
/// It is short against the time a test waits for an answer, because a link
/// that never gets room holds the thread of its publisher for the whole
/// wait. A node that still publishes while its test ends is such a
/// publisher: the session at the other end of its link is gone.
pub const HARNESS_DROP_WAIT: Duration = Duration::from_secs(1);

/// Where honez's config holds the wait of a message that may drop, in
/// microseconds: the path that [`build_honez_config`] writes the wait to, and
/// that `Config::get_json` reads it from.
pub(crate) const WAIT_BEFORE_DROP_KEY: &str =
    "transport/link/tx/queue/congestion_control/drop/wait_before_drop";

impl DropWait {
    /// The value of honez's `wait_before_drop`, in microseconds, or `None`
    /// for the wait honez has when the key is absent. Honez reads the value
    /// as an `i64`.
    fn wait_before_drop_micros(self) -> Option<i64> {
        let wait = match self {
            Self::Deployed => return None,
            Self::Harness => HARNESS_DROP_WAIT,
            Self::UpTo(wait) => wait,
        };
        Some(i64::try_from(wait.as_micros()).unwrap_or(i64::MAX))
    }
}

/// The wait of a message that may drop that honez reads from `config`, in
/// microseconds, as JSON text.
#[cfg(test)]
pub(crate) fn wait_before_drop_in(config: &honez::config::Config) -> String {
    config
        .get_json(WAIT_BEFORE_DROP_KEY)
        .expect("honez has a wait of a message that may drop in each config")
}

/// Honez's own wait of a message that may drop, in microseconds, as JSON
/// text: the wait of [`DropWait::Deployed`].
#[cfg(test)]
pub(crate) fn honez_wait_before_drop() -> String {
    wait_before_drop_in(&honez::config::Config::default())
}

/// TLS material for a `tls/` (or `quic/`) session, rendered into the honez
/// `transport.link.tls` block. One type serves every role: a router/listener
/// sets `listen_certificate`/`listen_private_key` (its server identity); a
/// client sets `root_ca_certificate` (to verify that server) and
/// `verify_name_on_connect`; a client that must prove its own identity adds a
/// [`ConnectIdentity`], and a listener that demands one sets
/// `require_client_certificate`. The keys map 1:1 to honez 1.10's
/// `transport.link.tls.*` (verified against its `DEFAULT_CONFIG.json5`); unset
/// path fields are omitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsConfig {
    /// CA used to validate the peer's certificate. Required on the client side
    /// for a private CA (dev/internal); omit to fall back to system WebPKI.
    pub root_ca_certificate: Option<PathBuf>,
    /// Listener (router/server) certificate chain.
    pub listen_certificate: Option<PathBuf>,
    /// Listener (router/server) private key.
    pub listen_private_key: Option<PathBuf>,
    /// The client certificate and key presented on a `tls/` connect. Rendering
    /// it turns `enable_mtls` on, which is what makes honez 1.10 send the
    /// certificate at all.
    pub connect_identity: Option<ConnectIdentity>,
    /// A `tls/` listener requires and verifies client certificates against
    /// `root_ca_certificate`. Rendering it turns `enable_mtls` on.
    pub require_client_certificate: bool,
    /// Verify the server cert's name matches the dialed host (client side).
    /// honez defaults this to `true`; keep it on unless a test needs otherwise.
    pub verify_name_on_connect: bool,
}

/// The identity a `tls/` client presents to a listener that requires mutual
/// TLS: a leaf certificate (followed by any intermediates, since honez sends the
/// whole PEM bundle) and its private key. Both or neither, so a rendered config
/// can never name a certificate without the key that proves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectIdentity {
    pub certificate: PathBuf,
    pub private_key: PathBuf,
}

impl Default for TlsConfig {
    fn default() -> Self {
        Self {
            root_ca_certificate: None,
            listen_certificate: None,
            listen_private_key: None,
            connect_identity: None,
            require_client_certificate: false,
            verify_name_on_connect: true,
        }
    }
}

/// Verify that a TLS endpoint at `host:port` is reachable AND that its
/// certificate actually validates against the trust configured in `tls`,
/// completing a real TLS handshake within `timeout` *total*: the TCP connect
/// and the TLS handshake share one deadline, so the whole call is bounded by
/// `timeout` (not `timeout` per phase). The caller relies on this single bound
/// to keep the probe inside its federation ack budget. When `tls` carries a
/// [`ConnectIdentity`] the handshake presents it, so a listener that requires
/// client certificates (mutual TLS) accepts the probe exactly as it accepts the
/// router, and rejects it for the same reasons (expired leaf, unknown issuer).
///
/// ## Why a raw handshake and not `honez::open`
///
/// In honez *client* mode `honez::open` returns `Ok` as soon as the local
/// session is created, even if the configured connect endpoint cannot be
/// reached or its certificate cannot be validated. The link failure is
/// asynchronous and silent (no data ever flows, but nothing errors), so a
/// successful `open` is NOT a usable "the federation link validates" signal.
/// The only deterministic way to know the link is good is to perform the TLS
/// handshake ourselves and observe the result. This probe does exactly that
/// with rustls directly (no honez session involved): a TCP connect followed by
/// a full TLS handshake that trusts the configured roots and verifies the
/// server name. `Ok(())` is returned iff the chain is trusted and the server
/// name matches; any other outcome returns a human-readable `Err` naming
/// `host:port` (it is surfaced into a user-facing CLI error).
///
/// Name verification is intentionally left ON (rustls's default) regardless of
/// `tls.verify_name_on_connect`: this probe is the authoritative "does the link
/// validate" check, so it always validates fully.
pub async fn probe_tls_reachable(
    host: &str,
    port: u16,
    tls: &TlsConfig,
    timeout: Duration,
) -> Result<(), String> {
    use std::sync::Arc;
    use tokio_rustls::TlsConnector;
    use tokio_rustls::rustls::pki_types::ServerName;
    use tokio_rustls::rustls::{ClientConfig, RootCertStore};

    // Build the trust anchors: either an explicit private CA, or the OS roots.
    let mut roots = RootCertStore::empty();
    if let Some(path) = &tls.root_ca_certificate {
        for cert in read_pem_certificates(path, "root CA")? {
            roots
                .add(cert)
                .map_err(|e| format!("add root CA `{}` failed: {e}", path.display()))?;
        }
    } else {
        // rustls-native-certs 0.8 returns a `CertificateResult`; take all of
        // its `.certs` (any per-cert load errors are non-fatal as long as at
        // least one root ends up trusted).
        let native = rustls_native_certs::load_native_certs();
        for cert in native.certs {
            let _ = roots.add(cert);
        }
        if roots.is_empty() {
            return Err(
                "system trust store is empty (no native roots could be loaded)".to_string(),
            );
        }
    }

    // Select the crypto backend explicitly rather than relying on rustls's
    // process-default provider. In this dependency tree rustls is built with BOTH
    // its `ring` and `aws-lc-rs` features enabled (honez's stack pulls `aws-lc-rs`
    // via tokio-rustls's default, while quinn/tls-listener pull `ring`), so rustls
    // cannot auto-determine a single default provider and a bare
    // `ClientConfig::builder()` would panic. tokio-rustls's default features
    // guarantee `ring` is available, so we name it directly.
    let builder = ClientConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| format!("TLS provider setup failed: {e}"))?
    .with_root_certificates(roots);
    let config = match &tls.connect_identity {
        Some(identity) => {
            let (certs, key) = load_connect_identity(identity)?;
            builder
                .with_client_auth_cert(certs, key)
                .map_err(|e| format!("client identity rejected: {e}"))?
        }
        None => builder.with_no_client_auth(),
    };

    let server_name = ServerName::try_from(host.to_string())
        .map_err(|e| format!("invalid server name `{host}`: {e}"))?;

    // One deadline for the whole probe (TCP connect + TLS handshake), so a peer
    // that accepts the TCP connection but stalls the handshake cannot stretch the
    // call to ~2x `timeout`: the total stays bounded by `timeout`.
    let deadline = tokio::time::Instant::now() + timeout;

    let tcp = tokio::time::timeout_at(deadline, tokio::net::TcpStream::connect((host, port)))
        .await
        .map_err(|_| format!("connect to {host}:{port} timed out after {timeout:?}"))?
        .map_err(|e| format!("connect to {host}:{port} failed: {e}"))?;

    // Finish the handshake under the same deadline. tokio-rustls surfaces
    // validation failures (UnknownIssuer / unknown CA / bad server name) as an
    // io::Error whose message contains the rustls reason, so `{e}` carries the
    // cause.
    let connector = TlsConnector::from(Arc::new(config));
    tokio::time::timeout_at(deadline, connector.connect(server_name, tcp))
        .await
        .map_err(|_| format!("TLS handshake to {host}:{port} timed out after {timeout:?}"))?
        .map_err(|e| format!("TLS handshake to {host}:{port} failed: {e}"))?;
    Ok(())
}

/// Every certificate of the PEM bundle at `path`, in the order written. An
/// error names the bundle as `label` does; an empty bundle is an error.
fn read_pem_certificates(
    path: &Path,
    label: &str,
) -> Result<Vec<tokio_rustls::rustls::pki_types::CertificateDer<'static>>, String> {
    let bytes = std::fs::read(path)
        .map_err(|e| format!("read {label} `{}` failed: {e}", path.display()))?;
    let certs = rustls_pemfile::certs(&mut &bytes[..])
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("parse {label} `{}` failed: {e}", path.display()))?;
    if certs.is_empty() {
        return Err(format!(
            "{label} `{}` contained no certificates",
            path.display()
        ));
    }
    Ok(certs)
}

/// Reads a [`ConnectIdentity`]'s PEM files into the rustls types a client
/// handshake presents: every certificate in the bundle (leaf first, as written)
/// and the single private key.
fn load_connect_identity(
    identity: &ConnectIdentity,
) -> Result<
    (
        Vec<tokio_rustls::rustls::pki_types::CertificateDer<'static>>,
        tokio_rustls::rustls::pki_types::PrivateKeyDer<'static>,
    ),
    String,
> {
    let certs = read_pem_certificates(&identity.certificate, "client certificate")?;
    let key_path = &identity.private_key;
    let key_bytes = std::fs::read(key_path)
        .map_err(|e| format!("read client key `{}` failed: {e}", key_path.display()))?;
    let key = rustls_pemfile::private_key(&mut &key_bytes[..])
        .map_err(|e| format!("parse client key `{}` failed: {e}", key_path.display()))?
        .ok_or_else(|| {
            format!(
                "client key `{}` contained no private key",
                key_path.display()
            )
        })?;
    Ok((certs, key))
}

impl TlsConfig {
    /// Server (router/listener) identity: a leaf certificate chain + its key.
    pub fn server(certificate: PathBuf, private_key: PathBuf) -> Self {
        Self {
            listen_certificate: Some(certificate),
            listen_private_key: Some(private_key),
            ..Self::default()
        }
    }

    /// Client trust: the CA that signed the router's certificate. Name
    /// verification stays on.
    pub fn client(root_ca_certificate: PathBuf) -> Self {
        Self {
            root_ca_certificate: Some(root_ca_certificate),
            ..Self::default()
        }
    }

    /// Mutual-TLS client: trusts the router through `root_ca_certificate` and
    /// proves its own identity with `identity`. Name verification stays on.
    pub fn mtls_client(root_ca_certificate: PathBuf, identity: ConnectIdentity) -> Self {
        Self {
            root_ca_certificate: Some(root_ca_certificate),
            connect_identity: Some(identity),
            ..Self::default()
        }
    }

    /// Mutual-TLS listener: serves `certificate`/`private_key` and admits only
    /// clients whose certificate chains to `root_ca_certificate`.
    pub fn mtls_server(
        certificate: PathBuf,
        private_key: PathBuf,
        root_ca_certificate: PathBuf,
    ) -> Self {
        Self {
            root_ca_certificate: Some(root_ca_certificate),
            listen_certificate: Some(certificate),
            listen_private_key: Some(private_key),
            require_client_certificate: true,
            ..Self::default()
        }
    }
}

/// The Honez roles this codebase generates configs for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionMode {
    /// A node/daemon session: connects to a seed (the router), then forms direct
    /// peer-to-peer links with peers discovered via gossip.
    Peer,
    /// A short-lived liveness probe: connects to exactly one router endpoint and
    /// never discovers peers, so "is *our* router up?" stays deterministic.
    Client,
    /// The honezd router itself.
    Router,
}

impl SessionMode {
    /// The name honez gives this mode. Honez reads every per-mode map
    /// (`listen.endpoints`, `timestamping.enabled`) against the session's own
    /// mode, so this name is also the key of the session's entry in each map:
    /// an entry under another key is silently ignored.
    fn honez_name(self) -> &'static str {
        match self {
            Self::Peer => "peer",
            Self::Client => "client",
            Self::Router => "router",
        }
    }
}

/// Inputs for [`build_honez_config`].
pub(crate) struct HonezConfigSpec {
    pub mode: SessionMode,
    /// Seed endpoints to dial (`<proto>/<host>:<port>`). Empty for the router.
    pub connect_endpoints: Vec<String>,
    /// Endpoints to listen on. Empty leaves Honez's default (clients do not
    /// listen). Peers listen on a loopback ephemeral port by default.
    pub listen_endpoints: Vec<String>,
    /// Retry the connection forever (`timeout_ms: -1`, `exit_on_failure: false`)
    /// instead of failing fast. Used by long-lived sessions so a router restart
    /// is recovered transparently.
    pub reconnect: bool,
    /// Enable gossip scouting so peers sharing a seed discover each other and
    /// form direct links. Multicast scouting is always off (see module docs).
    pub gossip: bool,
    /// TLS material for a `tls/` endpoint. `None` for plaintext transports
    /// (`tcp/`, …), in which case no `transport.link.tls` block is rendered.
    pub tls: Option<TlsConfig>,
    /// Workspace namespace for an application session. Rendered into the
    /// session-level `namespace` field for
    /// `Peer`/`Client` sessions only; `None` for the router and for liveness
    /// probes. Honez prepends `<ns>/` to every declared key on egress and strips
    /// it on ingress, so two sessions interoperate iff their namespaces match.
    pub namespace: Option<Namespace>,
    /// The transport identity to pin as the config's `id`. `Some` for every
    /// router (see [`router_spec`]), `None` for the peer/client/probe sessions,
    /// which are short-lived or process-scoped and have nothing to correlate
    /// across restarts. Unpinned, honez mints a fresh random zid on every start.
    pub id: Option<RouterId>,
    /// How long each link of the session or router holds a message of a QoS
    /// profile that drops before it drops the message.
    pub drop_wait: DropWait,
}

/// Builds the JSON5-equivalent config value for a session or the router.
pub(crate) fn build_honez_config(spec: &HonezConfigSpec) -> serde_json::Value {
    let mode = spec.mode.honez_name();

    let mut config = json!({
        "mode": mode,
        "scouting": {
            "multicast": { "enabled": false },
            "gossip": { "enabled": spec.gossip }
        }
    });

    // The pinned transport identity. Without it honez mints a fresh random zid
    // per start, so nothing observing this process's sessions (another router's
    // session list, this one's own logs) can tie two runs together. Only routers
    // pin one; see `HonezConfigSpec::id`.
    if let Some(id) = &spec.id {
        config["id"] = json!(id.as_str());
    }

    if !spec.connect_endpoints.is_empty() {
        let mut connect = json!({ "endpoints": spec.connect_endpoints });
        if spec.reconnect {
            connect["timeout_ms"] = json!(-1);
            connect["exit_on_failure"] = json!(false);
            connect["retry"] = json!({
                "period_init_ms": 1000,
                "period_max_ms": SESSION_RECONNECT_PERIOD_MAX_MS,
                "period_increase_factor": 2.0
            });
        }
        config["connect"] = connect;
    }

    if !spec.listen_endpoints.is_empty() {
        config["listen"] = json!({ "endpoints": { mode: spec.listen_endpoints } });
    }

    // Stamp data at the producer: the subscriber of a retaining topic orders
    // the retained and the live messages of a publisher by this timestamp.
    // Stamping at the source keeps peer mode (no router in the direct path) on
    // par with router mode, where the client/router already stamps.
    config["timestamping"] = json!({ "enabled": { mode: true }, "drop_future_timestamp": false });

    // Workspace routing namespace. honez's `namespace` is a
    // session-level field: it is applied to the application session opened
    // against a router, where egress prepends `<ns>/` to every declared key and
    // ingress strips it, so two sessions interoperate iff their namespaces
    // match. It is rendered only for `Peer`/`Client` application sessions, never
    // for the router: a router only forwards between transport faces and never
    // opens an application session, so a router-level `namespace` would NOT
    // prefix forwarded/federated traffic. `router_spec` and `render_probe_config`
    // therefore pass `namespace: None`: readiness probes are deliberately
    // namespace-free (they only check "is our router up?").
    if let Some(namespace) = &spec.namespace
        && !matches!(spec.mode, SessionMode::Router)
    {
        config["namespace"] = json!(namespace.as_str());
    }

    // TLS material maps to honez's `transport.link.tls`. Rendered only when
    // present, so a plaintext config carries no TLS keys. The output is a
    // pure function of [`TlsConfig`]: every field renders, and nothing else does.
    // Path fields are omitted when unset (honez treats a missing key as `null`);
    // `verify_name_on_connect` always renders, having no "absent" meaning.
    //
    // `enable_mtls` is one honez key serving two roles: on the connect side it is
    // what makes honez present `connect_certificate` at all, and on the listen
    // side it makes the listener demand and verify a client certificate. It is
    // rendered only when a role asks for it and never as a literal `false`, so a
    // one-way TLS config carries no mTLS key. A router that both connects with an
    // identity and listens on `tls/` therefore also requires certificates from
    // its own clients; the daemon's local listener is plaintext, so that case
    // does not arise there.
    if let Some(tls) = &spec.tls {
        let mut tls_json = json!({
            "verify_name_on_connect": tls.verify_name_on_connect,
        });
        let mut put_path = |key: &str, value: Option<&Path>| {
            if let Some(path) = value {
                tls_json[key] = json!(path.to_string_lossy());
            }
        };
        put_path("root_ca_certificate", tls.root_ca_certificate.as_deref());
        put_path("listen_certificate", tls.listen_certificate.as_deref());
        put_path("listen_private_key", tls.listen_private_key.as_deref());
        if let Some(identity) = &tls.connect_identity {
            put_path("connect_certificate", Some(&identity.certificate));
            put_path("connect_private_key", Some(&identity.private_key));
        }
        if tls.connect_identity.is_some() || tls.require_client_certificate {
            tls_json["enable_mtls"] = json!(true);
        }
        config["transport"]["link"]["tls"] = tls_json;
    }

    // The wait of a message that may drop, in each link's transmit queue.
    // Rendered only for a wait other than honez's own, so a deployed config
    // carries no transmit key.
    if let Some(micros) = spec.drop_wait.wait_before_drop_micros() {
        *json_entry(&mut config, WAIT_BEFORE_DROP_KEY) = json!(micros);
    }

    config
}

/// The entry of `config` at the `/`-separated `path`. Each object on the way
/// that is absent is made empty first; a value on the way that is not an
/// object makes it panic, which a config that this module renders never has.
fn json_entry<'a>(config: &'a mut serde_json::Value, path: &str) -> &'a mut serde_json::Value {
    path.split('/')
        .fold(config, |object, member| &mut object[member])
}

/// Serializes a spec to a JSON string (valid JSON5) for the honezd config file.
pub(crate) fn render_config_string(spec: &HonezConfigSpec) -> String {
    serde_json::to_string(&build_honez_config(spec)).expect("honez config value serializes to JSON")
}

/// Renders a spec into a parsed [`honez::config::Config`] for opening a session.
pub(crate) fn render_config(spec: &HonezConfigSpec) -> honez::config::Config {
    honez::config::Config::from_json5(&render_config_string(spec))
        .expect("generated honez config parses")
}

/// Rewrites the unroutable wildcard bind address to a connectable loopback host.
pub(crate) fn connectable_host(host: &str) -> &str {
    if host == "0.0.0.0" { "127.0.0.1" } else { host }
}

/// The liveness-probe config shared by the router watchdog and the
/// ephemeral-router readiness check: a plain client targeting one router
/// endpoint, no peer discovery. Only the `router` paths probe, so this is
/// `router`-gated (a `honez`-without-`router` consumer, such as the backend,
/// which only renders configs, would otherwise see it as dead code).
#[cfg(feature = "router")]
pub(crate) fn render_probe_config(
    protocol: HonezNetProtocol,
    host: &str,
    port: u16,
    tls: Option<TlsConfig>,
) -> honez::config::Config {
    render_config(&HonezConfigSpec {
        mode: SessionMode::Client,
        connect_endpoints: vec![format!("{protocol}/{}:{port}", connectable_host(host))],
        listen_endpoints: Vec::new(),
        reconnect: false,
        gossip: false,
        // A `tls/` router needs the probe to speak TLS too; plaintext callers pass
        // `None` (no `transport.link.tls` block).
        tls,
        // Readiness probes are deliberately namespace-free: a probe only checks
        // "is our router up?", which a namespace would only get in the way of.
        namespace: None,
        // A probe session is opened, used once, and dropped, so it has no
        // identity worth correlating across restarts.
        id: None,
        // A probe publishes nothing.
        drop_wait: DropWait::Deployed,
    })
}

/// The config spec for a honezd router listening on `protocol/host:port`. Shared
/// by the in-process spawn path ([`crate::honezd::router_config_path`]) and the
/// out-of-process render path ([`render_router_config`]) so both produce an
/// identical router config. `gossip` seeds the peer mesh (the daemon wants it on;
/// a platform's project router wants it off so routers cannot mesh).
///
/// `connect_endpoints` makes this router *federate* to other honezd routers it
/// dials (`<proto>/<host>:<port>` each), distinct from gossip, which is peer
/// auto-discovery. Empty is the standalone router; a non-empty
/// list (e.g. the daemon's local router dialing a remote `tls/` router) turns the
/// retry/keep-alive on (`reconnect`) so an unreachable or restarted upstream is
/// recovered transparently and never stops the local router serving its own
/// nodes. The connect-side trust and identity for that link ride in `tls` (a
/// [`TlsConfig::client`] names the CA to validate the upstream against, a
/// [`TlsConfig::mtls_client`] adds the certificate this router presents); they
/// are ignored on a plaintext listen endpoint.
///
/// `id` pins the router's transport identity, and is required rather than
/// optional on purpose: an `Option` would leave two behaviours to reason about
/// and test, and would let a caller silently fall back to honez's fresh-random
/// zid, which makes the router anonymous to anything observing its sessions
/// (see [`RouterId`]).
///
/// The spec has the wait of a deployed router, [`DropWait::Deployed`].
pub(crate) fn router_spec(
    protocol: HonezNetProtocol,
    host: &str,
    port: u16,
    gossip: bool,
    connect_endpoints: Vec<String>,
    tls: Option<TlsConfig>,
    id: &RouterId,
) -> HonezConfigSpec {
    HonezConfigSpec {
        mode: SessionMode::Router,
        reconnect: !connect_endpoints.is_empty(),
        connect_endpoints,
        listen_endpoints: vec![format!("{protocol}/{host}:{port}")],
        gossip,
        tls,
        // A router is never namespaced: it only forwards between transport faces
        // and never opens an application session, so a router-level namespace
        // would not prefix forwarded/federated traffic. Isolation is enforced on
        // the application sessions instead.
        namespace: None,
        id: Some(id.clone()),
        drop_wait: DropWait::Deployed,
    }
}

/// Renders a honezd router config to a JSON5 string, for callers that run the
/// router out of process (e.g. a container) rather than spawning it via
/// [`crate::HonezAdapter::with_router`]. With `protocol = Tls` and a server
/// [`TlsConfig`] this emits the `transport.link.tls` listener block; a non-empty
/// `connect_endpoints` emits a `connect` block so the router federates to those
/// upstreams (see `router_spec`). Available under the base `honez` feature (no
/// `router`/honezd binary needed) because rendering a config is independent of
/// spawning a process.
///
/// `id` is the router's pinned transport identity and is required; see
/// `router_spec` for why it is not an `Option`.
pub fn render_router_config(
    protocol: HonezNetProtocol,
    host: &str,
    port: u16,
    gossip: bool,
    connect_endpoints: Vec<String>,
    tls: Option<TlsConfig>,
    id: &RouterId,
) -> String {
    render_config_string(&router_spec(
        protocol,
        host,
        port,
        gossip,
        connect_endpoints,
        tls,
        id,
    ))
}

/// The wildcard ephemeral listen endpoint a peer binds. Honez 1.10 gossips
/// only non-loopback locators (`LinkState` filters loopback addresses out of
/// the advertised set), so a loopback-only listener is never advertised and
/// direct peer links can never form: peers would sit behind the router with
/// no route to each other. Binding the wildcard address makes honez advertise
/// every routable interface address instead, which co-located peers can dial
/// (a host can always reach its own interface addresses) and remote peers
/// could too, should a mesh ever span hosts. The trade is that the listener
/// leaves loopback: it is reachable from the network, and the honez transport
/// is unauthenticated. A deployment that must not accept inbound peer links
/// sets `gossip: false` in its discovery config (the `router` topology of the
/// daemon) to keep every session a relay-only client with no listener at all.
pub(crate) fn peer_listen_endpoint(protocol: HonezNetProtocol) -> String {
    format!("{protocol}/0.0.0.0:0")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fixed router identity for the render tests, so an assertion on the
    /// emitted `id` pins a literal rather than whatever was just minted.
    fn test_router_id() -> RouterId {
        RouterId::parse("7f3a9c1e").expect("a valid router id literal")
    }

    fn peer_spec(reconnect: bool, gossip: bool) -> HonezConfigSpec {
        HonezConfigSpec {
            mode: SessionMode::Peer,
            connect_endpoints: vec!["tcp/127.0.0.1:7448".to_string()],
            listen_endpoints: vec![peer_listen_endpoint(HonezNetProtocol::Tcp)],
            reconnect,
            gossip,
            tls: None,
            namespace: None,
            id: None,
            drop_wait: DropWait::Deployed,
        }
    }

    #[test]
    fn peer_config_has_peer_mode_listen_and_gossip_only_scouting() {
        let cfg = build_honez_config(&peer_spec(false, true));

        assert_eq!(cfg["mode"], "peer");
        assert_eq!(cfg["connect"]["endpoints"][0], "tcp/127.0.0.1:7448");
        // Peers listen on a wildcard ephemeral port under the per-mode key, so
        // honez 1.10+ gossips the host's routable addresses for direct links.
        assert_eq!(cfg["listen"]["endpoints"]["peer"][0], "tcp/0.0.0.0:0");
        // Discovery is gossip-only.
        assert_eq!(cfg["scouting"]["multicast"]["enabled"], false);
        assert_eq!(cfg["scouting"]["gossip"]["enabled"], true);
        // A peer session stamps under its own role, not `client`: Honez reads
        // `enabled` against the session's mode, so an `enabled.client` entry here
        // would be silently ignored and leave samples unstamped.
        assert_eq!(cfg["timestamping"]["enabled"]["peer"], true);
        assert_eq!(cfg["timestamping"]["drop_future_timestamp"], false);
        assert!(cfg["timestamping"]["enabled"].get("client").is_none());
        // Fail-fast: no infinite-retry connect block.
        assert!(cfg["connect"].get("timeout_ms").is_none());
    }

    #[test]
    fn reconnecting_peer_config_retries_forever() {
        let cfg = build_honez_config(&peer_spec(true, true));

        assert_eq!(cfg["mode"], "peer");
        assert_eq!(cfg["connect"]["timeout_ms"], -1);
        assert_eq!(cfg["connect"]["exit_on_failure"], false);
        assert_eq!(cfg["connect"]["retry"]["period_init_ms"], 1000);
        assert_eq!(cfg["connect"]["retry"]["period_max_ms"], 4000);
    }

    #[test]
    fn gossip_can_be_disabled_to_force_router_relay() {
        let cfg = build_honez_config(&peer_spec(false, false));
        assert_eq!(cfg["scouting"]["gossip"]["enabled"], false);
    }

    #[test]
    fn probe_config_is_a_multicast_free_client() {
        let cfg = build_honez_config(&HonezConfigSpec {
            mode: SessionMode::Client,
            connect_endpoints: vec!["tcp/127.0.0.1:7448".to_string()],
            listen_endpoints: Vec::new(),
            reconnect: false,
            gossip: false,
            tls: None,
            namespace: None,
            id: None,
            drop_wait: DropWait::Deployed,
        });

        assert_eq!(cfg["mode"], "client");
        assert_eq!(cfg["scouting"]["multicast"]["enabled"], false);
        // A client stamps under its own role so its outgoing data carries a
        // source timestamp without depending on the router to add one.
        assert_eq!(cfg["timestamping"]["enabled"]["client"], true);
        // A client never listens for inbound peers.
        assert!(cfg.get("listen").is_none());
    }

    #[test]
    fn client_listen_endpoints_land_under_the_client_key() {
        // No client listens, so this guards the per-role-map rule directly: a
        // client given a listen endpoint must have it under its own `client`
        // key, not misfiled under `peer`, where honez would silently ignore it.
        let cfg = build_honez_config(&HonezConfigSpec {
            mode: SessionMode::Client,
            connect_endpoints: vec!["tcp/127.0.0.1:7448".to_string()],
            listen_endpoints: vec!["tcp/127.0.0.1:0".to_string()],
            reconnect: false,
            gossip: false,
            tls: None,
            namespace: None,
            id: None,
            drop_wait: DropWait::Deployed,
        });

        assert_eq!(cfg["mode"], "client");
        assert_eq!(cfg["listen"]["endpoints"]["client"][0], "tcp/127.0.0.1:0");
        assert!(cfg["listen"]["endpoints"].get("peer").is_none());
    }

    #[test]
    fn router_config_listens_under_router_key_with_router_timestamping() {
        let cfg = build_honez_config(&HonezConfigSpec {
            mode: SessionMode::Router,
            connect_endpoints: Vec::new(),
            listen_endpoints: vec!["tcp/0.0.0.0:7448".to_string()],
            reconnect: false,
            gossip: true,
            tls: None,
            namespace: None,
            id: Some(test_router_id()),
            drop_wait: DropWait::Deployed,
        });

        assert_eq!(cfg["mode"], "router");
        assert_eq!(cfg["listen"]["endpoints"]["router"][0], "tcp/0.0.0.0:7448");
        assert_eq!(cfg["timestamping"]["enabled"]["router"], true);
        assert_eq!(cfg["timestamping"]["drop_future_timestamp"], false);
        // Routers do not dial out.
        assert!(cfg.get("connect").is_none());
    }

    /// The wire shape the whole network-status feature rests on: a rendered
    /// router config carries *exactly* the id it was given, under honez's own
    /// `id` key, and honez accepts it. If this drifts, every router silently
    /// falls back to a fresh random zid per start and the platform's session
    /// list becomes anonymous again.
    #[test]
    fn a_rendered_router_config_pins_exactly_the_id_it_was_given() {
        let id = test_router_id();
        let rendered = render_router_config(
            HonezNetProtocol::Tcp,
            "0.0.0.0",
            7448,
            true,
            Vec::new(),
            None,
            &id,
        );

        let cfg: serde_json::Value =
            serde_json::from_str(&rendered).expect("a rendered router config is JSON");
        assert_eq!(cfg["id"], serde_json::json!(id.as_str()));
        // And honez reads it back as the very id it will run under. Its config
        // struct is `deny_unknown_fields`, so this also proves `id` is a real key
        // rather than one silently ignored.
        let parsed = honez::config::Config::from_json5(&rendered)
            .expect("a rendered router config with a pinned id parses");
        let stored: serde_json::Value = serde_json::from_str(
            &parsed
                .get_json("id")
                .expect("honez exposes the configured id under its own `id` key"),
        )
        .expect("honez returns the id as JSON");
        assert_eq!(
            stored,
            serde_json::json!(id.as_str()),
            "honez must run under the very id that was rendered, or the platform's \
             session list cannot be matched against it"
        );
    }

    /// Only routers pin an identity. A peer/client session is process-scoped and
    /// identified by its declarations, so rendering an `id` for one would pin an
    /// identity nothing reads.
    #[test]
    fn session_configs_pin_no_id() {
        assert!(
            build_honez_config(&peer_spec(true, true))
                .get("id")
                .is_none()
        );
        assert!(
            build_honez_config(&HonezConfigSpec {
                mode: SessionMode::Client,
                connect_endpoints: vec!["tcp/127.0.0.1:7448".to_string()],
                listen_endpoints: Vec::new(),
                reconnect: false,
                gossip: false,
                tls: None,
                namespace: None,
                id: None,
                drop_wait: DropWait::Deployed,
            })
            .get("id")
            .is_none()
        );
    }

    #[test]
    fn generated_session_configs_parse_as_honez_config() {
        // Guards the JSON5 schema: a malformed block would otherwise only
        // surface as a panic at session/router open.
        render_config(&peer_spec(true, true));
        render_config(&peer_spec(false, true));
        render_probe_config(HonezNetProtocol::Tcp, "0.0.0.0", 7448, None);
    }

    // ---- TLS rendering ----

    /// Regression guard: with `tls: None` the TLS feature is inert, and no
    /// `transport` block is emitted.
    /// (We assert structurally rather than byte-for-byte because `serde_json`'s
    /// object key order depends on whether the `preserve_order` feature is
    /// unified in by some dependency, which would make an exact-string golden
    /// flaky across builds.)
    #[test]
    fn non_tls_spec_emits_no_transport_block() {
        let value = build_honez_config(&peer_spec(false, true));
        assert!(
            value.get("transport").is_none(),
            "a non-TLS spec must not render a transport block: {value}"
        );
        render_config(&peer_spec(false, true)); // and still parses
    }

    #[test]
    fn tls_router_config_emits_listen_cert_and_key() {
        let spec = router_spec(
            HonezNetProtocol::Tls,
            "0.0.0.0",
            7447,
            false,
            Vec::new(),
            Some(TlsConfig::server(
                PathBuf::from("/certs/leaf.pem"),
                PathBuf::from("/certs/leaf.key"),
            )),
            &test_router_id(),
        );
        let cfg = build_honez_config(&spec);

        // The endpoint scheme is `tls/`, driven by the protocol's Display.
        assert_eq!(cfg["listen"]["endpoints"]["router"][0], "tls/0.0.0.0:7447");
        // A standalone (non-federated) router never dials out.
        assert!(cfg.get("connect").is_none());
        let tls = &cfg["transport"]["link"]["tls"];
        assert_eq!(tls["listen_certificate"], "/certs/leaf.pem");
        assert_eq!(tls["listen_private_key"], "/certs/leaf.key");
        assert_eq!(tls["verify_name_on_connect"], true);
        // Server identity only. Asserting the exact key set (rather than a list of
        // absences) is what makes this a guard: a one-way listener must not carry
        // `enable_mtls` or the connect-side pair.
        assert_eq!(
            tls_keys(tls),
            [
                "listen_certificate",
                "listen_private_key",
                "verify_name_on_connect"
            ]
        );
    }

    #[test]
    fn tls_client_config_emits_root_ca_and_verify_name() {
        let cfg = build_honez_config(&HonezConfigSpec {
            mode: SessionMode::Client,
            connect_endpoints: vec!["tls/router.example:7443".to_string()],
            listen_endpoints: Vec::new(),
            reconnect: false,
            gossip: false,
            tls: Some(TlsConfig::client(PathBuf::from("/certs/ca.pem"))),
            namespace: None,
            id: None,
            drop_wait: DropWait::Deployed,
        });
        let tls = &cfg["transport"]["link"]["tls"];
        assert_eq!(tls["root_ca_certificate"], "/certs/ca.pem");
        assert_eq!(tls["verify_name_on_connect"], true);
        // Client trust only: no listener identity, and nothing the client would
        // present as its own certificate.
        assert_eq!(
            tls_keys(tls),
            ["root_ca_certificate", "verify_name_on_connect"]
        );
    }

    #[test]
    fn mtls_client_config_emits_connect_identity_and_enables_mtls() {
        let cfg = build_honez_config(&HonezConfigSpec {
            mode: SessionMode::Client,
            connect_endpoints: vec!["tls/router.example:7447".to_string()],
            listen_endpoints: Vec::new(),
            reconnect: false,
            gossip: false,
            tls: Some(TlsConfig::mtls_client(
                PathBuf::from("/peer/ca.crt"),
                ConnectIdentity {
                    certificate: PathBuf::from("/peer/peer.crt"),
                    private_key: PathBuf::from("/peer/peer.key"),
                },
            )),
            namespace: None,
            id: None,
            drop_wait: DropWait::Deployed,
        });
        let tls = &cfg["transport"]["link"]["tls"];
        assert_eq!(tls["root_ca_certificate"], "/peer/ca.crt");
        assert_eq!(tls["connect_certificate"], "/peer/peer.crt");
        assert_eq!(tls["connect_private_key"], "/peer/peer.key");
        assert_eq!(tls["enable_mtls"], true);
        assert_eq!(tls["verify_name_on_connect"], true);
        assert_eq!(
            tls_keys(tls),
            [
                "connect_certificate",
                "connect_private_key",
                "enable_mtls",
                "root_ca_certificate",
                "verify_name_on_connect"
            ]
        );
    }

    #[test]
    fn mtls_listener_config_requires_client_certificates() {
        let cfg = build_honez_config(&router_spec(
            HonezNetProtocol::Tls,
            "0.0.0.0",
            7447,
            false,
            Vec::new(),
            Some(TlsConfig::mtls_server(
                PathBuf::from("/certs/leaf.pem"),
                PathBuf::from("/certs/leaf.key"),
                PathBuf::from("/certs/ca.pem"),
            )),
            &test_router_id(),
        ));
        let tls = &cfg["transport"]["link"]["tls"];
        assert_eq!(tls["enable_mtls"], true);
        assert_eq!(tls["root_ca_certificate"], "/certs/ca.pem");
        assert_eq!(
            tls_keys(tls),
            [
                "enable_mtls",
                "listen_certificate",
                "listen_private_key",
                "root_ca_certificate",
                "verify_name_on_connect"
            ]
        );
    }

    /// The daemon's router as it runs when the machine is enrolled in a platform
    /// project, checked field by field against the peer config the platform
    /// renders for such a machine. Two divergences are deliberate and asserted:
    /// the daemon listens on the host it is configured with (not loopback only)
    /// so LAN nodes reach it, and it keeps gossip on so its own peers discover
    /// each other. `adminspace` is never rendered: honezd turns it on regardless
    /// when it loads a config file.
    #[test]
    fn enrolled_daemon_router_config_matches_the_platform_peer_shape() {
        const ENDPOINTS: [&str; 2] = [
            "tls/rtr-a-p.us-east-1.robocloud.dev.peppy.bot:7447",
            "tls/rtr-b-p.us-east-1.robocloud.dev.peppy.bot:7447",
        ];
        let id = RouterId::parse("2f6c1d8e9a0b4c5d6e7f8091a2b3c4d5").expect("a platform-shaped id");
        let rendered = render_router_config(
            HonezNetProtocol::Tcp,
            "0.0.0.0",
            7448,
            true,
            ENDPOINTS.map(str::to_string).to_vec(),
            Some(TlsConfig::mtls_client(
                PathBuf::from("/peer/ca.crt"),
                ConnectIdentity {
                    certificate: PathBuf::from("/peer/peer.crt"),
                    private_key: PathBuf::from("/peer/peer.key"),
                },
            )),
            &id,
        );
        let cfg: serde_json::Value = serde_json::from_str(&rendered).expect("JSON");

        assert_eq!(cfg["mode"], "router");
        assert_eq!(cfg["id"], id.as_str());
        assert_eq!(cfg["connect"]["endpoints"], serde_json::json!(ENDPOINTS));
        assert_eq!(cfg["connect"]["timeout_ms"], -1);
        assert_eq!(cfg["connect"]["exit_on_failure"], false);
        assert_eq!(cfg["connect"]["retry"]["period_init_ms"], 1000);
        assert_eq!(cfg["connect"]["retry"]["period_max_ms"], 4000);
        assert_eq!(cfg["connect"]["retry"]["period_increase_factor"], 2.0);
        assert_eq!(cfg["scouting"]["multicast"]["enabled"], false);
        assert_eq!(cfg["timestamping"]["enabled"]["router"], true);
        assert_eq!(cfg["timestamping"]["drop_future_timestamp"], false);
        let tls = &cfg["transport"]["link"]["tls"];
        assert_eq!(tls["root_ca_certificate"], "/peer/ca.crt");
        assert_eq!(tls["connect_certificate"], "/peer/peer.crt");
        assert_eq!(tls["connect_private_key"], "/peer/peer.key");
        assert_eq!(tls["enable_mtls"], true);
        assert_eq!(tls["verify_name_on_connect"], true);
        // Deliberate divergences from the platform's rendered peer config.
        assert_eq!(cfg["listen"]["endpoints"]["router"][0], "tcp/0.0.0.0:7448");
        assert_eq!(cfg["scouting"]["gossip"]["enabled"], true);
        assert!(cfg.get("adminspace").is_none());
        assert!(cfg.get("namespace").is_none());

        honez::config::Config::from_json5(&rendered).expect("honez accepts the enrolled shape");
    }

    /// The keys of a rendered `transport.link.tls` block, sorted, so a test can
    /// pin the exact surface instead of enumerating absences.
    fn tls_keys(tls: &serde_json::Value) -> Vec<&str> {
        let mut keys: Vec<&str> = tls
            .as_object()
            .expect("the tls block is a JSON object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        keys
    }

    #[test]
    fn rendered_tls_router_config_parses_as_honez_config() {
        // The authoritative schema check: honez must accept the rendered
        // `transport.link.tls` block (a wrong key would be silently dropped, so
        // the real validation is the handshake integration test in tests/honez.rs).
        let s = render_router_config(
            HonezNetProtocol::Tls,
            "0.0.0.0",
            7447,
            false,
            Vec::new(),
            Some(TlsConfig::server(
                PathBuf::from("/certs/leaf.pem"),
                PathBuf::from("/certs/leaf.key"),
            )),
            &test_router_id(),
        );
        honez::config::Config::from_json5(&s).expect("rendered tls router config parses");
        assert!(s.contains("tls/0.0.0.0:7447"));
    }

    #[test]
    fn federated_router_config_emits_connect_block_and_connect_tls() {
        // A local router: a plaintext `tcp/` listener for its own nodes, PLUS a
        // `tls/` connect endpoint federating it to a remote router, trusting
        // that router via a CA and presenting no identity of its own.
        let s = render_router_config(
            HonezNetProtocol::Tcp,
            "0.0.0.0",
            7448,
            true,
            vec!["tls/cap.honez.localhost:7443".to_string()],
            Some(TlsConfig::client(PathBuf::from("/certs/ca.pem"))),
            &test_router_id(),
        );
        let cfg: serde_json::Value =
            serde_json::from_str(&s).expect("rendered federated router config is JSON");

        assert_eq!(cfg["mode"], "router");
        // Local nodes still reach the router over plaintext loopback/LAN.
        assert_eq!(cfg["listen"]["endpoints"]["router"][0], "tcp/0.0.0.0:7448");
        // It federates out to the remote router over TLS, and keeps retrying so a
        // remote restart/reprovision is recovered (reconnect ⇒ `timeout_ms: -1`).
        assert_eq!(
            cfg["connect"]["endpoints"][0],
            "tls/cap.honez.localhost:7443"
        );
        assert_eq!(cfg["connect"]["timeout_ms"], -1);
        assert_eq!(cfg["connect"]["exit_on_failure"], false);
        // Connect-side trust only (verify the remote router's cert); no listener
        // identity, since the local listener is plaintext.
        let tls = &cfg["transport"]["link"]["tls"];
        assert_eq!(tls["root_ca_certificate"], "/certs/ca.pem");
        assert_eq!(tls["verify_name_on_connect"], true);
        assert!(tls.get("listen_certificate").is_none());

        // And the whole thing is a config honez accepts.
        honez::config::Config::from_json5(&s).expect("federated router config parses");
    }

    // ---- The wait of a message that may drop ----

    /// The wait honez reads from the rendered `spec`, as JSON text.
    fn wait_before_drop_honez_reads(spec: &HonezConfigSpec) -> String {
        wait_before_drop_in(&render_config(spec))
    }

    /// The wait honez reads from a peer config with `drop_wait`, as JSON
    /// text.
    fn peer_wait_before_drop(drop_wait: DropWait) -> String {
        wait_before_drop_honez_reads(&HonezConfigSpec {
            drop_wait,
            ..peer_spec(true, true)
        })
    }

    /// A harness config holds a message that may drop for
    /// [`HARNESS_DROP_WAIT`], under the key honez reads the wait from. Honez's
    /// config refuses a key it does not know, and the wait is read back from
    /// the parsed config, so a key honez ignores cannot pass.
    #[test]
    fn a_harness_config_renders_the_drop_wait_that_honez_reads() {
        assert_eq!(
            peer_wait_before_drop(DropWait::Harness),
            "1000000",
            "1 s in microseconds"
        );
    }

    /// A wait of the caller's choice renders as it is. A wait that honez's
    /// config cannot hold renders as the longest one it holds.
    #[test]
    fn a_wait_of_the_callers_choice_renders_up_to_the_longest_one_honez_holds() {
        assert_eq!(
            peer_wait_before_drop(DropWait::UpTo(Duration::from_secs(3600))),
            "3600000000",
            "1 h in microseconds"
        );
        assert_eq!(
            peer_wait_before_drop(DropWait::UpTo(Duration::MAX)),
            i64::MAX.to_string()
        );
    }

    /// A deployed config renders no transmit key, so honez keeps its own
    /// wait, which is far shorter than the harness one.
    #[test]
    fn a_deployed_config_keeps_the_drop_wait_of_honez() {
        let cfg = build_honez_config(&peer_spec(true, true));
        assert!(
            cfg.get("transport").is_none(),
            "a deployed plaintext config renders no transport block: {cfg}"
        );
        let honez_wait = honez_wait_before_drop();
        assert_eq!(peer_wait_before_drop(DropWait::Deployed), honez_wait);
        let honez_wait = Duration::from_micros(honez_wait.parse().expect("microseconds"));
        assert!(
            honez_wait < HARNESS_DROP_WAIT,
            "the harness wait must be the longer one: honez waits {honez_wait:?}"
        );
    }

    /// The TLS material and the wait are two entries of one `transport.link`
    /// block: neither replaces the other.
    #[test]
    fn a_tls_config_keeps_its_tls_block_beside_the_drop_wait() {
        let spec = HonezConfigSpec {
            drop_wait: DropWait::Harness,
            ..router_spec(
                HonezNetProtocol::Tls,
                "0.0.0.0",
                7447,
                false,
                Vec::new(),
                Some(TlsConfig::server(
                    PathBuf::from("/certs/leaf.pem"),
                    PathBuf::from("/certs/leaf.key"),
                )),
                &test_router_id(),
            )
        };

        let cfg = build_honez_config(&spec);
        assert_eq!(
            cfg["transport"]["link"]["tls"]["listen_certificate"],
            "/certs/leaf.pem"
        );
        assert_eq!(wait_before_drop_honez_reads(&spec), "1000000");
    }

    // ---- Workspace session namespace rendering ----

    /// The `namespace` key is rendered for application sessions (`Peer`/`Client`)
    /// and only for them: it is a session-level field, so a router (which only
    /// forwards between faces) must never carry one. A namespaced spec must also
    /// still parse as a real honez config.
    #[test]
    fn namespace_rendered_for_sessions_never_for_router() {
        let ns = Namespace::parse("550e8400-e29b-41d4-a716-446655440000").unwrap();

        // Peer session: namespace present with the workspace value.
        let peer = build_honez_config(&HonezConfigSpec {
            namespace: Some(ns.clone()),
            ..peer_spec(true, true)
        });
        assert_eq!(peer["namespace"], ns.as_str());
        render_config(&HonezConfigSpec {
            namespace: Some(ns.clone()),
            ..peer_spec(true, true)
        });

        // Client session: namespace present.
        let client = build_honez_config(&HonezConfigSpec {
            mode: SessionMode::Client,
            connect_endpoints: vec!["tcp/127.0.0.1:7448".to_string()],
            listen_endpoints: Vec::new(),
            reconnect: false,
            gossip: false,
            tls: None,
            namespace: Some(ns.clone()),
            id: None,
            drop_wait: DropWait::Deployed,
        });
        assert_eq!(client["namespace"], ns.as_str());

        // Router: even when a namespace is supplied it is NOT rendered, because a
        // router never opens an application session.
        let router = build_honez_config(&HonezConfigSpec {
            mode: SessionMode::Router,
            connect_endpoints: Vec::new(),
            listen_endpoints: vec!["tcp/0.0.0.0:7448".to_string()],
            reconnect: false,
            gossip: true,
            tls: None,
            namespace: Some(ns),
            id: Some(test_router_id()),
            drop_wait: DropWait::Deployed,
        });
        assert!(
            router.get("namespace").is_none(),
            "a router must never render a namespace: {router}"
        );

        // A session with no namespace omits the key entirely.
        let bare = build_honez_config(&peer_spec(false, true));
        assert!(bare.get("namespace").is_none());
    }
}
