use super::certificate_renewal::CertificateRenewal;
use super::core_node::CoreNodeRunner;
use super::federation_control::FederationControl;
use super::messaging_router::{MessagingRouter, teardown_budget_for};
use super::router_federation::RouterFederation;
use super::serve::{CompositeCommand, Serve};
use crate::error::{Error, Result};
use crate::log_export::LogExport;
use crate::messaging_engine::MessagingEngine;
use crate::state::DaemonState;
use auth::machine_proof::MachineCertificate;
use auth::{Enrollment, FederationIdentity};
use config::namespace::Namespace;
use daemon_config::consts::PeppyDirs;
use daemon_config::peppy_config::{MachineCertificatePaths, PeppyConfig};
use pmi::Messenger;
use pmi::MessengerAdapter;
use pmi::MockAdapter;
use pmi::RouterId;
use pmi::SubscriberBufferSizes;
use pmi::{HonezAdapter, HonezNetProtocol};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, watch};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

const DEFAULT_NODE_STARTUP_TIMEOUT: Duration = Duration::from_mins(10);

/// The address that the managed honez router listens on: the loopback
/// interface. Each client of the router is on this machine: the command
/// line, the processes of the nodes, the containers of Linux (which share the
/// network of the host), and the containers of macOS (whose Lima VM reaches
/// the loopback of the Mac as `host.lima.internal`). The nodes of another
/// machine reach this machine through the link that this router dials to the
/// cloud router of the project. The transport of this listener has no
/// authentication, so no host of the network can connect to it. An operator
/// who wants a router that the network reaches runs one (`honez.external`)
/// or pins its config (`ZENOH_CONFIG`).
const MANAGED_ROUTER_LISTEN_HOST: &str = config::consts::DEFAULT_MESSAGING_HOST;

pub(crate) struct ServeCommandBuilder {
    composite_command: CompositeCommand,
    /// Set by [`with_messaging_router`](Self::with_messaging_router) and
    /// handed to the core node runner in [`Self::build`].
    messaging: Option<MessagingChannels>,
    core_node_name: Option<String>,
    shutdown_token: Option<CancellationToken>,
    root_dir: PathBuf,
    /// The binary's compile-time git hash, recorded in the daemon state file.
    /// Passed in by the embedding binary (this crate reads no build-time env).
    git_hash: String,
    /// The peppy data root for this generation, threaded from
    /// [`ServeOptions`](crate::ServeOptions): the daemon state file, the
    /// federation control socket, and the core node's storage all derive
    /// their paths from it.
    peppy_dirs: PeppyDirs,
    peppy_config: PeppyConfig,
    /// This generation's identity, resolved once in
    /// [`with_messaging_router`](Self::with_messaging_router) from the
    /// enrollment on disk: the routing namespace (`local` when not enrolled,
    /// else the project id) that the daemon's own session, [`DaemonState`] and
    /// the core node (and thus every spawned node) open under, and the router
    /// id the enrollment pins. The federation task compares pokes against it,
    /// and an enrolled generation (one with a pinned id) arms the task that
    /// renews the peer certificate, with a managed router and with an
    /// operator-run one: the certificate of the peer expires in both.
    identity: FederationIdentity,
    /// The certificate of this machine, resolved in
    /// [`with_messaging_router`](Self::with_messaging_router): the one that
    /// the operator gives in `machine_certificate`, else the platform
    /// certificate of the enrollment. `None`: the core node takes no
    /// call of another machine.
    machine_certificate: Option<MachineCertificate>,
    /// The managed honez router of this generation, set by
    /// [`with_messaging_router`](Self::with_messaging_router). `None` for an
    /// external router (the operator owns its identity and its federation) and
    /// for the non-honez engines, which arm no federation task and bind no
    /// control socket.
    managed_router: Option<ManagedRouter>,
    /// The shared coordinator token for this generation: cloned into every serve
    /// task (so a restart/stop unparks them for graceful teardown) and handed to
    /// [`Serve`] (which cancels it on its way out). Created per generation.
    teardown_token: CancellationToken,
}

/// The handles [`ServeCommandBuilder::with_messaging_router`] creates for one
/// messaging router.
struct MessagingChannels {
    /// The daemon's shared messenger.
    messenger: Arc<Mutex<Messenger>>,
    /// The startup gate the core node waits on: the router sets it once the
    /// daemon's session is open.
    messaging_ready: watch::Receiver<bool>,
    /// The sender the core node runner signals once its teardown is done. The
    /// messaging router holds the receiver and waits on it before it closes
    /// the session.
    core_node_done_tx: watch::Sender<bool>,
}

/// What [`ServeCommandBuilder::build`] needs to know about a managed honez
/// router.
struct ManagedRouter {
    /// The router's transport identity: the enrollment's honez id when
    /// enrolled, a fresh per-boot id otherwise. Recorded in [`DaemonState`] so
    /// the CLI can tell the generation it poked from the one that replaced it.
    router_id: RouterId,
    /// Whether the router runs an operator-pinned `ZENOH_CONFIG`, so its
    /// federation is the operator's and a poke verifies nothing.
    pinned: bool,
}

impl ServeCommandBuilder {
    pub(crate) fn new(
        root_dir: impl Into<PathBuf>,
        git_hash: impl Into<String>,
        peppy_dirs: PeppyDirs,
    ) -> Self {
        Self {
            composite_command: CompositeCommand::default(),
            messaging: None,
            core_node_name: None,
            shutdown_token: None,
            root_dir: root_dir.into(),
            git_hash: git_hash.into(),
            peppy_dirs,
            peppy_config: PeppyConfig::default(),
            // The identity of the mock/other engines, which read no enrollment;
            // the honez path overwrites this in `with_messaging_router`.
            identity: FederationIdentity::of(None),
            machine_certificate: None,
            managed_router: None,
            teardown_token: CancellationToken::new(),
        }
    }

    /// Supplies the daemon-global config (messaging mode + subscriber buffer sizes)
    /// read once at startup. Must be called before
    /// [`with_messaging_router`](Self::with_messaging_router) so the daemon's own
    /// session is built in the configured mode.
    pub(crate) fn with_peppy_config(mut self, peppy_config: PeppyConfig) -> Self {
        self.peppy_config = peppy_config;
        self
    }

    pub(crate) fn with_shutdown_token(mut self, token: CancellationToken) -> Self {
        self.shutdown_token = Some(token);
        self
    }

    pub(crate) fn messenger_handle(&self) -> Option<Arc<Mutex<Messenger>>> {
        self.messaging
            .as_ref()
            .map(|messaging| Arc::clone(&messaging.messenger))
    }

    /// Selects the messaging engine and adds the messaging router task, which
    /// carries the messages between the nodes and between the nodes and the
    /// daemon.
    pub(crate) fn with_messaging_router(mut self, engine: MessagingEngine) -> Result<Self> {
        let adapter = match engine {
            MessagingEngine::Honez => MessengerAdapter::Honez(self.build_honez_adapter()?),
            MessagingEngine::Mock => MessengerAdapter::Mock(MockAdapter::default()),
        };
        let messenger = Arc::new(Mutex::new(Messenger::new(adapter)));
        let (messaging_ready_tx, messaging_ready_rx) = watch::channel(false);
        // Shutdown-side counterpart of `messaging_ready`: the core node signals
        // this once teardown finishes, releasing the router to close the session.
        let (core_node_done_tx, core_node_done_rx) = watch::channel(false);
        // Keep the session open until the core node's worst-case teardown
        // finishes (cooperative node shutdown rides over it). Derived from the
        // same force_kill_deadline the teardown uses; see `teardown_budget_for`.
        let teardown_budget = teardown_budget_for(self.peppy_config.lifecycle.shutdown_grace_secs);
        self.messaging = Some(MessagingChannels {
            messenger: Arc::clone(&messenger),
            messaging_ready: messaging_ready_rx,
            core_node_done_tx,
        });
        self.composite_command =
            self.composite_command
                .add_async_command(Box::new(MessagingRouter::new(
                    messenger,
                    messaging_ready_tx,
                    core_node_done_rx,
                    teardown_budget,
                    self.teardown_token.clone(),
                )));
        Ok(self)
    }

    /// Builds the honez adapter of this generation and records the identity
    /// the enrollment on disk gives it.
    fn build_honez_adapter(&mut self) -> Result<HonezAdapter> {
        // Reconnecting session: if the router watchdog respawns honezd,
        // the daemon's own session re-establishes (and re-declares the
        // core node's services) instead of going silent. The session's
        // topology (peer vs router-relay) and subscriber buffer sizes come
        // from the daemon-global config read at startup.
        let subscriber_buffers =
            SubscriberBufferSizes::from(self.peppy_config.honez.subscriber_buffers());

        // This generation's identity comes from the enrollment on disk:
        // not enrolled means a standalone router under `local`; enrolled
        // means the platform-minted router id, the project namespace,
        // and a mutual-TLS link to the project's cloud router, all fixed
        // for the life of the generation. A malformed enrollment fails
        // startup loudly rather than silently booting standalone.
        let enrollment = enrollment_of(&self.peppy_dirs)?;
        self.identity = FederationIdentity::of(enrollment.as_ref());
        self.machine_certificate = machine_certificate_of(
            self.peppy_config.machine_certificate.as_ref(),
            enrollment.as_ref(),
            &self.peppy_dirs,
        )?;

        let gossip = self.peppy_config.honez.gossip();
        let external_endpoint = self
            .peppy_config
            .honez
            .external_endpoint()
            .map(str::to_string);
        let adapter = match external_endpoint {
            // An operator-run router keeps its own identity and its own
            // federation; only the session namespace follows the
            // enrollment here.
            Some(endpoint) => {
                HonezAdapter::with_external_router(&endpoint, gossip, subscriber_buffers)?
            }
            None => self.managed_router_adapter(enrollment.as_ref(), gossip, subscriber_buffers)?,
        };
        Ok(adapter
            .with_session_reconnect()
            .with_namespace(Some(self.identity.namespace.clone())))
    }

    /// Builds the managed honez router: standalone under a per-boot id when
    /// not enrolled; under the platform-minted id, dialing every endpoint of
    /// the project's cloud router over mutual TLS, when enrolled. Records the router for
    /// [`Self::build`] to arm the federation task and the control socket.
    fn managed_router_adapter(
        &mut self,
        enrollment: Option<&Enrollment>,
        gossip: bool,
        subscriber_buffers: SubscriberBufferSizes,
    ) -> Result<HonezAdapter> {
        let (router_id, connect_endpoints, tls) = match enrollment {
            Some(enrollment) => {
                if enrollment.certificate.is_expired(auth::storage::now_unix()) {
                    warn!(
                        "the platform peer certificate has expired; the cloud router refuses \
                         this daemon's link until the daemon renews the certificate, which \
                         needs a session (`peppy platform login`), or until `peppy platform \
                         enroll --replace` mints a new one"
                    );
                }
                (
                    enrollment.document.honez_id.clone(),
                    enrollment.document.endpoints.locators(),
                    Some(enrollment.federation_tls()),
                )
            }
            None => (RouterId::generate(), Vec::new(), None),
        };
        let adapter = HonezAdapter::with_router(
            HonezNetProtocol::Tcp,
            MANAGED_ROUTER_LISTEN_HOST,
            extract_messaging_port(),
            gossip,
            subscriber_buffers,
            connect_endpoints,
            tls,
            router_id.clone(),
        )?;
        self.managed_router = Some(ManagedRouter {
            router_id,
            pinned: adapter.router_config_is_pinned(),
        });
        Ok(adapter)
    }

    pub(crate) fn with_core_node_name(mut self, core_node_name: Option<String>) -> Self {
        self.core_node_name = core_node_name;
        self
    }

    pub(crate) fn build(mut self) -> Result<Serve> {
        let Some(messaging) = self.messaging else {
            warn!("Commands listener requires a messaging router");
            return Err(Error::MissingMessagingRouter);
        };
        // Precedence: `--core-node-name` beats the config's
        // `core_node_name`; both absent ⇒ `None`, and the core node
        // derives its machine-specific default. Resolved (and an explicit
        // name validated) here, before `peppy_config` is moved into the
        // runner.
        let resolved_core_node_name = resolve_core_node_name(
            self.core_node_name,
            self.peppy_config.core_node_name.clone(),
        )?;
        // Capture the shutdown grace before `peppy_config` is moved into
        // the runner, so the daemon state file can advertise it to clients.
        let shutdown_grace_secs = self.peppy_config.lifecycle.shutdown_grace_secs;
        // Federated daemons (a managed router with configured `connect`
        // links: the project's cloud router when enrolled, or an
        // operator-pinned mesh) hold the boot presence claim open for the
        // settle window, so the claim observes an incumbent whose token is
        // still propagating across the freshly-established links.
        // Standalone routers (and the mock/external engines) are
        // authoritative immediately and skip the wait. The probe only reads
        // the active router config; nothing has started yet.
        let has_router_links = messaging
            .messenger
            .blocking_lock()
            .router_links_probe()
            .is_some();
        let name_claim_settle = if has_router_links {
            core_node::NAME_CLAIM_LINKED_SETTLE
        } else {
            Duration::ZERO
        };
        let log_export = LogExport::from_config(&self.peppy_config, &self.peppy_dirs)?;
        let core_node = CoreNodeRunner::new(
            Arc::clone(&messaging.messenger),
            resolved_core_node_name,
            DEFAULT_NODE_STARTUP_TIMEOUT,
            config::node::SetupTimeout::DEFAULT,
            self.root_dir.clone(),
            self.peppy_dirs.clone(),
            messaging.messaging_ready,
            self.peppy_config,
            self.identity.namespace.clone(),
            name_claim_settle,
            self.teardown_token.clone(),
            messaging.core_node_done_tx,
            log_export,
            self.machine_certificate,
        )?;

        // Write the daemon state file with the core node name. The
        // namespace and router identity are recorded here, before the
        // control socket binds (below), so a CLI control session that
        // reads it never sees a half-set generation.
        let core_node_name = core_node.node_name().to_string();
        let daemon_state = {
            let messenger = messaging.messenger.blocking_lock();
            daemon_state_for_messenger(
                &messenger,
                &core_node_name,
                &self.git_hash,
                shutdown_grace_secs,
                self.identity.namespace.clone(),
                self.managed_router
                    .as_ref()
                    .map(|router| router.router_id.clone()),
                self.peppy_dirs.command_line_key_path(),
            )
        };
        let state_path = DaemonState::state_file_in(self.peppy_dirs.root());
        DaemonState::write_to(&state_path, &daemon_state)
            .map_err(|e| Error::ExecutionFailed(format!("Failed to write daemon state: {e}")))?;
        info!(
            "Daemon state written to {} with core_node_name={}",
            state_path.display(),
            core_node_name
        );

        self.composite_command = self
            .composite_command
            .add_async_command(Box::new(core_node));

        // The federation task and its control socket (managed honez only). The
        // router already boots federated or standalone from the enrollment; the
        // task answers `peppy platform enroll`/`unenroll` pokes by restarting the
        // generation when the enrollment changed its identity and by verifying
        // the link when it did not. External honez and the mock engine have no
        // control channel and never restart through this path.
        let mut restart_rx: Option<watch::Receiver<bool>> = None;
        if let Some(router) = self.managed_router.take() {
            // Poke channel: the control socket reaches the federation task
            // through it. Bounded + tiny: pokes are rare and serviced one at a time.
            let (trigger_tx, trigger_rx) = tokio::sync::mpsc::channel(8);
            // Restart signal: the control handler raises it after it has
            // written (or failed to write) the `Restarting` ack; the serve
            // coordinator observes it.
            let (restart_tx, restart_signal_rx) = watch::channel(false);
            restart_rx = Some(restart_signal_rx);
            self.composite_command =
                self.composite_command
                    .add_async_command(Box::new(RouterFederation::new(
                        // The data root the task re-reads the enrollment from.
                        self.peppy_dirs.clone(),
                        trigger_rx,
                        self.identity.clone(),
                        router.pinned,
                        self.teardown_token.clone(),
                    )));

            // Control socket the CLI pokes. Derived from this run's `PeppyDirs`
            // (the same root the CLI resolves by default), so the two agree
            // without a discovery handshake.
            let socket_path = crate::control::federation_control_socket_path(&self.peppy_dirs);
            self.composite_command =
                self.composite_command
                    .add_async_command(Box::new(FederationControl::new(
                        socket_path,
                        trigger_tx,
                        restart_tx,
                        self.teardown_token.clone(),
                    )));
        }

        if self.identity.router_id.is_some() {
            self.composite_command =
                self.composite_command
                    .add_async_command(Box::new(CertificateRenewal::new(
                        self.peppy_dirs.clone(),
                        self.teardown_token.clone(),
                    )));
        }

        let mut serve = Serve::new(self.composite_command).with_teardown_token(self.teardown_token);
        if let Some(rx) = restart_rx {
            serve = serve.with_restart_rx(rx);
        }
        let serve = match self.shutdown_token {
            Some(token) => serve.with_shutdown_token(token),
            None => serve,
        };
        Ok(serve)
    }
}

/// Builds the state-file payload from the messenger endpoint selected by the
/// builder. Keeping endpoint extraction and [`DaemonState::new`] together makes
/// the full locator (including an operator-configured host and port) the single
/// source used by [`ServeCommandBuilder::build`]. A backend with no locator
/// (the mock) records the default loopback host and the messenger's port.
/// The platform enrollment of the machine of `dirs`, as each start of the
/// daemon reads it: `None` when the machine is not enrolled. An enrollment
/// that does not read fails the start.
pub(crate) fn enrollment_of(dirs: &PeppyDirs) -> Result<Option<Enrollment>> {
    auth::enrollment::load(dirs).map_err(|error| {
        Error::ExecutionFailed(format!(
            "could not read this machine's platform enrollment: {error}"
        ))
    })
}

/// The certificate of this machine: the one that the operator gives, else the
/// platform certificate of `enrollment`, else none. A certificate that does
/// not read fails the start of the daemon, as a broken enrollment does, and
/// its message names the remedy of an unreadable enrollment of `dirs`.
pub(crate) fn machine_certificate_of(
    operator: Option<&MachineCertificatePaths>,
    enrollment: Option<&Enrollment>,
    dirs: &PeppyDirs,
) -> Result<Option<MachineCertificate>> {
    let certificate = match (operator, enrollment) {
        (Some(paths), _) => MachineCertificate::of_operator(
            &paths.certificate,
            &paths.private_key,
            &paths.trust_anchor,
        )
        .map_err(|error| {
            Error::ExecutionFailed(format!(
                "could not read the machine_certificate of the peppy config: {error}"
            ))
        })?,
        (None, Some(enrollment)) => {
            MachineCertificate::of_enrollment(enrollment).map_err(|error| {
                Error::ExecutionFailed(format!(
                    "could not read the platform certificate of this machine: {error}; {}",
                    auth::enrollment::unreadable_remedy(dirs)
                ))
            })?
        }
        (None, None) => return Ok(None),
    };
    Ok(Some(certificate))
}

fn daemon_state_for_messenger(
    messenger: &Messenger,
    core_node_name: &str,
    git_hash: &str,
    shutdown_grace_secs: u64,
    namespace: Namespace,
    router_id: Option<RouterId>,
    command_line_key: PathBuf,
) -> DaemonState {
    let (messaging_host, messaging_port) = messenger.messaging_locator().map_or_else(
        || {
            (
                config::consts::DEFAULT_MESSAGING_HOST.to_string(),
                messenger.messaging_port(),
            )
        },
        |endpoint| (endpoint.host().to_string(), endpoint.port()),
    );
    DaemonState::new(
        core_node_name,
        messaging_host,
        messaging_port,
        git_hash,
        shutdown_grace_secs,
        namespace,
        router_id,
        command_line_key,
    )
}

/// Extracts the messaging port from the environment variable, falling back to the default port.
pub(crate) fn extract_messaging_port() -> u16 {
    std::env::var(daemon_config::consts::PEPPY_MESSAGING_PORT_VAR_NAME)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(config::consts::DEFAULT_MESSAGING_PORT)
}

/// Resolves the core-node name for one daemon generation: the
/// `--core-node-name` flag wins, else `core_node_name` from
/// `peppy_config.json5`, else `None` (the core node derives its
/// machine-specific default). An explicit name is validated with the same
/// `Name` rules (and length cap) the daemon applies, so a bad flag value fails
/// here with an actionable error instead of panicking inside `CoreNode::new`.
fn resolve_core_node_name(flag: Option<String>, config: Option<String>) -> Result<Option<String>> {
    let (name, source) = match (flag, config) {
        (Some(name), _) => (name, "--core-node-name"),
        (None, Some(name)) => (name, "core_node_name in peppy_config.json5"),
        (None, None) => return Ok(None),
    };
    if let Err(reason) = config::runtime::CoreNodeName::new(name.as_str()) {
        return Err(Error::ExecutionFailed(format!(
            "invalid core node name {name:?} (from {source}): {reason}"
        )));
    }
    Ok(Some(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    #[expect(
        clippy::unnecessary_wraps,
        reason = "a test shorthand for a value that the code under test gives wrapped"
    )]
    fn some(s: &str) -> Option<String> {
        Some(s.to_string())
    }

    #[test]
    fn flag_beats_config() {
        let resolved = resolve_core_node_name(some("from-flag"), some("from-config"))
            .expect("both names valid");
        assert_eq!(resolved.as_deref(), Some("from-flag"));
    }

    #[test]
    fn config_beats_derivation() {
        let resolved = resolve_core_node_name(None, some("from-config")).expect("valid name");
        assert_eq!(resolved.as_deref(), Some("from-config"));
    }

    #[test]
    fn absent_everywhere_passes_none_through_to_derivation() {
        let resolved = resolve_core_node_name(None, None).expect("nothing to validate");
        assert_eq!(resolved, None);
    }

    /// An invalid `--core-node-name` must come back as an actionable
    /// `ExecutionFailed`, not reach `CoreNode::new`'s `Name::new(...).unwrap()`
    /// panic path.
    #[test]
    fn invalid_explicit_name_errors_instead_of_panicking() {
        for bad in ["", "has space", "robot/7"] {
            let err = resolve_core_node_name(some(bad), None)
                .expect_err("an invalid explicit name must be rejected");
            let msg = err.to_string();
            assert_matches!(
                err,
                Error::ExecutionFailed(_),
                "expected ExecutionFailed for {bad:?}, got: {msg}"
            );
            assert!(
                msg.contains("--core-node-name"),
                "the error names the flag the bad value came from: {msg}"
            );
        }
    }

    /// The flag enforces the same length cap the config file does, so the two
    /// sources cannot diverge on what a valid name is.
    #[test]
    fn explicit_name_length_cap_matches_the_config_cap() {
        let max = "n".repeat(config::runtime::MAX_CORE_NODE_NAME_LEN);
        assert_eq!(
            resolve_core_node_name(some(&max), None)
                .expect("boundary length accepted")
                .as_deref(),
            Some(max.as_str())
        );

        let over = "n".repeat(config::runtime::MAX_CORE_NODE_NAME_LEN + 1);
        let err = resolve_core_node_name(None, some(&over))
            .expect_err("an over-long name must be rejected");
        assert!(
            err.to_string()
                .contains("core_node_name in peppy_config.json5"),
            "the error names the config source: {err}"
        );
    }

    /// Pins the complete production handoff for an operator-run router:
    /// `PeppyConfig` selects the external PMI constructor, that constructor
    /// retains the non-default dial locator, and the same helper `build()` calls
    /// copies its host + port into `DaemonState`.
    #[test]
    fn external_router_endpoint_flows_from_config_through_builder_into_daemon_state() {
        const ENDPOINT: &str = "tcp/honez-router.regression.test:17555";
        let peppy_config = PeppyConfig {
            honez: daemon_config::peppy_config::HonezConfig::External(
                daemon_config::peppy_config::ExternalHonezConfig {
                    endpoint: ENDPOINT.to_string(),
                },
            ),
            ..PeppyConfig::default()
        };

        let builder =
            ServeCommandBuilder::new("/unused", "regression-git-hash", PeppyDirs::new("/unused"))
                .with_peppy_config(peppy_config)
                .with_messaging_router(MessagingEngine::Honez)
                .expect("build external messaging adapter without starting it");
        assert!(
            builder.managed_router.is_none(),
            "external mode must not arm router federation"
        );
        let messenger = builder
            .messenger_handle()
            .expect("builder retains its messenger");
        let messenger = messenger.blocking_lock();

        let adapter = match &messenger.adapter {
            MessengerAdapter::Honez(adapter) => adapter,
            MessengerAdapter::Mock(_) => panic!("honez config must select the Honez adapter"),
        };
        assert_eq!(adapter.client_locator().to_string(), ENDPOINT);
        assert_eq!(
            adapter.client_endpoint(),
            ("honez-router.regression.test", 17555)
        );
        assert!(
            !messenger.router_config_is_pinned(),
            "an external router is the operator's, never a pinned managed config"
        );

        let state = daemon_state_for_messenger(
            &messenger,
            "regression-core",
            "regression-git-hash",
            42,
            Namespace::local(),
            builder
                .managed_router
                .as_ref()
                .map(|router| router.router_id.clone()),
            "/peppy/credentials/command_line.key".into(),
        );
        assert_eq!(state.messaging_host, "honez-router.regression.test");
        assert_eq!(state.messaging_port, 17555);
        assert_eq!(
            state.router_id, None,
            "an external router's identity is the operator's, not recorded"
        );
        assert!(
            !state.has_federation_control(),
            "external mode must record no federation control channel in the daemon state"
        );
    }

    fn managed_builder(data_root: &std::path::Path) -> ServeCommandBuilder {
        let peppy_config = PeppyConfig {
            honez: daemon_config::peppy_config::HonezConfig::Managed(
                daemon_config::peppy_config::ManagedHonezConfig::default(),
            ),
            ..PeppyConfig::default()
        };
        ServeCommandBuilder::new("/unused", "regression-git-hash", PeppyDirs::new(data_root))
            .with_peppy_config(peppy_config)
            .with_messaging_router(MessagingEngine::Honez)
            .expect("build managed messaging adapter without starting it")
    }

    /// Not enrolled: a standalone router under `local`, with a per-boot
    /// identity, and the federation task armed against exactly that.
    #[test]
    fn an_unenrolled_managed_root_boots_a_standalone_router_under_local() {
        let data_root = tempfile::tempdir().expect("temp data root");
        let builder = managed_builder(data_root.path());

        let router = builder
            .managed_router
            .as_ref()
            .expect("managed mode must arm router federation");
        assert!(!router.pinned);
        assert_eq!(
            builder.identity,
            FederationIdentity::of(None),
            "a machine that is not enrolled runs under `local` and renews no certificate"
        );
        let messenger = builder.messenger_handle().expect("messenger");
        assert!(
            messenger.blocking_lock().router_links_probe().is_none(),
            "a standalone router dials no upstream"
        );
    }

    use auth::test_support::{PROJECT, ZID};

    /// Enrolls the machine under `data_root` in [`PROJECT`] as [`ZID`], with
    /// a certificate that is valid now.
    fn write_enrollment(data_root: &std::path::Path) {
        auth::test_support::write_enrollment(
            &PeppyDirs::new(data_root),
            auth::test_support::enrollment_document(),
        );
    }

    /// Enrolled: the router boots under the enrollment's id and namespace,
    /// dialing the project's cloud router, the federation task is armed
    /// against that identity, and the certificate renewal is armed.
    #[test]
    fn an_enrolled_root_boots_the_router_federated_under_the_enrollment_identity() {
        let data_root = tempfile::tempdir().expect("temp data root");
        write_enrollment(data_root.path());

        let builder = managed_builder(data_root.path());

        assert_eq!(
            builder.identity,
            FederationIdentity {
                namespace: Namespace::parse(PROJECT).unwrap(),
                router_id: Some(RouterId::parse(ZID).unwrap()),
            }
        );
        let router = builder.managed_router.as_ref().expect("armed");
        assert_eq!(router.router_id, RouterId::parse(ZID).unwrap());
        let messenger = builder.messenger_handle().expect("messenger");
        let probe = messenger
            .blocking_lock()
            .router_links_probe()
            .expect("an enrolled router dials the cloud router");
        assert_eq!(
            probe.endpoints(),
            ["tls/rtr-a-p.example:7447", "tls/rtr-b-p.example:7447"]
        );
    }

    /// An operator-run router: the federation is the operator's, and the peer
    /// certificate of the enrolled machine is renewed as with a managed router.
    #[test]
    fn an_enrolled_root_with_an_external_router_renews_its_certificate() {
        let data_root = tempfile::tempdir().expect("temp data root");
        write_enrollment(data_root.path());
        let peppy_config = PeppyConfig {
            honez: daemon_config::peppy_config::HonezConfig::External(
                daemon_config::peppy_config::ExternalHonezConfig {
                    endpoint: "tcp/honez-router.regression.test:17555".to_string(),
                },
            ),
            ..PeppyConfig::default()
        };

        let builder = ServeCommandBuilder::new(
            "/unused",
            "regression-git-hash",
            PeppyDirs::new(data_root.path()),
        )
        .with_peppy_config(peppy_config)
        .with_messaging_router(MessagingEngine::Honez)
        .expect("build external messaging adapter without starting it");

        assert!(builder.managed_router.is_none());
        assert_eq!(
            builder.identity,
            FederationIdentity {
                namespace: Namespace::parse(PROJECT).unwrap(),
                router_id: Some(RouterId::parse(ZID).unwrap()),
            },
            "an enrolled machine renews its certificate under an operator-run router too"
        );
    }

    /// A present but broken enrollment fails startup rather than booting a
    /// standalone router that would silently leave the project.
    #[test]
    fn a_broken_enrollment_fails_the_build() {
        let data_root = tempfile::tempdir().expect("temp data root");
        let dirs = PeppyDirs::new(data_root.path());
        std::fs::create_dir_all(dirs.peer_dir()).unwrap();
        std::fs::write(dirs.peer_dir().join("enrollment.json5"), "{ version: 2 }").unwrap();
        let peppy_config = PeppyConfig {
            honez: daemon_config::peppy_config::HonezConfig::Managed(
                daemon_config::peppy_config::ManagedHonezConfig::default(),
            ),
            ..PeppyConfig::default()
        };

        let Err(err) = ServeCommandBuilder::new("/unused", "hash", dirs)
            .with_peppy_config(peppy_config)
            .with_messaging_router(MessagingEngine::Honez)
        else {
            panic!("a malformed enrollment must fail startup");
        };
        assert!(
            err.to_string().contains("platform enrollment"),
            "the error names the enrollment: {err}"
        );
    }
}
