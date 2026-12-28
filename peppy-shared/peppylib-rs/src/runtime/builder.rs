use std::path::PathBuf;
use std::sync::Arc;

use super::CancellationToken;
use tokio::sync::oneshot;
use tracing::info;

use crate::error::{Error, Result};
use crate::runtime::TaskHandle;
use crate::runtime::node_runner::NodeRunner;
use crate::runtime::processor::Processor;
use crate::services::binding_update::listen_for_binding_update;
use crate::services::endpoints::listen_for_node_endpoints;
use crate::services::health::listen_for_node_health;
use crate::services::observation_update::listen_for_observation_update;
use crate::services::peer_update::listen_for_peer_update;
use crate::services::ready::listen_for_node_ready;
use crate::services::shutdown::listen_for_shutdown;
use crate::services::topic_stats::listen_for_node_topic_stats;
use crate::services::write_access::{listen_for_write_admission, listen_for_write_turn_update};
use config::consts::{DEFAULT_MESSAGING_HOST, DEFAULT_MESSAGING_PORT, NODE_CONFIG_FILE};
use config::node::NodeConfig;

/// Resolved execution mode for the node runtime
#[derive(Debug, Clone)]
pub(crate) enum ExecutionMode {
    /// Daemon mode - managed by CLI via `PEPPY_RUNTIME_CONFIG`
    Daemon,
    /// Standalone mode with configuration. Boxed because the config carries a
    /// map per daemon-less seeding kind and the sibling variant carries nothing,
    /// so inlining it would size every `ExecutionMode` for the rarer case.
    Standalone(Box<StandaloneConfig>),
}

/// One pair a standalone pairing slot holds at boot: the peer's identity and
/// the copy it belongs to, `None` outside a copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerPin {
    pub info: crate::messaging::PeerInfo,
    pub copy: Option<String>,
}

/// One producer a standalone consumer slot binds at boot: the machine it runs
/// on and how the seed names its instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundPin {
    pub core_node: String,
    pub instance: PinnedInstance,
}

/// How a standalone seed names a producer's instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinnedInstance {
    /// An instance the launcher deploys outside any copy, under the id it
    /// runs as.
    AsWritten(String),
    /// An instance of a copy: the copy's name and the id the copy's fragment
    /// wrote for it. The node starts it under the id a launch mints from the
    /// two, and the member it reads carries both. Each half is checked as a
    /// name when the node starts, as [`PeerPin`]'s copy is.
    InCopy { copy: String, instance_id: String },
}

/// Configuration for standalone execution.
///
/// All fields are optional with sensible defaults:
/// - `messaging_host`: `DEFAULT_MESSAGING_HOST` ("127.0.0.1")
/// - `messaging_port`: `DEFAULT_MESSAGING_PORT` (7448)
/// - `instance_id`: "standalone"
/// - `node_name`: from peppy.json5 manifest
/// - `parameters`: empty (must be provided if node requires them)
#[derive(Debug, Clone, Default)]
pub struct StandaloneConfig {
    /// Runtime parameters (if None, defaults to empty)
    pub parameters: Option<serde_json::Value>,
    /// Node name override (if None, uses peppy.json5 manifest name)
    pub node_name: Option<String>,
    /// Instance ID (defaults to "standalone")
    pub instance_id: Option<String>,
    /// Messaging host (defaults to `DEFAULT_MESSAGING_HOST`)
    pub messaging_host: Option<String>,
    /// Messaging port (defaults to `DEFAULT_MESSAGING_PORT`)
    pub messaging_port: Option<u16>,
    /// Daemon-less stand-in for a launcher's `framework.clock`: the one clock
    /// this node reads, and its role in that clock's domain. Lands verbatim in
    /// the node's resolved `framework` block, so [`crate::clock::for_node`]
    /// and [`crate::clock::ClockPublisher::for_node`] resolve it exactly as
    /// under a launch. Wall time is the default; a consumer binding has no
    /// time to read until its publisher ticks, which under the generated test
    /// harness is the harness's clock stand-in, driven by the test.
    pub clock: config::runtime::ClockBinding,
    /// Daemon-less pairing pins: the pairs each declared pairing slot (keyed
    /// by its `link_id`) holds at boot, standing in for the set the daemon
    /// stamps into a spawned node's boot config. A scalar slot holds at most
    /// one.
    pub peer_pins: std::collections::BTreeMap<String, Vec<PeerPin>>,
    /// Daemon-less consumer-slot bindings: the ordered producer set bound
    /// to each declared `depends_on` slot (keyed by its `link_id`), standing
    /// in for the launcher's validated binding map during standalone
    /// development. Each slot's set must satisfy the slot's declared
    /// cardinality at startup, exactly as a daemon launch would have
    /// enforced at plan time.
    pub bound_producers: std::collections::BTreeMap<String, Vec<BoundPin>>,
    /// Daemon-less observer membership: the ordered pairing set each declared
    /// `pairing_observers` slot observes (keyed by its `link_id`), standing in
    /// for the member set the daemon stamps into a spawned node's boot config.
    /// Each slot's set must satisfy the slot's declared cardinality at
    /// startup, exactly as a daemon launch would have enforced at plan time.
    pub observed_sources: std::collections::BTreeMap<String, Vec<crate::messaging::ObservedSource>>,
}

impl StandaloneConfig {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set runtime parameters from any serializable type.
    ///
    /// # Example
    /// ```ignore
    /// #[derive(serde::Serialize)]
    /// struct MyParams {
    ///     threshold: f64,
    ///     enabled: bool,
    /// }
    ///
    /// let config = StandaloneConfig::new()
    ///     .with_parameters(&MyParams { threshold: 0.5, enabled: true });
    /// ```
    #[must_use]
    pub fn with_parameters<T: serde::Serialize>(mut self, params: &T) -> Self {
        self.parameters =
            Some(serde_json::to_value(params).expect("parameters must be serializable"));
        self
    }

    /// Set runtime parameters from a raw JSON value.
    #[must_use]
    pub fn with_parameters_json(mut self, params: serde_json::Value) -> Self {
        self.parameters = Some(params);
        self
    }

    /// Set instance ID (defaults to "standalone")
    #[must_use]
    pub fn with_instance_id(mut self, id: impl Into<String>) -> Self {
        self.instance_id = Some(id.into());
        self
    }

    /// Set node name (defaults to peppy.json5 manifest name)
    #[must_use]
    pub fn with_node_name(mut self, name: impl Into<String>) -> Self {
        self.node_name = Some(name.into());
        self
    }

    /// Set messaging host (defaults to `DEFAULT_MESSAGING_HOST`)
    #[must_use]
    pub fn with_messaging_host(mut self, host: impl Into<String>) -> Self {
        self.messaging_host = Some(host.into());
        self
    }

    /// Set messaging port (defaults to `DEFAULT_MESSAGING_PORT`)
    #[must_use]
    pub fn with_messaging_port(mut self, port: u16) -> Self {
        self.messaging_port = Some(port);
        self
    }

    /// Set both messaging host and port
    #[must_use]
    pub fn with_messaging(mut self, host: impl Into<String>, port: u16) -> Self {
        self.messaging_host = Some(host.into());
        self.messaging_port = Some(port);
        self
    }

    /// Bind the node to `clock`, the standalone spelling of a launcher's
    /// `framework: { clock: "<domain>" }` and of the publisher a domain
    /// declaration names. Wall time is the default.
    #[must_use]
    pub fn with_clock(mut self, clock: config::runtime::ClockBinding) -> Self {
        self.clock = clock;
        self
    }

    /// Pre-pair the pairing slot at `link_id` to the peer at
    /// `(peer_core_node, peer_instance_id)` whose complementary slot is
    /// `peer_link_id`. Repeat calls with the same `link_id` accumulate in
    /// call order, mirroring how repeated `--link KEY@instance` flags fill a
    /// multi slot; a scalar slot takes at most one, and a second one fails
    /// startup. Standalone-mode stand-in for the daemon's pair delivery;
    /// ignored (with a warning) if the manifest declares no such slot.
    #[must_use]
    pub fn with_peer_pin(
        self,
        link_id: impl Into<String>,
        peer_core_node: impl Into<String>,
        peer_instance_id: impl Into<String>,
        peer_link_id: impl Into<String>,
    ) -> Self {
        self.push_peer_pin(
            link_id,
            peer_core_node,
            peer_instance_id,
            peer_link_id,
            None,
        )
    }

    /// [`with_peer_pin`](Self::with_peer_pin) for a peer that belongs to the
    /// copy named `copy`, as a `stack join` stamps it: the member the node
    /// reads for this pair carries that copy name.
    #[must_use]
    pub fn with_peer_pin_in_copy(
        self,
        link_id: impl Into<String>,
        peer_core_node: impl Into<String>,
        peer_instance_id: impl Into<String>,
        peer_link_id: impl Into<String>,
        copy: impl Into<String>,
    ) -> Self {
        self.push_peer_pin(
            link_id,
            peer_core_node,
            peer_instance_id,
            peer_link_id,
            Some(copy.into()),
        )
    }

    fn push_peer_pin(
        mut self,
        link_id: impl Into<String>,
        peer_core_node: impl Into<String>,
        peer_instance_id: impl Into<String>,
        peer_link_id: impl Into<String>,
        copy: Option<String>,
    ) -> Self {
        self.peer_pins
            .entry(link_id.into())
            .or_default()
            .push(PeerPin {
                info: crate::messaging::PeerInfo {
                    producer: crate::messaging::ProducerRef::new(
                        peer_core_node.into(),
                        peer_instance_id.into(),
                    ),
                    peer_link_id: peer_link_id.into(),
                },
                copy,
            });
        self
    }

    /// Append the producer at `(producer_core_node, producer_instance_id)`
    /// to the bound set of the consumer slot at `link_id`. Repeat calls
    /// with the same `link_id` accumulate in call order, mirroring how
    /// repeated `--bind KEY@instance` flags accumulate: the resulting set
    /// must satisfy the slot's declared cardinality at startup (exactly one
    /// for `one`, at most one for `zero_or_one`, at least one for
    /// `one_or_more`, any size for `zero_or_more`; a `zero_or_more` slot may
    /// be left unseeded for an empty set, and a `zero_or_one` slot that runs
    /// empty says so with [`Self::with_vacant_producer_slot`]).
    /// Standalone-mode stand-in for the launcher's validated binding map;
    /// ignored (with a warning) if the manifest declares no such slot.
    #[must_use]
    pub fn with_bound_producer(
        self,
        link_id: impl Into<String>,
        producer_core_node: impl Into<String>,
        producer_instance_id: impl Into<String>,
    ) -> Self {
        self.push_bound_pin(
            link_id,
            producer_core_node,
            PinnedInstance::AsWritten(producer_instance_id.into()),
        )
    }

    /// [`with_bound_producer`](Self::with_bound_producer) for a producer whose
    /// instance belongs to the copy named `copy`, under the id `instance_id`
    /// the copy's fragment wrote: the producer runs under the id a launch
    /// mints from the two, `<copy>_<instance_id>`, and the member the node
    /// reads for it carries both.
    #[must_use]
    pub fn with_bound_producer_in_copy(
        self,
        link_id: impl Into<String>,
        producer_core_node: impl Into<String>,
        copy: impl Into<String>,
        instance_id: impl Into<String>,
    ) -> Self {
        self.push_bound_pin(
            link_id,
            producer_core_node,
            PinnedInstance::InCopy {
                copy: copy.into(),
                instance_id: instance_id.into(),
            },
        )
    }

    fn push_bound_pin(
        mut self,
        link_id: impl Into<String>,
        producer_core_node: impl Into<String>,
        instance: PinnedInstance,
    ) -> Self {
        self.bound_producers
            .entry(link_id.into())
            .or_default()
            .push(BoundPin {
                core_node: producer_core_node.into(),
                instance,
            });
        self
    }

    /// Seed the consumer slot at `link_id` with an explicit empty producer
    /// set, the standalone spelling of a deployment's
    /// `links: { <link_id>: { vacant: "<why>" } }`. Only a `zero_or_one`
    /// slot accepts it: startup admits an empty set there and rejects one on
    /// a `one` / `one_or_more` slot, exactly as it does for a daemon boot
    /// config. The reason a deployment writes down has no standalone
    /// counterpart, because there is no deployment to write it.
    #[must_use]
    pub fn with_vacant_producer_slot(mut self, link_id: impl Into<String>) -> Self {
        self.bound_producers.entry(link_id.into()).or_default();
        self
    }

    /// Append the pairing at `(source_core_node, source_instance_id)`'s
    /// `source_link_id` slot to the member set the observer slot at `link_id`
    /// observes. Repeat calls with the same `link_id` accumulate in call order,
    /// mirroring how a launcher's `links` array orders a slot's members: the
    /// resulting set must satisfy the slot's declared cardinality at startup
    /// (exactly one for `one`, at most one for `zero_or_one`, at least one for
    /// `one_or_more`, any size for `zero_or_more`). A `zero_or_one` or
    /// `zero_or_more` slot left unseeded observes nothing, which those
    /// cardinalities admit; the two floored ones have no such state and so must
    /// be seeded. Standalone-mode stand-in for the member set the daemon stamps
    /// at spawn; ignored (with a warning) if the manifest declares no such
    /// observer slot.
    ///
    /// The seeded members boot live, at the generation the daemon would assign a
    /// first incarnation: there is no daemon to report a source going down, so
    /// standalone liveness never changes.
    #[must_use]
    pub fn with_observed_source(
        mut self,
        link_id: impl Into<String>,
        source_core_node: impl Into<String>,
        source_instance_id: impl Into<String>,
        source_link_id: impl Into<String>,
    ) -> Self {
        self.observed_sources
            .entry(link_id.into())
            .or_default()
            .push(crate::messaging::ObservedSource {
                producer: crate::messaging::ProducerRef::new(
                    source_core_node.into(),
                    source_instance_id.into(),
                ),
                source_link_id: source_link_id.into(),
                peer: None,
            });
        self
    }

    pub(crate) fn messaging_host_or_default(&self) -> String {
        self.messaging_host
            .clone()
            .unwrap_or_else(|| DEFAULT_MESSAGING_HOST.to_string())
    }

    pub(crate) fn messaging_port_or_default(&self) -> u16 {
        self.messaging_port.unwrap_or(DEFAULT_MESSAGING_PORT)
    }
}

/// Builder for configuring and running a Peppy node.
///
/// The builder automatically detects execution mode:
/// - If `PEPPY_RUNTIME_CONFIG` is set (by CLI), runs in daemon mode
/// - Otherwise, runs in standalone mode with the provided config (or defaults)
#[derive(Debug)]
pub struct NodeBuilder<Params> {
    standalone_config: Option<StandaloneConfig>,
    manifest: ManifestSource,
    _params: std::marker::PhantomData<Params>,
}

/// Where the builder takes the node's manifest from.
#[derive(Debug, Clone)]
enum ManifestSource {
    /// A `peppy.json5` on disk, next to the generated bindings whose
    /// codegen fingerprint daemon mode checks it against.
    File(PathBuf),
    /// A manifest the node built itself. Such a node ships no generated
    /// bindings, so daemon mode has no fingerprint to check and takes the
    /// manifest as given.
    Value(Box<NodeConfig>),
}

impl<Params> NodeBuilder<Params>
where
    Params: serde::de::DeserializeOwned + schemars::JsonSchema,
{
    /// Create a new `NodeBuilder`
    pub fn new() -> Self {
        Self {
            standalone_config: None,
            manifest: ManifestSource::File(PathBuf::from(NODE_CONFIG_FILE)),
            _params: std::marker::PhantomData,
        }
    }

    /// Configure standalone mode with custom settings.
    ///
    /// This config is used as a fallback when not running in daemon mode.
    /// If the CLI launches this node (setting `PEPPY_RUNTIME_CONFIG`),
    /// daemon mode takes precedence and this config is ignored.
    #[must_use]
    pub fn standalone(mut self, config: StandaloneConfig) -> Self {
        self.standalone_config = Some(config);
        self
    }

    /// Use a custom peppy.json5 path
    #[must_use]
    pub fn with_config_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.manifest = ManifestSource::File(path.into());
        self
    }

    /// Use a manifest held in memory instead of a `peppy.json5` on disk.
    ///
    /// For a node that ships no generated bindings and builds its manifest
    /// itself. In daemon mode there is no codegen output whose fingerprint
    /// could be checked against the manifest, so it is taken as given;
    /// standalone mode reads it exactly as it would read the file.
    #[must_use]
    pub fn with_manifest(mut self, node_config: NodeConfig) -> Self {
        self.manifest = ManifestSource::Value(Box::new(node_config));
        self
    }

    /// Initialize and return context for manual async execution.
    ///
    /// Parses and validates parameters eagerly: any type mismatch or missing
    /// field is reported immediately rather than being deferred to
    /// [`NodeContext::take_parameters`].
    ///
    /// Use this when you need:
    /// - Full debugger/breakpoint support
    /// - Custom async runtime configuration
    /// - More control over the execution flow
    pub fn init(self) -> Result<NodeContext<Params>> {
        let resolved_mode = self.resolve_mode();
        self.init_with_mode(resolved_mode)
    }

    /// [`init`](Self::init), but always standalone: `PEPPY_RUNTIME_CONFIG` is
    /// deliberately ignored (with a warning when set) instead of hijacking the
    /// mode. This is the entry point for test harnesses, which build the node
    /// in-process against their own router and must not be redirected to a
    /// daemon by an environment variable inherited from the invoking shell.
    pub fn init_standalone(self) -> Result<NodeContext<Params>> {
        if is_launched_by_daemon() {
            tracing::warn!(
                "{} is set but ignored: init_standalone always runs standalone \
                 (a test harness must not be hijacked into daemon mode by an \
                 inherited environment)",
                config::consts::RUNTIME_CONFIG_VAR_NAME
            );
        }
        let config = self.standalone_config.clone().unwrap_or_default();
        self.init_with_mode(ExecutionMode::Standalone(Box::new(config)))
    }

    /// Builds the [`NodeContext`] for an already-resolved mode: processor
    /// construction, eager parameter parse, context assembly. The single
    /// body behind both [`init`](Self::init) and
    /// [`init_standalone`](Self::init_standalone), so the harness path can
    /// never diverge from production's context construction.
    fn init_with_mode(self, resolved_mode: ExecutionMode) -> Result<NodeContext<Params>> {
        let processor = match (&resolved_mode, self.manifest) {
            (ExecutionMode::Daemon, ManifestSource::File(path)) => Processor::new_daemon(&path)?,
            (ExecutionMode::Daemon, ManifestSource::Value(node_config)) => {
                Processor::new_daemon_with_manifest(*node_config)?
            }
            (ExecutionMode::Standalone(config), ManifestSource::File(path)) => {
                Processor::new_standalone(&path, config)?
            }
            (ExecutionMode::Standalone(config), ManifestSource::Value(node_config)) => {
                Processor::standalone_from_manifest(*node_config, config)?
            }
        };

        let params: Params = crate::config::deserialize_parameters(processor.input_arguments())?;

        Ok(NodeContext {
            processor,
            mode: resolved_mode,
            cancellation_token: None,
            params: Some(params),
        })
    }

    /// Run with a closure pattern.
    ///
    /// Creates a Tokio runtime internally. For custom runtime configuration
    /// or better debugging support, use `init()` instead.
    pub fn run<F, Fut>(self, setup_fn: F) -> Result<()>
    where
        F: FnOnce(Params, Arc<NodeRunner>) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let context = self.init()?;
        context.run_with_closure(setup_fn)
    }

    fn resolve_mode(&self) -> ExecutionMode {
        // Daemon mode takes precedence: the CLI sets PEPPY_RUNTIME_CONFIG when it
        // launches a node. This lets a node specify .standalone(config) as a
        // fallback while still running in daemon mode when launched by the CLI.
        if is_launched_by_daemon() {
            return ExecutionMode::Daemon;
        }

        ExecutionMode::Standalone(Box::new(self.standalone_config.clone().unwrap_or_default()))
    }
}

/// Whether the CLI launched this node. The CLI sets `PEPPY_RUNTIME_CONFIG`
/// for every node it spawns, and any value counts: a value that is not UTF-8
/// still selects daemon mode, where reading the launch-config path reports
/// it, instead of the node silently running standalone.
fn is_launched_by_daemon() -> bool {
    std::env::var_os(config::consts::RUNTIME_CONFIG_VAR_NAME).is_some()
}

impl<Params> Default for NodeBuilder<Params>
where
    Params: serde::de::DeserializeOwned + schemars::JsonSchema,
{
    fn default() -> Self {
        Self::new()
    }
}

/// Initialized node context for manual async execution.
///
/// Returned by `NodeBuilder::init()`. Parameters are parsed eagerly
/// during construction. Call [`take_parameters`](Self::take_parameters) to
/// take the already-validated, typed parameters.
#[derive(Debug)]
pub struct NodeContext<Params> {
    processor: Processor,
    mode: ExecutionMode,
    cancellation_token: Option<CancellationToken>,
    params: Option<Params>,
}

impl<Params> NodeContext<Params>
where
    Params: serde::de::DeserializeOwned + schemars::JsonSchema,
{
    /// Create the `NodeRunner`, connecting to the messaging system.
    ///
    /// If a cancellation token was set via `with_cancellation_token()`, it will be
    /// used by the `NodeRunner`. Otherwise, a new token is created.
    pub async fn create_node_runner(&self) -> Result<Arc<NodeRunner>> {
        self.connect_node_runner(pmi::DropWait::Deployed).await
    }

    /// [`create_node_runner`](Self::create_node_runner) for the node that a
    /// test harness boots: the node's session gives each message of a QoS
    /// profile that drops up to 1 s to find room on its link, as
    /// [`NodeRunner::in_harness`] describes.
    #[cfg(feature = "testing")]
    pub(crate) async fn create_harness_node_runner(&self) -> Result<Arc<NodeRunner>> {
        self.connect_node_runner(pmi::DropWait::Harness).await
    }

    /// Creates the `NodeRunner` over a session whose links hold a message
    /// that may drop for `drop_wait`.
    async fn connect_node_runner(&self, drop_wait: pmi::DropWait) -> Result<Arc<NodeRunner>> {
        let token = self.cancellation_token.clone().unwrap_or_default();
        let node_runner = NodeRunner::connect(self.processor.clone(), token, drop_wait).await?;
        Ok(Arc::new(node_runner))
    }

    /// Set a cancellation token for the `NodeRunner`.
    ///
    /// This is useful when using `init()` for manual async execution and you want
    /// to control the cancellation token yourself.
    #[must_use]
    pub fn with_cancellation_token(mut self, token: CancellationToken) -> Self {
        self.cancellation_token = Some(token);
        self
    }

    /// Take the parsed parameters.
    ///
    /// Returns the parameters that were parsed and validated during
    /// [`NodeBuilder::init`]. Can only be called once; subsequent calls
    /// return [`Error::ParametersAlreadyTaken`].
    pub fn take_parameters(&mut self) -> Result<Params> {
        self.params.take().ok_or(Error::ParametersAlreadyTaken)
    }

    /// Check if running in standalone mode
    pub fn is_standalone(&self) -> bool {
        matches!(self.mode, ExecutionMode::Standalone(_))
    }

    /// Check if running in daemon mode
    pub fn is_daemon(&self) -> bool {
        matches!(self.mode, ExecutionMode::Daemon)
    }

    /// Get the messaging host
    pub fn messaging_host(&self) -> &str {
        self.processor.messaging_host()
    }

    /// Get the messaging port
    pub fn messaging_port(&self) -> u16 {
        self.processor.messaging_port()
    }

    /// Get the node name
    pub fn node_name(&self) -> &str {
        self.processor.node_name()
    }

    /// Get the node tag
    pub fn node_tag(&self) -> &str {
        self.processor.node_tag()
    }

    /// Get the instance ID
    pub fn instance_id(&self) -> &str {
        self.processor.bound_instance_id()
    }

    fn run_with_closure<F, Fut>(mut self, setup_fn: F) -> Result<()>
    where
        F: FnOnce(Params, Arc<NodeRunner>) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let rt = tokio::runtime::Runtime::new().map_err(|source| Error::RuntimeInitialization {
            context: "node runner".to_string(),
            source,
        })?;

        rt.block_on(async move {
            let parameters: Params = self.take_parameters()?;

            if self.is_standalone() {
                return self.run_standalone(parameters, setup_fn).await;
            }

            // Daemon mode: full service lifecycle
            // The daemon reads the output of this node through pipes. On Linux,
            // when the daemon goes, the output that lost its reader goes to
            // /dev/null, so that no log line panics on its way to the shutdown.
            crate::lost_output::watch_for_lost_output();
            // Create cancellation token for daemon mode so it can be triggered on shutdown
            let cancellation_token = CancellationToken::new();
            self.cancellation_token = Some(cancellation_token.clone());

            let node_runner = self.create_node_runner().await?;
            info!(
                "Running in daemon mode [{}:{}] as '{}/{}'",
                self.messaging_host(),
                self.messaging_port(),
                self.node_name(),
                self.instance_id(),
            );

            let mut pre_setup = start_pre_setup_services(Arc::clone(&node_runner)).await?;

            // Daemon-liveness watchdog: self-terminate if the daemon dies
            // uncatchably and stays gone past the configured grace period. Held
            // for the node's lifetime; the runtime aborts it on shutdown.
            let _daemon_watchdog = crate::services::daemon_watchdog::spawn_daemon_watchdog(
                Arc::clone(&node_runner),
                node_runner.processor().daemon_grace(),
                cancellation_token.clone(),
            )
            .await?;

            // Bridge SIGINT/SIGTERM into the cancellation token so process
            // signals converge on the same shutdown path as `peppy node stop`
            // and daemon-liveness loss: cancel, run hooks, exit.
            let _signal_bridge = spawn_signal_to_cancel_bridge(cancellation_token.clone());

            let run_result = async {
                tokio::select! {
                    result = setup_fn(parameters, Arc::clone(&node_runner)) => {
                        result?;
                    }
                    _ = &mut pre_setup.shutdown_rx => {
                        info!("Shutdown requested during setup");
                        return Ok(());
                    }
                    // Fired during setup by a process signal or by the watchdog
                    // when the daemon has been gone past the grace period.
                    () = cancellation_token.cancelled() => {
                        info!("Shutdown signal during setup");
                        return Ok(());
                    }
                }
                // Setup is over: the announced endpoints are sealed and checked
                // against the manifest before anything reports them.
                let endpoints = node_runner.seal_endpoints()?;
                run_post_setup_services(
                    Arc::clone(&node_runner),
                    pre_setup,
                    cancellation_token.clone(),
                    endpoints,
                )
                .await
            }
            .await;

            // Every exit path converges here: graceful stop, signal, daemon
            // loss, setup error, service failure. The grace window is the
            // daemon's: the window the daemon waits before SIGKILL on stop
            // paths, and the only bound at all on the daemon-death path, where
            // nothing is left to force-kill us.
            converge_on_shutdown(&node_runner, &cancellation_token, run_result).await
        })
    }

    /// Run in standalone mode with signal handling.
    ///
    /// Sets up:
    /// - A cancellation token that is cancelled on SIGINT/SIGTERM
    /// - Graceful shutdown awaiting registered shutdown hooks
    async fn run_standalone<F, Fut>(mut self, parameters: Params, setup_fn: F) -> Result<()>
    where
        F: FnOnce(Params, Arc<NodeRunner>) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        // Create cancellation token for standalone mode
        let cancellation_token = CancellationToken::new();
        self.cancellation_token = Some(cancellation_token.clone());

        let node_runner = self.create_node_runner().await?;

        info!(
            "Running in standalone mode [{}:{}] as '{}/{}'",
            self.messaging_host(),
            self.messaging_port(),
            self.node_name(),
            self.instance_id(),
        );

        let _signal_bridge = spawn_signal_to_cancel_bridge(cancellation_token.clone());

        // Run the user's setup function until it returns or the token is
        // cancelled, as in daemon mode. An error, and a cancel during setup,
        // fall through to the convergence below, so the hooks registered up to
        // that point still run.
        let run_result = async {
            tokio::select! {
                result = setup_fn(parameters, Arc::clone(&node_runner)) => {
                    result?;
                }
                // Fired during setup by a process signal, or by a cancel of
                // the node's own code.
                () = cancellation_token.cancelled() => {
                    info!("Shutdown signal during setup");
                    return Ok(());
                }
            }
            // The same check daemon mode runs: every declared endpoint was
            // announced. There is no daemon to report the set to.
            node_runner.seal_endpoints()?;

            // Wait for a shutdown signal (or programmatic cancel) before exiting
            info!("Node running. Press Ctrl+C to shutdown.");
            cancellation_token.cancelled().await;
            Ok(())
        }
        .await;

        // Same convergence as daemon mode, with the built-in default grace
        // window, since there is no daemon to resolve it from.
        info!("Shutting down...");
        converge_on_shutdown(&node_runner, &cancellation_token, run_result).await
    }
}

/// The shutdown step that ends every run, in daemon mode, in standalone mode
/// and under the test harness.
/// Cancels the token (idempotent) so user tasks observe shutdown, awaits the
/// registered cleanup bounded by the processor's shutdown grace, then answers
/// what the run ends with: see [`run_outcome`].
pub(crate) async fn converge_on_shutdown(
    node_runner: &NodeRunner,
    cancellation_token: &CancellationToken,
    run_result: Result<()>,
) -> Result<()> {
    cancellation_token.cancel();
    node_runner
        .run_shutdown_hooks(node_runner.processor().shutdown_grace())
        .await;
    run_outcome(run_result, node_runner.take_failure())
}

/// What a run ends with: the run's own error first, else the `failure` a task
/// of the runtime ended the node with, else success.
fn run_outcome(run_result: Result<()>, failure: Option<Error>) -> Result<()> {
    run_result?;
    failure.map_or(Ok(()), Err)
}

/// Bridges process signals into the runtime's cancellation token so every stop
/// path (SIGINT/SIGTERM, `peppy node stop`, daemon-liveness loss) converges
/// on the token and the registered shutdown hooks. A second signal while the
/// shutdown is in flight force-exits immediately with the conventional
/// `128 + signo` code, so stuck cleanup can always be overridden from the
/// terminal.
///
/// The handlers of the signals exist when this function returns, and the
/// runtime calls it before the setup function: a signal that comes during the
/// setup cancels the token, so the runtime stops the setup at its next await
/// and runs the hooks that the setup registered. A listener installs the
/// handler of its signal when it is created, and keeps a signal that comes
/// before the task waits for it. So this function creates the listeners
/// before it spawns the task, which can start after the setup: a signal that
/// comes before its handler exists gets the default action, which ends the
/// process with no shutdown hook.
///
/// A signal can come after the reader of the node's output is gone (a
/// `kill` of a node whose daemon stopped with no teardown), so the bridge
/// points the output that lost its reader at /dev/null before it logs, and
/// cancels before it logs.
#[cfg(unix)]
fn spawn_signal_to_cancel_bridge(token: CancellationToken) -> TaskHandle<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let listeners = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    );
    crate::runtime::spawn(async move {
        let (mut sigint, mut sigterm) = match listeners {
            (Ok(sigint), Ok(sigterm)) => (sigint, sigterm),
            (int_result, term_result) => {
                tracing::error!(
                    "Failed to install signal handlers (SIGINT: {:?}, SIGTERM: {:?}); \
                     signals will use their default disposition",
                    int_result.err(),
                    term_result.err(),
                );
                return;
            }
        };
        let name = tokio::select! {
            _ = sigint.recv() => "SIGINT",
            _ = sigterm.recv() => "SIGTERM",
        };
        crate::lost_output::discard_lost_output();
        token.cancel();
        info!("Received {name}, initiating graceful shutdown...");
        // If no second signal arrives this select never resolves; the bridge
        // task is simply dropped when the runtime tears down on exit.
        let code = tokio::select! {
            _ = sigint.recv() => 130,
            _ = sigterm.recv() => 143,
        };
        crate::lost_output::discard_lost_output();
        info!("Received a second signal; exiting immediately");
        std::process::exit(code);
    })
}

/// Bridges Ctrl+C into the runtime's cancellation token. The handler of
/// Ctrl+C exists when this function returns, before the setup function runs:
/// the listener installs it when it is created, before the spawn of the task,
/// as in the unix bridge.
#[cfg(windows)]
fn spawn_signal_to_cancel_bridge(token: CancellationToken) -> TaskHandle<()> {
    let listener = tokio::signal::windows::ctrl_c();
    crate::runtime::spawn(async move {
        let mut ctrl_c = match listener {
            Ok(ctrl_c) => ctrl_c,
            Err(e) => {
                tracing::error!("Failed to listen for Ctrl+C signal: {}", e);
                return;
            }
        };
        ctrl_c.recv().await;
        token.cancel();
        info!("Received Ctrl+C, initiating graceful shutdown...");
    })
}

struct PreSetupHandles {
    ready_handle: TaskHandle<Result<()>>,
    shutdown_handle: TaskHandle<Result<()>>,
    peer_update_handle: TaskHandle<Result<()>>,
    observation_update_handle: TaskHandle<Result<()>>,
    binding_update_handle: TaskHandle<Result<()>>,
    write_access_handles: Vec<TaskHandle<Result<()>>>,
    shutdown_rx: oneshot::Receiver<()>,
}

async fn start_pre_setup_services(node_runner: Arc<NodeRunner>) -> Result<PreSetupHandles> {
    let processor = node_runner.processor();
    let as_identity =
        crate::messaging::SenderTarget::node(processor.node_name(), processor.node_tag())?;

    // The shutdown request is served before the ready signal: the daemon stops
    // a starting instance that answered ready through this request, so a node
    // that answered ready always answers it.
    let (shutdown_handle, shutdown_rx) = listen_for_shutdown(
        node_runner.messenger(),
        processor.bound_core_node(),
        processor.bound_instance_id(),
        as_identity.clone(),
    )
    .await?;

    // Pairing delivery must be reachable before (and regardless of) user
    // setup: a node may block in `setup_fn` forever, and the daemon pushes
    // pairs the moment the instance commits to Running.
    let peer_update_handle = listen_for_peer_update(
        node_runner.messenger(),
        processor.bound_core_node(),
        processor.bound_instance_id(),
        as_identity.clone(),
        processor.pairing_slot_channels(),
    )
    .await?;

    // Observation delivery joins pairing delivery in pre-setup for the same
    // reason: the daemon pushes an observer's resolved source the moment the
    // instance commits, and that must not wait on user `setup_fn`.
    let observation_update_handle = listen_for_observation_update(
        node_runner.messenger(),
        processor.bound_core_node(),
        processor.bound_instance_id(),
        as_identity.clone(),
        processor.observation_slot_channels(),
    )
    .await?;

    // Binding delivery joins them for the same reason: a join grows a running
    // consumer's producer set, and that must not wait on user `setup_fn`.
    let binding_update_handle = listen_for_binding_update(
        node_runner.messenger(),
        processor.bound_core_node(),
        processor.bound_instance_id(),
        as_identity.clone(),
        processor.binding_slot_channels(),
    )
    .await?;

    // A device takes its writers and their turns over these two. The daemon
    // asks a device only once it runs, but a node may block in `setup_fn`
    // forever and still run.
    let mut write_access_handles = Vec::new();
    if !processor.device_endpoints().is_empty() {
        write_access_handles.push(
            listen_for_write_admission(
                node_runner.messenger(),
                processor.bound_core_node(),
                processor.bound_instance_id(),
                as_identity.clone(),
                processor.device_endpoints().clone(),
            )
            .await?,
        );
        write_access_handles.push(
            listen_for_write_turn_update(
                node_runner.messenger(),
                processor.bound_core_node(),
                processor.bound_instance_id(),
                as_identity.clone(),
                processor.device_endpoints().clone(),
            )
            .await?,
        );
    }

    // Ready is answered last, once every pre-setup service listens.
    let ready_handle = listen_for_node_ready(
        node_runner.messenger(),
        processor.bound_core_node(),
        processor.bound_instance_id(),
        as_identity,
    )
    .await?;

    Ok(PreSetupHandles {
        ready_handle,
        shutdown_handle,
        peer_update_handle,
        observation_update_handle,
        binding_update_handle,
        write_access_handles,
        shutdown_rx,
    })
}

async fn run_post_setup_services(
    node_runner: Arc<NodeRunner>,
    pre_setup: PreSetupHandles,
    cancellation_token: CancellationToken,
    endpoints: Vec<crate::runtime::AnnouncedEndpoint>,
) -> Result<()> {
    let PreSetupHandles {
        ready_handle,
        shutdown_handle,
        peer_update_handle,
        observation_update_handle,
        binding_update_handle,
        write_access_handles,
        mut shutdown_rx,
    } = pre_setup;
    let processor = node_runner.processor();

    let as_identity =
        crate::messaging::SenderTarget::node(processor.node_name(), processor.node_tag())?;

    // `node_endpoints` exists only for a node whose manifest declares
    // endpoints: the daemon polls it at start for exactly those nodes, and a
    // node that serves nothing has nothing to answer. Declared before
    // `node_health` because the daemon's endpoint query follows the health
    // reply immediately; registering it after would leave the service two
    // awaits behind at that moment, costing every such instance a wasted
    // query and its retry backoff.
    let endpoints_handle = if node_runner.declares_endpoints() {
        Some(
            listen_for_node_endpoints(
                node_runner.messenger(),
                processor.bound_core_node(),
                processor.bound_instance_id(),
                as_identity.clone(),
                endpoints,
            )
            .await?,
        )
    } else {
        None
    };

    // `node_health` stays in post-setup on purpose: many tests use
    // `wait_for_health` as a "setup completed" signal: they spawn a
    // consumer, wait for its health endpoint, and only then send shutdown,
    // relying on health reachability to imply that the consumer's
    // `setup_fn` already produced its observable output (e.g. the printed
    // response from a `poll` call). Registering health pre-setup
    // collapses that signal: probes succeed immediately after the process
    // connects to messaging, before `setup_fn` runs, and the test's
    // subsequent `send_shutdown` cancels `setup_fn` mid-flight. Keeping
    // health post-setup preserves the "I've finished setup" contract.
    // The corollary: a `setup_fn` that intentionally blocks forever (e.g.
    // one that awaits the `handle_requests` of a generated service instead
    // of spawning it) never exposes `node_health`. Tests covering that case
    // must skip the health probe and either rely on pre-setup signals
    // (`shutdown` / `node_ready`) or wait on a domain-specific signal
    // instead.
    let health_handle = listen_for_node_health(
        node_runner.messenger(),
        processor.bound_core_node(),
        processor.bound_instance_id(),
        as_identity.clone(),
    )
    .await?;

    // `node_topic_stats` gives the daemon what this node measured of the
    // topics it publishes and subscribes to. It reads counters; no user code
    // is involved.
    let topic_stats_handle = listen_for_node_topic_stats(
        node_runner.messenger(),
        processor.bound_core_node(),
        processor.bound_instance_id(),
        as_identity,
    )
    .await?;

    let mut handles = vec![
        ready_handle,
        health_handle,
        topic_stats_handle,
        peer_update_handle,
        observation_update_handle,
        binding_update_handle,
        shutdown_handle,
    ];
    handles.extend(endpoints_handle);
    handles.extend(write_access_handles);

    tokio::select! {
        result = wait_for_handles(handles) => {
            result?;
        }
        _ = &mut shutdown_rx => {
            info!("Received shutdown request");
        }
        // Fired by a process signal (via the signal bridge) or by the
        // daemon-liveness watchdog when the daemon has been gone past the grace
        // period. Converges on the same clean-shutdown path as an explicit
        // `SHUTDOWN_SERVICE`: the caller cancels the token (idempotent), runs
        // the registered shutdown hooks, and exits, so the node tears down
        // (and reaps its own children) instead of lingering as an orphan.
        () = cancellation_token.cancelled() => {
            info!("Shutdown signal received; shutting down");
        }
    }

    info!("Node shutting down");
    Ok(())
}

async fn wait_for_handles(handles: Vec<TaskHandle<Result<()>>>) -> Result<()> {
    futures::future::try_join_all(handles)
        .await
        .map_err(|e| Error::RuntimeInitialization {
            context: "service task panicked".to_string(),
            source: std::io::Error::other(e),
        })?
        .into_iter()
        .collect::<Result<Vec<_>>>()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messaging::{MessengerHandle, NODE_READY_SERVICE, SHUTDOWN_SERVICE};
    use pmi::{Messenger, MessengerAdapter, MessengerBackend, MockAdapter};

    /// The node serves the shutdown request before it answers ready, and
    /// answers ready last of its pre-setup services: the daemon stops a
    /// starting instance that answered ready through that request. The mock
    /// session records the order in which the runtime declares the services.
    #[tokio::test]
    async fn the_shutdown_request_is_served_before_the_ready_signal() {
        let mut messenger = Messenger::new(MessengerAdapter::Mock(MockAdapter::default()));
        messenger
            .start_session()
            .await
            .expect("the mock session starts");
        let shared = Arc::new(tokio::sync::Mutex::new(messenger));
        let manifest = config::node::NodeConfigParser::from_content(
            r#"{
                peppy_schema: "node/v1",
                manifest: { name: "ordered", tag: "v1", description: ["A test node."] },
                execution: { language: "rust", run_cmd: ["ordered"] },
            }"#,
        )
        .expect("the manifest parses");
        let processor = Processor::standalone_from_manifest(manifest, &StandaloneConfig::new())
            .expect("a standalone processor");
        let node_runner = Arc::new(NodeRunner::over_messenger(
            MessengerHandle::from_shared(Arc::clone(&shared)),
            processor,
            CancellationToken::new(),
        ));

        let _services = start_pre_setup_services(node_runner)
            .await
            .expect("the pre-setup services listen");

        let declared = match &shared.lock().await.adapter {
            MessengerAdapter::Mock(adapter) => adapter.queryable_declarations(),
            MessengerAdapter::Honez(_) => unreachable!("the session is a mock"),
        };
        let services: Vec<&str> = declared
            .iter()
            .map(|keyexpr| keyexpr.rsplit('/').next().unwrap_or(keyexpr))
            .collect();
        let position = |service: &str| {
            services
                .iter()
                .position(|declared| *declared == service)
                .unwrap_or_else(|| panic!("`{service}` is declared: {services:?}"))
        };
        assert!(
            position(SHUTDOWN_SERVICE) < position(NODE_READY_SERVICE),
            "the shutdown request is served before ready: {services:?}"
        );
        assert_eq!(
            services.last(),
            Some(&NODE_READY_SERVICE),
            "ready is answered last: {services:?}"
        );
    }

    #[test]
    fn a_run_ends_with_its_own_error_first_then_the_failure_its_runtime_raised() {
        let failure = || {
            Some(Error::ClockTicksEnded {
                domain: "robot@machine".to_string(),
                publisher: "simulator".to_string(),
            })
        };
        run_outcome(Ok(()), None).expect("a run with no failure succeeds");
        assert!(
            matches!(
                run_outcome(Ok(()), failure()),
                Err(Error::ClockTicksEnded { .. })
            ),
            "a raised failure ends a run that returned"
        );
        assert!(
            matches!(
                run_outcome(Err(Error::ServiceRequestStreamClosed), failure()),
                Err(Error::ServiceRequestStreamClosed)
            ),
            "the run's own error comes first"
        );
    }
}
