mod action_loop;
mod clock;
pub(crate) mod credentials;
mod daemon_interfaces;
mod datastore;
pub(crate) mod federation;
pub(crate) mod fleet;
mod health;
mod info;
pub(crate) mod keyed_lock;
pub(crate) mod mcp;
mod node;
mod presence;
mod raw_calls;
pub(crate) mod repo;
mod response;
mod stack;

use clock::{ClockSource, WallClockSource};

pub use action_loop::DAEMON_SENDER_GRACE;
pub use node::cache::git::{checkout_dir_for, materialized_checkout};
pub use node::endpoints::{HostAddressSource, test_host_addresses};
pub use node::{
    ExportDiscardLog, HealthMonitorPolicy, ManualTime, ReplyBounds, Report, RestartBackoff,
    TEARDOWN_REAP_BUDGET, TimeSource, TopicMonitorPolicy, force_kill_deadline, node_remove_bound,
    node_stop_bound, teardown_all_instances,
};
pub use presence::NAME_CLAIM_LINKED_SETTLE;
pub use repo::oci::stored_node_manifest;
pub use stack::{
    copy_removal_budget, idle_timeout_flag, slow_connection_hint, stack_reset_timeout,
};

use crate::Result;
use config::{
    DefaultValue, ParameterSpec,
    duration::saturating_millis,
    node::{Execution, Manifest, NodeConfig, PeppygenLanguage, TypeToken},
    runtime::Name,
    schema::PeppySchema,
};
use core_node_api::encoding::ArtifactVersion;
use core_node_api::{ActionId, ServiceId, TopicId};
use daemon_config::consts::{NoArtifactVersion, PEPPY_GIT_TAG, PeppyDirs, peppy_build};
use futures::future::{BoxFuture, FutureExt, select_all, try_join_all};
use names_generator2::get_random;
use node_stack::NodeStack;
use peppylib::MessengerHandle;
use pmi::{LivelinessToken, Messenger};
use rand::SeedableRng;
use rand::rng;
use rand::rngs::StdRng;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::info;

const CORE_NODE_TAG: &str = match PEPPY_GIT_TAG {
    Some(tag) => tag,
    None => "dev",
};

/// The description of the manifest of the core node.
fn core_node_description() -> config::description::DocumentDescription {
    let summary = config::description::Description::new(
        "The core node of this machine: the root of its node stack, which adds, builds, \
         starts and stops the nodes of each launch.",
    )
    .expect("the text is not blank");
    config::description::DocumentDescription::new(vec![summary]).expect("one paragraph")
}

#[cfg(test)]
mod tests;

/// Clears what the instances of previous runs left: their directories, and
/// the scratch directories of their container commands, where apptainer
/// leaves the unpacked image of a container that is killed.
fn clear_instances_dir(peppy_dirs: &PeppyDirs) {
    let inst_dir = peppy_dirs.instances_dir();
    if inst_dir.exists()
        && let Err(e) = std::fs::remove_dir_all(&inst_dir)
    {
        tracing::warn!("Failed to clear instances directory: {}", e);
    }
    node_stack::container_scratch::remove_all(peppy_dirs);
}

/// Returns this daemon's hostname for operator-facing annotations.
///
/// Hostname is not part of core-node identity; callers must continue to route
/// by the core-node name. Keeping the fallback here makes `info` and
/// `stack list` report the same value when the OS hostname is unavailable or
/// not valid Unicode.
pub fn current_host_name() -> String {
    hostname::get()
        .ok()
        .and_then(|host| host.into_string().ok())
        .unwrap_or_else(|| "unknown".to_string())
}

#[derive(Debug)]
pub struct CoreNodeArguments {
    pub node_startup_timeout: Duration,
    /// The default setup budget: how long the daemon waits for the setup of an
    /// instance whose node declares no `execution.setup_timeout_secs`.
    pub default_setup_timeout: config::node::SetupTimeout,
    pub health_monitor: HealthMonitorPolicy,
    /// The cadence at which the daemon reads what each instance measured of
    /// its topics.
    pub topic_monitor: TopicMonitorPolicy,
    /// The backoff of an instance's restarts.
    pub restart_backoff: RestartBackoff,
    pub clock_publish_interval: Duration,
    /// Cadence of the daemon-liveness heartbeat (small and fixed; the
    /// configurable grace period is many multiples of it).
    pub heartbeat_interval: Duration,
    /// Settle window the boot presence claim holds its candidacy open before
    /// committing, so a claim racing token propagation across
    /// freshly-established router links still observes the incumbent and
    /// refuses pre-commit. [`NAME_CLAIM_LINKED_SETTLE`] when the daemon's
    /// router has configured federation links, [`Duration::ZERO`] standalone.
    pub name_claim_settle: Duration,
    /// The time the supervision of the instances runs on: the host's for a
    /// daemon, a manual one that a test advances.
    pub time_source: TimeSource,
    /// The bounds on the answers to the requests the daemon sends its nodes
    /// and the peer daemons: [`ReplyBounds::DEFAULT`] for a daemon.
    pub reply_bounds: ReplyBounds,
    /// The version of the OCI registry artifacts that the daemon publishes
    /// and pulls, or why it uses no registry:
    /// [`artifact_version`](daemon_config::consts::artifact_version) for a
    /// daemon.
    pub artifact_version: std::result::Result<ArtifactVersion, NoArtifactVersion>,
}

impl CoreNodeArguments {
    /// Build the core node's parameter schema, baking the runtime values in
    /// as `$default` so the schema is self-contained.
    fn into_parameters(self) -> config::ParameterSchema {
        let mut params = BTreeMap::new();
        params.insert(
            "node_startup_timeout_ms".to_string(),
            ParameterSpec::Primitive {
                kind: TypeToken::U64,
                default: Some(DefaultValue::UInt(saturating_millis(
                    self.node_startup_timeout,
                ))),
            },
        );
        params.insert(
            "default_setup_timeout_ms".to_string(),
            ParameterSpec::Primitive {
                kind: TypeToken::U64,
                default: Some(DefaultValue::UInt(saturating_millis(
                    self.default_setup_timeout.as_duration(),
                ))),
            },
        );
        params
    }
}

/// Everything [`CoreNode::new`] needs, grouped so the constructor reads as a
/// single named bundle rather than a long positional argument list (the
/// `Arc<Mutex<Messenger>>`, `PeppyDirs`, and `PeppyConfig` are easy to transpose
/// positionally).
#[derive(Debug)]
pub struct CoreNodeConfig {
    /// Shared messaging interface the core node binds its services on.
    pub messenger: Arc<Mutex<Messenger>>,
    /// Explicit node name; `None` derives a deterministic machine-based default.
    pub node_name: Option<String>,
    /// Timeouts, intervals, the health-monitor policy and the settle window of
    /// the boot name claim.
    pub arguments: CoreNodeArguments,
    /// Root directory the node stack is anchored at.
    pub root_dir: PathBuf,
    /// Resolved peppy directory layout.
    pub peppy_dirs: PeppyDirs,
    /// Daemon-global messaging mode + subscriber buffer sizes, injected into every
    /// spawned node's runtime config (see `node::run`).
    pub peppy_config: daemon_config::peppy_config::PeppyConfig,
    /// The daemon's workspace namespace for this generation (`local` when
    /// logged out, else the workspace id). Stamped onto every spawned node's
    /// `discovery.namespace` so the node opens its session under the same
    /// namespace as the daemon.
    pub namespace: config::namespace::Namespace,
    /// Cancelled at the start of daemon shutdown to stop the core node's own
    /// clock + heartbeat publishers before the messaging session is closed, so
    /// they do not spin against a closed session logging a failed publish on
    /// every tick.
    pub shutdown_token: CancellationToken,
    /// Where the daemon reads the addresses of its machine, which the
    /// endpoints of every instance it starts expand against: the system's
    /// interfaces in production, a fixed list under test.
    pub host_addresses: HostAddressSource,
    /// Where the log files of the node stack send their lines.
    pub log_exporter: log_export::LogExporter,
    /// The certificate of this machine, which proves the calls of this
    /// machine to the daemons of the other machines of a federation and
    /// gives the CA that the daemon checks their calls against. `None`: the
    /// daemon takes no call of another machine.
    pub machine_certificate: Option<auth::machine_proof::MachineCertificate>,
    /// The values of the launch variables this daemon holds by name
    /// (`launch_variables_from_environment`), read once at its start. An
    /// instance it runs gets each one that it takes and that its launch
    /// leaves out.
    pub held_launch_values: daemon_config::launcher::LaunchValues,
}

#[derive(Debug)]
pub struct CoreNode {
    node_stack: Arc<NodeStack>,
    node_config: NodeConfig,
    instance_id: Name,
    messenger: MessengerHandle,
    peppy_dirs: PeppyDirs,
    start_time: Instant,
    node_startup_timeout: Duration,
    default_setup_timeout: config::node::SetupTimeout,
    health_monitor: HealthMonitorPolicy,
    /// The topic monitors of the instances, and the watches they share with
    /// `stack_topics`.
    topic_monitoring: node::TopicMonitoring,
    restart_backoff: RestartBackoff,
    clock_publish_interval: Duration,
    heartbeat_interval: Duration,
    /// Settle window the boot presence claim holds its candidacy open before
    /// committing; see [`CoreNodeArguments::name_claim_settle`].
    name_claim_settle: Duration,
    /// The content that the daemon reads in its repositories.
    content_version: repo::ContentVersion,
    /// Daemon-global messaging mode + subscriber buffer sizes, read once at startup.
    /// Injected into every spawned node's runtime config (see `node::run`).
    peppy_config: daemon_config::peppy_config::PeppyConfig,
    /// The daemon's workspace namespace for this generation, stamped onto
    /// every spawned node so it opens its session under the daemon's namespace.
    namespace: config::namespace::Namespace,
    /// Where this daemon reads its machine's addresses, which every started
    /// instance's endpoints expand against.
    host_addresses: HostAddressSource,
    /// See [`CoreNodeConfig::held_launch_values`].
    held_launch_values: Arc<daemon_config::launcher::LaunchValues>,
    /// Cancelled on shutdown to stop the clock + heartbeat publishers cleanly.
    /// Cloned into each publisher task in [`CoreNode::start_with_ready`].
    shutdown_token: CancellationToken,
    /// Holding the token advertises this daemon's core-node name for the
    /// lifetime of the daemon generation. It is installed during boot before
    /// any destructive setup and removed when the core node is dropped (or the
    /// messaging session closes). A `std` mutex suffices: the slot is written
    /// once in [`CoreNode::start_with_ready`] and never read, only dropped.
    presence_token: std::sync::Mutex<Option<LivelinessToken>>,
    /// Which federated launch this daemon is committed to, and which launch its
    /// current slice came from. See `services::federation`.
    slice_ownership: Arc<federation::SliceOwnership>,
    /// The clock domains whose publisher runs on this daemon, watched so
    /// `clock_list` can say whether each has supplied an instant.
    clock_watches: Arc<clock::watch::ClockWatches>,
    /// Flipped by [`CoreNode::start_with_ready`] so a second start on the same
    /// instance is rejected rather than silently re-registering listeners.
    started: AtomicBool,
    /// Who writes to the devices of this daemon, and the links of its writers.
    contract_links: Arc<node::ContractLinkCoordinator>,
    /// The keys of this boot and of the clients of the daemon. The session
    /// signs the calls of the daemon with the key of its boot and checks the
    /// sender of every call that it receives.
    keys: Arc<credentials::DaemonKeys>,
}

/// Writes the key file of an instance that a test spawns itself, as the
/// daemon writes one at each start of an instance.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone)]
pub struct InstanceKeys(Arc<credentials::DaemonKeys>);

#[cfg(any(test, feature = "test-support"))]
impl InstanceKeys {
    /// Writes a new key file for a start of `instance_id`, and gives its
    /// path.
    pub fn issue(&self, instance_id: &str) -> std::io::Result<PathBuf> {
        self.0
            .issue_instance_key(instance_id)
            .map(|issued| issued.path)
    }
}

/// Pre-flight checks that must pass before the daemon starts spawning nodes.
///
/// Returns an `Err` (rather than calling `std::process::exit`) so the caller
/// (the binary) decides how to report a failure. Keeping the library free of
/// process-exit means a `CoreNode` can be constructed in tests and embedders
/// without risking a host-process kill.
pub fn check_runtime_prerequisites() -> Result<()> {
    // The prerequisite of Apptainer whose failure stops the daemon: on
    // Ubuntu 24.04+ the AppArmor profile that allows unprivileged user
    // namespace creation.
    #[cfg(target_os = "linux")]
    {
        let apptainer =
            containers::Apptainer::new().map_err(|e| crate::Error::RuntimeCheck(e.to_string()))?;
        // A user namespace that the kernel refuses has no fix, and the nodes
        // that are not containers run on such a machine: the daemon starts
        // and tells why each container build fails.
        if let Some(refusal) = apptainer.user_namespace_refusal() {
            tracing::warn!("{refusal}");
        }
        // Only a container build runs `newuidmap` and `mksquashfs`. A
        // machine without them runs the images that it has and the nodes
        // that are not containers: the daemon starts and tells why each
        // container build stops, with the command that installs the
        // packages.
        if let Some(refusal) = apptainer.missing_build_programs() {
            tracing::warn!("{refusal}");
        }
    }
    Ok(())
}

/// Derives the deterministic default core-node name from the machine UID
/// (falling back to the hostname, then a random name). Reads host identifiers
/// (`machine_uid`/`hostname`); only called when no explicit name is supplied.
fn derive_core_node_name() -> Name {
    let seed_source = machine_uid::get()
        .map_err(|e| {
            tracing::warn!("machine_uid::get() failed: {e}; falling back to hostname");
        })
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let h = hostname::get().ok()?;
            let s = h.to_string_lossy().into_owned();
            if s.is_empty() { None } else { Some(s) }
        });

    if let Some(src) = seed_source {
        derive_name_from_host_id(&src)
    } else {
        tracing::warn!(
            "machine UID and hostname unavailable; falling back to non-deterministic core node name"
        );
        format_core_node_name(&get_random(rng()))
    }
}

/// Deterministic branch of [`derive_core_node_name`], split out so tests can
/// drive it with explicit host identifiers. The SHA256 digest seeds the
/// generator, so the name is a pure function of the host identifier without
/// exposing that identifier.
fn derive_name_from_host_id(host_id: &str) -> Name {
    // Hash so the published name does not reveal the UID/hostname.
    let digest = Sha256::digest(host_id.as_bytes());
    let seed: [u8; 32] = digest.into();
    let mut seeded = StdRng::from_seed(seed);
    format_core_node_name(&get_random(&mut seeded))
}

/// Assembles the compact `cn-{adjective}-{animal}` default. A generated
/// name is only an operator-friendly candidate: [`presence::claim_name`]
/// atomically arbitrates it before startup, so two daemons in one connected
/// messaging namespace cannot finish boot with the same candidate.
fn format_core_node_name(generated: &str) -> Name {
    let (words, digits) = generated
        .rsplit_once('-')
        .expect("names_generator2 output always ends in a numeric segment");
    debug_assert_eq!(digits.len(), 3);
    debug_assert!(digits.chars().all(|c| c.is_ascii_digit()));
    Name::new(format!("cn-{words}")).expect(
        "names_generator2 words are lowercase ASCII letters joined by `-`, which a Name allows",
    )
}

/// A pending listener registration, as collected by
/// [`CoreNode::start_with_ready`]: resolves once the listener is bound,
/// yielding the spawned handler's join handle.
type ListenerSetup<'a> = BoxFuture<'a, Result<JoinHandle<Result<()>>>>;

/// Shared per-boot resources the per-method listener constructors need
/// beyond `&self`. Built once in [`CoreNode::start_with_ready`], before
/// registration.
struct ListenerCtx<'a> {
    /// The core node binds to itself: this is `CoreNode::node_name`, passed
    /// as the bound core-node identity of every listener.
    core_node_name: &'a str,
    /// Single time authority behind both the `clock` service handler and the
    /// `clock` topic publisher.
    clock_source: Arc<dyn ClockSource>,
    /// In-memory key/value store shared by the five datastore endpoints
    /// (store, `store_exclusive`, get, list, remove).
    datastore: Arc<datastore::Datastore>,
    /// The daemon's single pairing and observation authorities, shared by every
    /// establishment hook and lifecycle teardown path.
    relationships: node::RelationshipCoordinators,
    /// Refuses the raw calls that change the stack from its instances,
    /// shared by every action and by each service that changes the stack.
    raw_calls: raw_calls::RawCallGate,
}

/// Why a daemon-side registration for a registry method deliberately does
/// not exist. Every variant is a documented decision surfaced by the
/// exhaustive match in [`CoreNode::service_task`], not a silent gap.
enum NotHostedHere {
    /// Hosted by spawned nodes; the daemon is the caller.
    SpawnedNode,
}

impl CoreNode {
    pub fn new(config: CoreNodeConfig) -> Self {
        let CoreNodeConfig {
            messenger,
            node_name,
            arguments,
            root_dir,
            peppy_dirs,
            peppy_config,
            namespace,
            shutdown_token,
            host_addresses,
            log_exporter,
            machine_certificate,
            held_launch_values,
        } = config;

        let manifest_name = match node_name {
            Some(name) => Name::new(name).unwrap(),
            None => derive_core_node_name(),
        };

        let node_startup_timeout = arguments.node_startup_timeout;
        let default_setup_timeout = arguments.default_setup_timeout;
        let health_monitor = arguments.health_monitor;
        let topic_monitoring =
            node::TopicMonitoring::new(arguments.topic_monitor, Arc::new(WallClockSource));
        let restart_backoff = arguments.restart_backoff;
        let clock_publish_interval = arguments.clock_publish_interval;
        let heartbeat_interval = arguments.heartbeat_interval;
        let name_claim_settle = arguments.name_claim_settle;
        let time_source = arguments.time_source.clone();
        let reply_bounds = arguments.reply_bounds;
        let content_version = repo::ContentVersion {
            build: peppy_build(),
            artifacts: arguments.artifact_version.clone(),
        };

        let node_config = NodeConfig {
            peppy_schema: PeppySchema::NodeV1,
            manifest: Manifest {
                name: manifest_name,
                tag: CORE_NODE_TAG.to_string(),
                description: core_node_description(),
                labels: None,
                implements: Vec::new(),
                depends_on: None,
            },
            execution: Execution {
                language: PeppygenLanguage::Rust,
                parameters: arguments.into_parameters(),
                build_cmd: None,
                run_cmd: None,
                container: None,
                endpoints: Default::default(),
                setup_timeout_secs: None,
                codec_api: false,
            },
            interfaces: Default::default(),
            framework: config::node::NodeFramework::default(),
        };

        let instance_id = Name::new(get_random(rng())).expect(
            "names_generator2 output is lowercase ASCII letters, `-` and digits, which a Name allows",
        );
        // The core node is the root of the node stack. Resolve the cooperative
        // shutdown grace and the PyPI mirror from config once and pin them on
        // the stack, with the log exporter, the time and the reply bounds, so
        // every stop path (teardown, node_stop, overwrite) reads the same
        // grace, time and bounds, every build the same mirror, and every log
        // file sends its lines to the same exporter.
        let node_stack = NodeStack::new(node_config.clone(), None, root_dir)
            .with_shutdown_grace(Duration::from_secs(
                peppy_config.lifecycle.shutdown_grace_secs,
            ))
            .with_pypi_mirror(peppy_config.pypi_mirror.clone())
            .with_publish_settings(node_stack::PublishSettings {
                repository: peppy_config.publish_repository.clone(),
                config_source: daemon_config::peppy_config::config_source(&peppy_dirs),
                version: content_version.artifacts.clone(),
            })
            .with_log_exporter(log_exporter)
            .with_time_source(time_source)
            .with_reply_bounds(reply_bounds);
        let node_stack = Arc::new(node_stack);
        let slice_ownership = federation::SliceOwnership::new(node_config.manifest.name.as_str());
        let clock_watches = Arc::new(clock::watch::ClockWatches::new());
        let keys = Arc::new(credentials::DaemonKeys::new(
            peppy_dirs.clone(),
            namespace.as_str(),
            node_config.manifest.name.as_str(),
            instance_id.as_str(),
            machine_certificate,
        ));
        // Every call that the daemon sends to a daemon carries the signature
        // of its boot, and every endpoint of the daemon checks the sender of
        // each call before a handler reads it.
        let messenger = MessengerHandle::from_shared(messenger)
            .signing_calls_with(keys.daemon_signer())
            .checking_calls_with(Arc::new(credentials::DaemonCallCheck::new(
                Arc::clone(&keys),
                Arc::clone(&node_stack),
            )));

        let contract_links = Arc::new(node::ContractLinkCoordinator::new(
            Arc::clone(&node_stack),
            messenger.clone(),
            config::runtime::ProducerRef::new(
                node_config.manifest.name.as_str(),
                instance_id.as_str(),
            ),
            shutdown_token.clone(),
        ));

        Self {
            node_stack,
            node_config,
            instance_id,
            messenger,
            peppy_dirs,
            start_time: Instant::now(),
            node_startup_timeout,
            default_setup_timeout,
            health_monitor,
            topic_monitoring,
            restart_backoff,
            clock_publish_interval,
            heartbeat_interval,
            name_claim_settle,
            content_version,
            peppy_config,
            namespace,
            host_addresses,
            held_launch_values: Arc::new(held_launch_values),
            shutdown_token,
            presence_token: std::sync::Mutex::new(None),
            slice_ownership,
            clock_watches,
            started: AtomicBool::new(false),
            contract_links,
            keys,
        }
    }

    pub fn node_stack(&self) -> &NodeStack {
        &self.node_stack
    }

    /// Tear down every spawned node on a catchable daemon shutdown (ctrl+C /
    /// SIGTERM): cooperatively stop them, then SIGKILL the process group of any
    /// straggler so none outlives the daemon as an orphan. Takes `&self` so the
    /// serve runner can call it after its shutdown-signal branch fires while the
    /// core node's own future is still pinned. See
    /// [`node::teardown_all_instances`]. The daemons of the other machines learn
    /// that the consumers of this one are gone.
    pub async fn teardown_node_stack(&self) {
        teardown_all_instances(
            &self.messenger,
            self.node_name(),
            self.instance_id(),
            &self.node_stack,
        )
        .await;
        self.contract_links.clear().await;
    }

    /// Withdraw this core node's liveliness declaration explicitly, while the
    /// messaging session and the router are still alive.
    ///
    /// Dropping the token is what sends the undeclare, and dropping the
    /// `CoreNode` value would eventually do it. That is too late for a
    /// federated daemon: the serve runner releases the `CoreNode` only after
    /// the messaging router has closed the Honez session and stopped the
    /// managed `honezd`, so the undeclare never leaves the process. An upstream
    /// router holding a routed copy of the declaration then keeps advertising a
    /// core node that has already exited, which shows up as a stale entry in
    /// cross-daemon presence enumeration and as a same-name restart being
    /// refused for colliding with its own ghost.
    ///
    /// Idempotent: taking the `Option` means a core node that never claimed a
    /// name, and a second call, are both no-ops, and the drop path composes
    /// with this one by finding `None`.
    pub fn release_presence(&self) {
        self.presence_token
            .lock()
            .expect("presence token lock never poisoned: teardown cannot panic")
            .take();
    }

    pub fn node_config(&self) -> &NodeConfig {
        &self.node_config
    }

    /// Which launch holds this daemon, and the gate its stack is changed
    /// under, for a test to hold the gate or a reservation.
    #[cfg(any(test, feature = "test-support"))]
    pub fn slice_ownership(&self) -> Arc<federation::SliceOwnership> {
        Arc::clone(&self.slice_ownership)
    }

    /// The issuer of the key files of the instances that a test spawns
    /// itself, so the daemon takes their calls as it takes the calls of the
    /// instances that it starts.
    #[cfg(any(test, feature = "test-support"))]
    pub fn instance_keys(&self) -> InstanceKeys {
        InstanceKeys(Arc::clone(&self.keys))
    }

    /// Bundles what the federation endpoints need from the daemon. Built per
    /// listener rather than stored so it always reflects the current
    /// generation's messenger and shutdown token.
    fn federation_context(&self, ctx: &ListenerCtx<'_>) -> federation::FederationServiceContext {
        federation::FederationServiceContext {
            messenger: self.messenger.clone(),
            core_node_name: ctx.core_node_name.to_owned(),
            ownership: Arc::clone(&self.slice_ownership),
            relationships: ctx.relationships.clone(),
            node_stack: Arc::clone(&self.node_stack),
            // Same string the `info` service reports: one source of truth for
            // "what version is that daemon", so a coordinator comparing
            // versions never has two answers to choose between.
            peppy_version: CORE_NODE_TAG.to_owned(),
            root_instance_id: self.instance_id().to_owned(),
            shutdown_token: self.shutdown_token.clone(),
            raw_calls: ctx.raw_calls.clone(),
            data_root: self.peppy_dirs.root().to_path_buf(),
        }
    }

    pub fn node_name(&self) -> &str {
        self.node_config.manifest.name.as_str()
    }

    pub(crate) fn instance_id(&self) -> &str {
        self.instance_id.as_str()
    }

    /// The daemon-side registration for one registry **service**, or the
    /// documented reason it does not exist here.
    ///
    /// EXHAUSTIVE on purpose, with no wildcard arm: a new [`ServiceId`] variant
    /// fails compilation here until the daemon decides how (or explicitly
    /// why not) to host it.
    fn service_task<'a>(
        &'a self,
        id: ServiceId,
        ctx: &ListenerCtx<'a>,
    ) -> std::result::Result<ListenerSetup<'a>, NotHostedHere> {
        Ok(match id {
            ServiceId::Clock => clock::listen_for_clock(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&ctx.clock_source),
            )
            .boxed(),
            ServiceId::ClockList => clock::list::listen_for_clock_list(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&self.node_stack),
                Arc::clone(&self.clock_watches),
            )
            .boxed(),
            ServiceId::Info => info::listen_for_info(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&self.node_stack),
                self.start_time,
            )
            .boxed(),
            ServiceId::Health => health::listen_for_health(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                self.start_time,
            )
            .boxed(),
            ServiceId::DatastoreStore => datastore::listen_for_datastore_store(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&ctx.datastore),
            )
            .boxed(),
            ServiceId::DatastoreGet => datastore::listen_for_datastore_get(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&ctx.datastore),
            )
            .boxed(),
            ServiceId::DatastoreList => datastore::listen_for_datastore_list(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&ctx.datastore),
            )
            .boxed(),
            ServiceId::DatastoreRemove => datastore::listen_for_datastore_remove(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&ctx.datastore),
            )
            .boxed(),
            ServiceId::DatastoreStoreExclusive => datastore::listen_for_datastore_store_exclusive(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&ctx.datastore),
            )
            .boxed(),
            ServiceId::StackReset => stack::listen_for_stack_reset(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&self.node_stack),
                ctx.relationships.clone(),
                Arc::clone(&self.slice_ownership),
                ctx.raw_calls.clone(),
            )
            .boxed(),
            ServiceId::StackLinks => stack::listen_for_stack_links(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&self.node_stack),
                Arc::clone(ctx.relationships.observation()),
                Arc::clone(&self.slice_ownership),
            )
            .boxed(),
            ServiceId::CallLinks => node::listen_for_call_links(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&self.node_stack),
            )
            .boxed(),
            ServiceId::StackList => stack::listen_for_stack_list(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&self.node_stack),
                Arc::clone(&self.contract_links),
                Arc::clone(&self.slice_ownership),
            )
            .boxed(),
            ServiceId::StackTopics => stack::listen_for_stack_topics(
                self.node_name(),
                stack::StackTopicsContext {
                    messenger: self.messenger.clone(),
                    core_node_name: ctx.core_node_name.to_owned(),
                    instance_id: self.instance_id().to_owned(),
                    node_stack: Arc::clone(&self.node_stack),
                    monitoring: self.topic_monitoring.clone(),
                    clocks: stack::PeerClocks::new(
                        self.messenger.clone(),
                        ctx.core_node_name,
                        self.instance_id(),
                        Arc::clone(&ctx.clock_source),
                        self.node_stack.time().clone(),
                        self.topic_monitoring.policy.timeout,
                    ),
                },
            )
            .boxed(),
            ServiceId::InstanceClock => stack::listen_for_instance_clock(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                self.node_stack.time().clone(),
                self.topic_monitoring.watches.clone(),
            )
            .boxed(),
            ServiceId::ParticipantReserve => federation::listen_for_participant_reserve(
                self.federation_context(ctx),
                self.node_name(),
            )
            .boxed(),
            ServiceId::ParticipantSliceBegin => federation::listen_for_participant_slice_begin(
                self.federation_context(ctx),
                self.node_name(),
            )
            .boxed(),
            ServiceId::ParticipantInstancesRemove => {
                federation::listen_for_participant_instances_remove(
                    self.federation_context(ctx),
                    self.node_name(),
                )
                .boxed()
            }
            ServiceId::ParticipantSetsUpdate => federation::listen_for_participant_sets_update(
                self.federation_context(ctx),
                self.node_name(),
            )
            .boxed(),
            ServiceId::PairCommit => {
                federation::listen_for_pair_commit(self.federation_context(ctx), self.node_name())
                    .boxed()
            }
            ServiceId::ParticipantRelease => federation::listen_for_participant_release(
                self.federation_context(ctx),
                self.node_name(),
            )
            .boxed(),
            ServiceId::RelationshipNotify => federation::listen_for_relationship_notify(
                self.federation_context(ctx),
                self.node_name(),
            )
            .boxed(),
            ServiceId::NodeInit => node::listen_for_node_init(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                self.peppy_dirs.clone(),
                ctx.raw_calls.clone(),
            )
            .boxed(),
            ServiceId::NodeRemove => node::listen_for_node_remove(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&self.node_stack),
                ctx.relationships.clone(),
                Arc::clone(&self.slice_ownership),
                ctx.raw_calls.clone(),
            )
            .boxed(),
            ServiceId::NodeSync => node::listen_for_node_sync(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&self.node_stack),
                self.peppy_dirs.clone(),
                ctx.raw_calls.clone(),
            )
            .boxed(),
            ServiceId::NodeInfo => node::listen_for_node_info(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&self.node_stack),
                Arc::clone(&self.contract_links),
                self.node_startup_timeout,
            )
            .boxed(),
            ServiceId::InstanceDocuments => node::listen_for_instance_documents(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&self.node_stack),
                Arc::clone(&self.contract_links),
            )
            .boxed(),
            ServiceId::NodeStop => node::listen_for_node_stop(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&self.node_stack),
                ctx.relationships.clone(),
                Arc::clone(&self.slice_ownership),
                ctx.raw_calls.clone(),
            )
            .boxed(),
            ServiceId::RepoAdd => repo::listen_for_repo_add(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                self.peppy_dirs.clone(),
                self.content_version.artifacts.clone(),
                ctx.raw_calls.clone(),
            )
            .boxed(),
            ServiceId::RepoExclude => repo::listen_for_repo_exclude(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                self.peppy_dirs.clone(),
                self.content_version.clone(),
                ctx.raw_calls.clone(),
            )
            .boxed(),
            ServiceId::RepoList => repo::listen_for_repo_list(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                self.peppy_dirs.clone(),
            )
            .boxed(),
            ServiceId::RepoRemove => repo::listen_for_repo_remove(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                self.peppy_dirs.clone(),
                self.content_version.clone(),
                ctx.raw_calls.clone(),
            )
            .boxed(),
            ServiceId::ContractLink => self
                .contract_links(ctx)
                .listen(id, node::answer_link)
                .boxed(),
            ServiceId::ContractUnlink => self
                .contract_links(ctx)
                .listen(id, node::answer_unlink)
                .boxed(),
            ServiceId::EndpointOffer => self
                .contract_links(ctx)
                .listen(id, node::answer_offer)
                .boxed(),
            ServiceId::EndpointWithdraw => self
                .contract_links(ctx)
                .listen(id, node::answer_withdraw)
                .boxed(),
            ServiceId::WriteAcquire => self
                .contract_links(ctx)
                .listen(id, node::answer_acquire)
                .boxed(),
            ServiceId::WriteRelease => self
                .contract_links(ctx)
                .listen(id, node::answer_release)
                .boxed(),
            ServiceId::EndpointState => self
                .contract_links(ctx)
                .listen(id, node::answer_state)
                .boxed(),
            ServiceId::WriteFree => self
                .contract_links(ctx)
                .listen(id, node::answer_free)
                .boxed(),
            ServiceId::ConsumerLinked => self
                .contract_links(ctx)
                .listen(id, node::answer_consumer_linked)
                .boxed(),
            ServiceId::NodeTopicStats | ServiceId::WriteAdmission | ServiceId::EndpointUpdate => {
                return Err(NotHostedHere::SpawnedNode);
            }
        })
    }

    fn contract_links<'a>(&'a self, ctx: &ListenerCtx<'a>) -> node::ContractLinkListener<'a> {
        node::ContractLinkListener {
            messenger: &self.messenger,
            core_node: ctx.core_node_name,
            instance_id: self.instance_id(),
            coordinator: &self.contract_links,
        }
    }

    /// The daemon-side registration for one registry **action**. All actions
    /// are daemon-hosted, so unlike [`Self::service_task`] there is no
    /// not-hosted-here escape. EXHAUSTIVE: no wildcard arm.
    fn action_task<'a>(&'a self, id: ActionId, ctx: &ListenerCtx<'a>) -> ListenerSetup<'a> {
        match id {
            ActionId::StackLaunch
            | ActionId::StackBuild
            | ActionId::StackJoin
            | ActionId::StackRemove => stack::listen_for_stack_action(
                id,
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&self.node_stack),
                self.peppy_dirs.clone(),
                stack::StackChangeDefaults {
                    timeouts: stack::StackChangeTimeouts {
                        node_startup: self.node_startup_timeout,
                        default_setup: self.default_setup_timeout,
                        health_monitor: self.health_monitor,
                        restart_backoff: self.restart_backoff,
                    },
                    daemon_defaults: node::DaemonDefaults::from_peppy_config(
                        &self.peppy_config,
                        self.namespace.clone(),
                        self.host_addresses.clone(),
                        Arc::clone(&self.keys),
                        Arc::clone(&self.held_launch_values),
                    ),
                    shutdown_token: self.shutdown_token.clone(),
                    topic_monitoring: self.topic_monitoring.clone(),
                    slice_ownership: Arc::clone(&self.slice_ownership),
                    peppy_version: CORE_NODE_TAG.to_owned(),
                },
                ctx.relationships.clone(),
                ctx.raw_calls.clone(),
            )
            .boxed(),
            ActionId::StackBenchmark => stack::listen_for_stack_benchmark(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&self.node_stack),
                self.peppy_dirs.clone(),
                ctx.raw_calls.clone(),
            )
            .boxed(),
            ActionId::NodeAdd => node::listen_for_node_add(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&self.node_stack),
                self.peppy_dirs.clone(),
                ctx.relationships.clone(),
                Arc::clone(&self.slice_ownership),
                ctx.raw_calls.clone(),
            )
            .boxed(),
            ActionId::NodeBuild => node::listen_for_node_build(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&self.node_stack),
                self.peppy_dirs.clone(),
                Arc::clone(&self.slice_ownership),
                ctx.raw_calls.clone(),
            )
            .boxed(),
            ActionId::NodeRun => node::listen_for_node_run(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                Arc::clone(&self.node_stack),
                node::NodeRunServiceConfig {
                    node_startup_timeout: self.node_startup_timeout,
                    default_setup_timeout: self.default_setup_timeout,
                    peppy_dirs: self.peppy_dirs.clone(),
                    health_monitor: self.health_monitor,
                    topic_monitoring: self.topic_monitoring.clone(),
                    restart_backoff: self.restart_backoff,
                    daemon_defaults: node::DaemonDefaults::from_peppy_config(
                        &self.peppy_config,
                        self.namespace.clone(),
                        self.host_addresses.clone(),
                        Arc::clone(&self.keys),
                        Arc::clone(&self.held_launch_values),
                    ),
                    shutdown_token: self.shutdown_token.clone(),
                    relationships: ctx.relationships.clone(),
                    slice_ownership: Arc::clone(&self.slice_ownership),
                },
                ctx.raw_calls.clone(),
            )
            .boxed(),
            ActionId::RepoRefresh => repo::listen_for_repo_refresh(
                &self.messenger,
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                self.peppy_dirs.clone(),
                self.content_version.clone(),
                ctx.raw_calls.clone(),
            )
            .boxed(),
        }
    }

    /// The daemon-side task fulfilling one registry **topic**. All topics are
    /// daemon-hosted. EXHAUSTIVE: no wildcard arm.
    fn topic_task<'a>(&'a self, id: TopicId, ctx: &ListenerCtx<'a>) -> ListenerSetup<'a> {
        match id {
            // The daemon publishes its own machine's wall ticks whatever its
            // instances read. A simulated domain rides the same topic under
            // its own link_id, published by the instance that supplies it, so
            // the two never collide and framework liveness never waits on a
            // simulator.
            TopicId::Clock => clock::publish_clock(
                self.messenger.clone(),
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                self.clock_publish_interval,
                Arc::clone(&ctx.clock_source),
                self.shutdown_token.clone(),
            )
            .boxed(),
            // Liveness beacon for spawned nodes' watchdogs.
            TopicId::DaemonHeartbeat => clock::publish_daemon_heartbeat(
                self.messenger.clone(),
                ctx.core_node_name,
                self.instance_id(),
                self.node_name(),
                self.heartbeat_interval,
                self.shutdown_token.clone(),
            )
            .boxed(),
            // The coordinator publishes each change as it makes it. The
            // publisher is declared at boot, so the first change finds the
            // followers that subscribed before it.
            TopicId::EndpointStates => async {
                self.contract_links.declare_news().await?;
                let contract_links = Arc::clone(&self.contract_links);
                Ok(tokio::spawn(async move {
                    contract_links.keep_devices_told().await;
                    Ok(())
                }))
            }
            .boxed(),
        }
    }

    /// Reads again the repositories on `@{peppy-release}` that this machine
    /// read for another peppy version, so the daemon never serves hub content
    /// that was not released with it. Runs before any listener exists: a
    /// request that arrives meanwhile, the installer's `repo refresh` among
    /// them, waits for the daemon rather than being refused as a refresh
    /// already in progress. A failure is logged and the daemon starts with
    /// the entries it holds; the next start tries again.
    async fn refresh_release_repositories_for_this_version(&self) {
        let outcome = repo::refresh_release_repositories_for_this_version(
            &self.peppy_dirs,
            &self.content_version,
            std::time::SystemTime::now(),
        )
        .await;
        match outcome {
            Ok(repo::VersionRefresh::NotNeeded) => {}
            Ok(repo::VersionRefresh::Refreshed { ids, failures }) => {
                info!(
                    "Read again {} {} on @{{peppy-release}} that were read for another peppy \
                     version: {}",
                    ids.len(),
                    repo::repository_noun(ids.len()),
                    ids.iter()
                        .map(u64::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                if !failures.is_empty() {
                    tracing::warn!(
                        "{} They are read again at the next start of the daemon.",
                        repo::failure_report(&failures)
                    );
                }
            }
            Err(e) => tracing::warn!(
                "Could not read again the repositories on @{{peppy-release}} read for another \
                 peppy version: {e}"
            ),
        }
    }

    /// Boots the core node: registers every service listener and runs until the
    /// messaging session is torn down. The optional `ready` sender fires once
    /// all listeners are registered (used by tests and the serve runner to
    /// gate dependent startup).
    ///
    /// Side effects performed up front, before listeners are registered:
    /// - **Claims its core-node name** with a liveliness token and refuses to
    ///   boot if a foreign daemon already advertises that name.
    /// - **Deletes the instances directory** (`peppy_dirs.instances_dir()`)
    ///   and the scratch directories of the container commands
    ///   (`peppy_dirs.container_scratch_dir()`) to clear stale state from a
    ///   previous run; see `clear_instances_dir`.
    /// - **Writes/updates `repositories.json5`** via [`repo::ensure_default_repos`]
    ///   so newly-bundled default repos land in pre-existing user configs.
    /// - **Reads again the repositories on `@{peppy-release}` that were read
    ///   for another peppy version** (see
    ///   `repo::refresh_release_repositories_for_this_version`), before any
    ///   listener answers.
    pub async fn start_with_ready(&self, ready: Option<oneshot::Sender<()>>) -> Result<()> {
        // Boot exactly once per instance: a second `start` would re-run the
        // destructive setup below and register every listener twice.
        if self.started.swap(true, Ordering::SeqCst) {
            return Err(crate::Error::AlreadyStarted);
        }

        // Refuse a collision before any destructive setup: a refused boot must
        // leave the running daemon's on-disk state (instances dir) untouched.
        // Retaining the token on `self` keeps the name advertised for the
        // entire daemon generation.
        let token = presence::claim_name(
            &self.messenger,
            self.node_name(),
            self.instance_id(),
            self.name_claim_settle,
        )
        .await?;
        *self
            .presence_token
            .lock()
            .expect("presence token lock never poisoned: the write-once holder cannot panic") =
            Some(token);

        // The removal of an unpacked image can take seconds, so it runs on a
        // thread that can block.
        let peppy_dirs = self.peppy_dirs.clone();
        if let Err(error) =
            tokio::task::spawn_blocking(move || clear_instances_dir(&peppy_dirs)).await
        {
            tracing::warn!("The removal of what earlier instances left did not end: {error}");
        }
        // The key files of the instances of an earlier boot go with its
        // instances, and the command line gets its key file for this boot
        // before any endpoint takes a call.
        self.keys
            .prepare()
            .map_err(|source| crate::Error::CredentialsNotWritten {
                directory: self.peppy_dirs.credentials_dir().display().to_string(),
                source,
            })?;

        // A halt that a daemon before this one wrote stays a halt.
        self.slice_ownership
            .fleet
            .keep_halt_in(self.peppy_dirs.fleet_halt_path());

        // Sync `repositories.json5` against the bundled default template so
        // entries that ship with a newer peppy build land in pre-existing
        // user configs.
        if let Err(e) = repo::ensure_default_repos(&self.peppy_dirs) {
            tracing::warn!("Failed to sync default repositories: {}", e);
        }

        self.refresh_release_repositories_for_this_version().await;

        let core_node_name = self.node_name(); // The core node binds to itself
        info!(
            "Starting the core node with name {} and instance_id {}...",
            self.node_name(),
            self.instance_id(),
        );
        // The `clock` service answers from this machine's own clock, which is
        // what a round-trip against a daemon measures whatever its instances
        // read.
        let clock_source: Arc<dyn ClockSource> = Arc::new(WallClockSource);
        let pairing = Arc::new(node::PairingCoordinator::new(
            Arc::clone(&self.node_stack),
            self.messenger.clone(),
            core_node_name,
            self.instance_id(),
        ));
        let relationships = node::RelationshipCoordinators::new(
            Arc::clone(&self.node_stack),
            Arc::clone(&pairing),
            Arc::new(node::ObservationCoordinator::new(
                Arc::clone(&self.node_stack),
                self.messenger.clone(),
                core_node_name,
                self.instance_id(),
            )),
            Arc::new(node::BindingCoordinator::new(
                Arc::clone(&self.node_stack),
                self.messenger.clone(),
                core_node_name,
                self.instance_id(),
            )),
            Arc::clone(&self.contract_links),
            Arc::new(node::RelationshipNotifier::new(
                self.messenger.clone(),
                core_node_name,
                self.instance_id(),
                pairing,
                self.node_stack.reply_bounds().notify,
                self.node_stack.time().clone(),
                Arc::clone(&self.slice_ownership),
            )),
        );
        let liveness = Arc::clone(&self.node_stack);
        let ctx = ListenerCtx {
            core_node_name,
            clock_source,
            datastore: Arc::new(datastore::Datastore::new(liveness, core_node_name)),
            relationships,
            raw_calls: raw_calls::RawCallGate::new(),
        };
        // Set up all listeners concurrently so startup latency is bounded by
        // the slowest single listener, not the sum of all of them. They're
        // independent: no listener depends on another being registered first.
        //
        // Registration is driven by the registry id enums, so it is
        // exhaustive by construction: a method added to `core-node-api` does
        // not compile here until `service_task` / `action_task` /
        // `topic_task` decides how (or explicitly why not) to host it.
        let mut setup: Vec<ListenerSetup<'_>> = Vec::new();
        for &id in ServiceId::ALL {
            match self.service_task(id, &ctx) {
                Ok(task) => setup.push(task),
                // Documented, deliberate non-registration.
                Err(NotHostedHere::SpawnedNode) => {}
            }
        }
        for &id in ActionId::ALL {
            setup.push(self.action_task(id, &ctx));
        }
        for &id in TopicId::ALL {
            setup.push(self.topic_task(id, &ctx));
        }
        // The daemon interfaces are contracts that the daemon serves, not
        // methods of the registry: they are served from their compiled-in
        // documents.
        setup.push(
            daemon_interfaces::serve(daemon_interfaces::InterfaceContext::new(
                self.messenger.clone(),
                core_node_name,
                self.instance_id(),
                Arc::clone(&self.node_stack),
                Arc::clone(&self.slice_ownership),
            ))
            .boxed(),
        );
        // Background tasks that are not registry methods (nothing a client
        // calls) stay outside the enum-driven loops. Runtime complement to
        // the boot-time presence claim: alarm if a foreign daemon advertises
        // this daemon's name (including one that federates in after boot).
        setup.push(
            presence::watch_for_duplicate_name(
                self.messenger.clone(),
                core_node_name,
                self.instance_id(),
                self.shutdown_token.clone(),
            )
            .boxed(),
        );

        let handles = try_join_all(setup).await?;

        if let Some(ready) = ready {
            let _ = ready.send(());
        }

        // Wait for all service handlers, surfacing the FIRST task that returns
        // an error while the others still run. (`try_join_all` over
        // `JoinHandle`s short-circuits only on a panic; an inner `Err` would
        // wait for all the other listeners, which run until shutdown, and never
        // surface.) A listener dying with an error leaves the daemon broken;
        // aborting the core node lets the daemon exit for its supervisor
        // instead of running on half-alive.
        let mut waiting = handles;
        while !waiting.is_empty() {
            let (result, _index, rest) = select_all(waiting).await;
            result??;
            waiting = rest;
        }

        info!("Shutting down core node...");
        Ok(())
    }
}
