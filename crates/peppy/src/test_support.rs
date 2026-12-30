use config::consts::PEPPYGEN_OUTPUT_PATH;
use config::node::{EndpointDeclaration, EndpointKind, EndpointLabel, NodeConfigParser};
use core_node::{
    CoreNode, CoreNodeArguments, CoreNodeConfig, HealthMonitorPolicy, test_host_addresses,
};
use daemon::state::DaemonState;
use daemon_config::consts::PeppyDirs;
use peppylib::MessengerHandle;
use pmi::{HonezAdapter, HonezdInstance, Messenger, MessengerBackend, MockAdapter, MockInstance};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::sync::Mutex as TokioMutex;
use tokio::task::JoinHandle;

// In-memory `tracing` sink shared with the daemon crates' own tests; this
// crate's integration tests reach it as `peppy::test_support::LogCapture`.
pub use core_node::test_support::LogCapture;
// The line a build writes when it reuses a cached artifact, so the tests that
// read build logs match the one string the daemon emits.
pub use node_stack::CACHED_BUILD_REUSE_PREFIX;
// The newest run log of an instance, read by the docs harness, which depends
// on this crate alone.
pub use node_stack::action_log::test_support::nth_newest_run_log;

/// Reads a node config, applies a mutation, writes it back, and regenerates the fingerprint.
fn modify_node_config(peppy_json5: &Path, modify: impl FnOnce(&mut config::node::NodeConfig)) {
    let mut cfg = NodeConfigParser::from_path(peppy_json5).expect("peppy.json5 should read");
    modify(&mut cfg);
    let content = json5_pretty::to_string_pretty(&cfg).expect("peppy.json5 should serialize");
    std::fs::write(peppy_json5, content).expect("peppy.json5 should update");
    config::fingerprint::create_codegen_fingerprint(peppy_json5, Path::new(PEPPYGEN_OUTPUT_PATH));
}

/// Scope guard for instances that must stay in the daemon's stack for as long
/// as the test still refers to them.
///
/// Hold one per test and pass [`InstanceLifetime::sentinel`] to
/// [`override_run_cmd_while`] (or splice it into a hand-written manifest with
/// [`InstanceLifetime::keep_alive_run_cmd`]) for every node whose instance
/// outlives its own spawn. Every such instance ends when this value drops, so
/// a test's instances are tied to the test rather than to a stopwatch.
#[must_use = "instances stay alive only while this guard is held"]
#[derive(Debug)]
pub struct InstanceLifetime {
    dir: TempDir,
}

impl InstanceLifetime {
    pub fn new() -> Self {
        let dir = TempDir::new().expect("failed to create instance lifetime dir");
        std::fs::write(dir.path().join(LIFETIME_SENTINEL), b"")
            .expect("failed to write instance lifetime sentinel");
        Self { dir }
    }

    /// Path whose existence keeps the instances alive; removed on drop.
    pub fn sentinel(&self) -> PathBuf {
        self.dir.path().join(LIFETIME_SENTINEL)
    }

    /// The keep-alive shell script on its own, for tests that need to compose
    /// it with a prologue of their own (recording the pid before waiting, say).
    pub fn keep_alive_script(&self) -> String {
        keep_alive_script_for(&self.sentinel())
    }

    /// The keep-alive `run_cmd` as an argv, for tests that build a node config
    /// from owned strings.
    pub fn keep_alive_argv(&self) -> Vec<String> {
        keep_alive_argv(&self.sentinel())
    }

    /// The keep-alive `run_cmd` as a JSON5 array literal, for tests that write
    /// their manifests as raw text instead of going through
    /// [`override_run_cmd_while`].
    pub fn keep_alive_run_cmd(&self) -> String {
        let argv = keep_alive_argv(&self.sentinel());
        let quoted = argv
            .iter()
            .map(|a| format!("{a:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("[{quoted}]")
    }
}

impl Default for InstanceLifetime {
    fn default() -> Self {
        Self::new()
    }
}

const LIFETIME_SENTINEL: &str = "instances.alive";

/// The keep-alive argv shared by [`override_run_cmd_while`] and
/// [`InstanceLifetime::keep_alive_run_cmd`]. See the former for why neither
/// exit condition is a duration.
fn keep_alive_argv(sentinel: &Path) -> Vec<String> {
    vec![
        "sh".to_string(),
        "-c".to_string(),
        keep_alive_script_for(sentinel),
    ]
}

/// The keep-alive shell script. `$owner` is deliberately unquoted: it only ever
/// holds a PID, and staying free of double quotes lets callers splice this
/// straight into a JSON5 string literal.
fn keep_alive_script_for(sentinel: &Path) -> String {
    format!(
        "owner=$PPID; while [ -e '{}' ] && kill -0 $owner 2>/dev/null; do sleep 0.1; done",
        sentinel.display()
    )
}

/// Points a node's `run_cmd` at a keep-alive process bounded by `sentinel`
/// rather than by a duration, and clears `build_cmd`, so the test never spawns
/// a real binary.
///
/// A keep-alive bounded by a duration makes "the rest of the test finishes
/// within that duration" a precondition: a test that spawns an instance and
/// then keeps referring to it (a producer named by a later `--link`, say)
/// passes on an idle machine and fails under load with `unknown instance_id`,
/// because the daemon reaps the exited process out of the stack mid-test.
/// Bounding on a sentinel removes the wall-clock dependency: the instance is
/// alive whenever the test still wants it to be.
///
/// Point `sentinel` at a path inside a `TempDir` the test owns. Dropping that
/// `TempDir` at the end of the test ends the process within one poll interval,
/// so the keep-alive is not traded for a long-lived orphan.
///
/// Neither exit condition is a duration, so there is no window to outgrow:
///
/// 1. the sentinel exists: the normal path, ending at `TempDir` drop; and
/// 2. the process that spawned it (the test binary, which hosts the daemon)
///    is still alive. `$PPID` is captured up front rather than read in the
///    loop, because a hard-killed test binary reparents this process to init
///    and `$PPID` would then read as a live PID 1 forever. This is what makes
///    a time cap unnecessary: a `TempDir` that never got cleaned up (SIGKILL,
///    a CI timeout) cannot strand an immortal process.
///
/// The wait is a loop of short sleeps rather than one long `sleep` so that a
/// SIGKILL on the `sh` cannot orphan a long-lived grandchild.
pub fn override_run_cmd_while(peppy_json5: &Path, sentinel: &Path) {
    modify_node_config(peppy_json5, |cfg| {
        cfg.execution.run_cmd = Some(keep_alive_argv(sentinel));
        cfg.execution.build_cmd = None;
    });
}

/// Declares `endpoints` under a node's `execution.endpoints`, each as
/// `(label, kind, description)`, and regenerates the codegen fingerprint, so
/// a test can make an emulated node one the daemon asks for its endpoints.
pub fn declare_endpoints(peppy_json5: &Path, endpoints: &[(&str, EndpointKind, &str)]) {
    modify_node_config(peppy_json5, |cfg| {
        for (label, kind, description) in endpoints {
            cfg.execution.endpoints.insert(
                EndpointLabel::new(*label).expect("a valid endpoint label"),
                EndpointDeclaration {
                    kind: *kind,
                    description: (*description).to_string(),
                },
            );
        }
    });
}

/// Removes the `build_cmd` from a node's config so that integration tests can
/// exercise node operations (add, remove, runtime config) without triggering
/// the actual build step. Regenerates the codegen fingerprint after writing.
pub fn disable_build_cmd(peppy_json5: &Path) {
    modify_node_config(peppy_json5, |cfg| {
        cfg.execution.build_cmd = None;
    });
}

/// Overrides the node `run_cmd` to the given command and leaves `build_cmd`
/// alone, for tests that need both a specific instance process (a keep-alive
/// that records its pid, say) and a real build step.
pub fn override_run_cmd(peppy_json5: &Path, cmd: Vec<String>) {
    modify_node_config(peppy_json5, |cfg| {
        cfg.execution.run_cmd = Some(cmd);
    });
}

/// Overrides the node `build_cmd` to the given command, used by timeout tests that need a
/// long/quiet/loud build subprocess.
pub fn override_build_cmd(peppy_json5: &Path, cmd: Vec<String>) {
    modify_node_config(peppy_json5, |cfg| {
        cfg.execution.build_cmd = Some(cmd);
    });
}

/// Overrides the node `run_cmd` to a long, silent binary (`sleep 30`) and clears `build_cmd`.
/// Used by the run-idle timeout test: the process never produces output and never registers
/// itself with the messaging layer, so it never becomes "ready", and the run-phase idle
/// timeout cancels its start, which kills its process group.
pub fn override_run_cmd_silent(peppy_json5: &Path) {
    modify_node_config(peppy_json5, |cfg| {
        cfg.execution.run_cmd = Some(vec!["sleep".to_string(), "30".to_string()]);
        cfg.execution.build_cmd = None;
    });
}

/// Blocks until `needle` appears in the snapshot returned by `logs`, or panics
/// after `timeout` with the final snapshot. `logs` abstracts the log source:
/// pass `|| capture.logs()` for an in-process [`LogCapture`], or a clone of a
/// buffer drained from a child process's pipes (the daemon-lifecycle e2e test).
pub fn wait_for_log(logs: impl Fn() -> String, needle: &str, timeout: Duration) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if logs().contains(needle) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "Timeout ({timeout:?}) waiting for log entry '{needle}'. Last logs:\n{}",
        logs()
    );
}

// Held only to keep the messaging router (a child process or in-process task)
// alive for the emulation's lifetime: the variants are constructed and stored in
// `_instance`, then dropped with the emulation, but never read.
#[expect(
    dead_code,
    reason = "the value keeps the router alive, and nothing reads it"
)]
#[derive(Debug)]
enum MessengerInstance {
    Mock(MockInstance),
    Honez(HonezdInstance),
}

/// The core node name of an emulated daemon that a test does not name.
const DEFAULT_CORE_NODE_NAME: &str = "test-core-node";

/// The CA of the machines of the emulated daemons. Each emulated daemon
/// proves its machine with a certificate of this CA, so the daemons that
/// share one router take the calls of the command line of each other, as
/// the machines of a federation do.
fn emulated_machines_ca() -> &'static auth::test_support::TestMachineCa {
    static CA: std::sync::LazyLock<auth::test_support::TestMachineCa> =
        std::sync::LazyLock::new(|| {
            auth::test_support::TestMachineCa::root("emulated machines CA")
        });
    &CA
}

/// The machine certificate of the emulated daemon `core_node`, written to
/// the `machine` directory of its data root `root`.
fn emulated_machine_certificate(
    core_node: &str,
    root: &Path,
) -> auth::machine_proof::MachineCertificate {
    let directory = root.join("machine");
    std::fs::create_dir_all(&directory).expect("a directory for the machine certificate");
    let files = emulated_machines_ca().write_machine(&directory, core_node);
    auth::machine_proof::MachineCertificate::of_operator(
        &files.certificate,
        &files.private_key,
        &files.trust_anchor,
    )
    .expect("the machine certificate reads")
}

/// The core node arguments the emulation runs with: a restart backoff that
/// parks every restart, and a health monitor that kills nothing.
pub fn default_arguments() -> CoreNodeArguments {
    CoreNodeArguments {
        node_startup_timeout: Duration::from_secs(120),
        default_setup_timeout: config::node::SetupTimeout::from_secs(30).expect("in range"),
        health_monitor: HealthMonitorPolicy {
            interval: Duration::from_secs(5),
            timeout: Duration::from_secs(3),
            failure_threshold: NonZeroU32::new(3).expect("non-zero"),
            kill_after: None,
        },
        topic_monitor: core_node::test_support::idle_topic_monitor(),
        restart_backoff: core_node::test_support::parked_restart_backoff(),
        clock_publish_interval: Duration::from_millis(100),
        heartbeat_interval: Duration::from_secs(5),
        // Zero: the emulation runs on an in-memory mock broker that is
        // authoritative immediately, with no links to settle.
        name_claim_settle: Duration::ZERO,
        time_source: core_node::TimeSource::System,
        reply_bounds: core_node::ReplyBounds::DEFAULT,
        artifact_version: Err(daemon_config::consts::NoArtifactVersion::Untagged),
    }
}

#[derive(Debug)]
pub struct ServeCommandEmulation {
    /// The daemon's data root. Owned when the emulation created it, borrowed
    /// when a test supplied one so that a later emulation can reopen it.
    root: PathBuf,
    _temp_dir: Option<TempDir>,
    _instance: Option<MessengerInstance>,
    core_node_task: JoinHandle<core_node::Result<()>>,
    shutdown_token: tokio_util::sync::CancellationToken,
    shared_messenger: Arc<TokioMutex<Messenger>>,
    daemon_state_path: PathBuf,
    core_node_name: String,
    slice_ownership: Arc<core_node::SliceOwnership>,
}

impl ServeCommandEmulation {
    pub async fn with_mock() -> Result<Self, pmi::PeppyMessagingInterfaceError> {
        Self::with_mock_named(DEFAULT_CORE_NODE_NAME).await
    }

    /// Starts a daemon on a fresh mock router with the core node arguments
    /// the test chooses, such as the restart backoff.
    pub async fn with_mock_and_arguments(
        arguments: CoreNodeArguments,
    ) -> Result<Self, pmi::PeppyMessagingInterfaceError> {
        let temp_dir = TempDir::new().expect("failed to create temp dir for test");
        let mut instance = MockAdapter::start_router().await?;
        instance.messenger().start_session().await?;
        let messenger = instance.take_messenger();
        let port = messenger.get_host().port();
        Self::setup_with_arguments(
            Arc::new(TokioMutex::new(messenger)),
            port,
            Some(MessengerInstance::Mock(instance)),
            DEFAULT_CORE_NODE_NAME,
            temp_dir.path().to_path_buf(),
            Some(temp_dir),
            arguments,
        )
        .await
    }

    /// Starts a named daemon on a fresh mock router.
    pub async fn with_mock_named(
        core_node_name: &str,
    ) -> Result<Self, pmi::PeppyMessagingInterfaceError> {
        let temp_dir = TempDir::new().expect("failed to create temp dir for test");
        Self::with_mock_named_in(
            core_node_name,
            temp_dir.path().to_path_buf(),
            Some(temp_dir),
        )
        .await
    }

    /// Starts a daemon on a fresh mock router over an existing data root, the
    /// way a daemon restarted by an operator reopens the root the previous
    /// one left behind. The caller owns `root`; two emulations may use it in
    /// sequence, never at once.
    pub async fn with_mock_in(root: &Path) -> Result<Self, pmi::PeppyMessagingInterfaceError> {
        Self::with_mock_named_in(DEFAULT_CORE_NODE_NAME, root.to_path_buf(), None).await
    }

    async fn with_mock_named_in(
        core_node_name: &str,
        root: PathBuf,
        owned: Option<TempDir>,
    ) -> Result<Self, pmi::PeppyMessagingInterfaceError> {
        let mut instance = MockAdapter::start_router().await?;
        instance.messenger().start_session().await?;
        let messenger = instance.take_messenger();
        let port = messenger.get_host().port();
        Self::setup(
            Arc::new(TokioMutex::new(messenger)),
            port,
            Some(MessengerInstance::Mock(instance)),
            core_node_name,
            root,
            owned,
        )
        .await
    }

    /// Starts another named daemon on an existing mock messenger. Sharing the
    /// messenger is the mock adapter's in-process equivalent of separate
    /// sessions attached to one router and lets multi-daemon CLI tests exercise
    /// presence enumeration and cross-daemon service routing.
    pub async fn with_shared_mock(
        shared_messenger: Arc<TokioMutex<Messenger>>,
        core_node_name: &str,
    ) -> Result<Self, pmi::PeppyMessagingInterfaceError> {
        let port = shared_messenger.lock().await.get_host().port();
        let temp_dir = TempDir::new().expect("failed to create temp dir for test");
        Self::setup(
            shared_messenger,
            port,
            None,
            core_node_name,
            temp_dir.path().to_path_buf(),
            Some(temp_dir),
        )
        .await
    }

    pub async fn with_honez() -> Result<Self, pmi::PeppyMessagingInterfaceError> {
        // Host the router session under the `local` namespace so the core node's
        // service queryables are declared under the same namespace the spawned
        // `peppy` CLI opens its control session under. The CLI resolves `local`
        // from the daemon state we write below and connects with
        // `SessionScope::Namespace(local)`; honez sessions interoperate only when
        // their namespaces are equal, so a namespace-free router would leave
        // `node_init` (and every other core-node service) unreachable from the
        // CLI. The router listens on the host `setup` records in the daemon
        // state for the CLI to dial. The other arguments mirror
        // `start_router_ephemeral`'s defaults.
        let mut instance = HonezAdapter::start_router_ephemeral_in_mode(
            config::consts::DEFAULT_MESSAGING_HOST,
            None,
            true,
            pmi::SubscriberBufferSizes::default(),
            Some(pmi::Namespace::local()),
            pmi::DropWait::Deployed,
        )
        .await?;
        instance.messenger().start_session().await?;
        let port = instance.port;
        let messenger = instance.take_messenger();
        let temp_dir = TempDir::new().expect("failed to create temp dir for test");
        Self::setup(
            Arc::new(TokioMutex::new(messenger)),
            port,
            Some(MessengerInstance::Honez(instance)),
            DEFAULT_CORE_NODE_NAME,
            temp_dir.path().to_path_buf(),
            Some(temp_dir),
        )
        .await
    }

    async fn setup(
        shared_messenger: Arc<TokioMutex<Messenger>>,
        port: u16,
        instance: Option<MessengerInstance>,
        core_node_name: &str,
        root: PathBuf,
        owned: Option<TempDir>,
    ) -> Result<Self, pmi::PeppyMessagingInterfaceError> {
        Self::setup_with_arguments(
            shared_messenger,
            port,
            instance,
            core_node_name,
            root,
            owned,
            default_arguments(),
        )
        .await
    }

    async fn setup_with_arguments(
        shared_messenger: Arc<TokioMutex<Messenger>>,
        port: u16,
        instance: Option<MessengerInstance>,
        core_node_name: &str,
        root: PathBuf,
        owned: Option<TempDir>,
        arguments: CoreNodeArguments,
    ) -> Result<Self, pmi::PeppyMessagingInterfaceError> {
        let daemon_state_path = DaemonState::state_file_in(&root);

        let peppy_dirs = PeppyDirs::new(&root);

        // Pre-write an empty repositories.json5 so the daemon's `ensure_default_repos`
        // sees an existing file and treats it as the user's config rather than
        // falling back to the default template wholesale.
        let conf_dir = peppy_dirs.conf_dir();
        std::fs::create_dir_all(&conf_dir).expect("failed to create conf dir");
        let repos_path = conf_dir.join("repositories.json5");
        std::fs::write(&repos_path, "[]").expect("failed to write repositories.json5");

        let shutdown_token = tokio_util::sync::CancellationToken::new();
        let core_node = CoreNode::new(CoreNodeConfig {
            messenger: Arc::clone(&shared_messenger),
            node_name: Some(core_node_name.to_string()),
            host_addresses: Some(test_host_addresses()),
            arguments,
            root_dir: root.clone(),
            peppy_dirs,
            peppy_config: daemon_config::peppy_config::PeppyConfig::default(),
            namespace: config::namespace::Namespace::local(),
            shutdown_token: shutdown_token.clone(),
            log_exporter: log_export::LogExporter::disabled(),
            machine_certificate: Some(emulated_machine_certificate(core_node_name, &root)),
            held_launch_values: daemon_config::launcher::LaunchValues::default(),
        })
        .expect("reserve the daemon's write epoch");
        let core_node_name = core_node.node_name().to_string();
        let slice_ownership = core_node.slice_ownership();

        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let core_node_task =
            tokio::spawn(async move { core_node.start_with_ready(Some(ready_tx)).await });
        if ready_rx.await.is_err() {
            // The ready sender only drops without firing when `start_with_ready`
            // bailed out (or panicked), so the join result holds the real error.
            // Surface it instead of an opaque `RecvError`.
            let failure = core_node_task.await;
            panic!("core node failed before signaling ready: {failure:?}");
        }

        // `ensure_default_repos` runs during `start_with_ready` and appends the
        // bundled defaults (real GitHub URLs) to the empty file we wrote above.
        // Reset the file once the daemon is ready so tests that trigger a
        // refresh (e.g. `repo remove`, which fires a synchronous refresh
        // before responding) don't try to clone real remotes and time out on
        // slow networks. Tests that need specific contents can overwrite this.
        std::fs::write(&repos_path, "[]")
            .expect("failed to reset repositories.json5 after daemon startup");

        let daemon_state = DaemonState::new(
            &core_node_name,
            config::consts::DEFAULT_MESSAGING_HOST,
            port,
            "test-git-hash",
            config::peppy_config::DEFAULT_SHUTDOWN_GRACE_SECS,
            config::namespace::Namespace::local(),
            None,
            PeppyDirs::new(&root).command_line_key_path(),
        );
        DaemonState::write_to(&daemon_state_path, &daemon_state)
            .expect("failed to write daemon state");

        Ok(Self {
            root,
            _temp_dir: owned,
            _instance: instance,
            core_node_task,
            shutdown_token,
            shared_messenger,
            daemon_state_path,
            core_node_name,
            slice_ownership,
        })
    }

    /// Holds the daemon's restarts off until the hold drops, as a removal
    /// does, so a test acts on a `restarting` instance for as long as it
    /// needs.
    pub fn hold_restarts(&self) -> core_node::RestartHold {
        self.slice_ownership.hold_restarts()
    }

    pub fn messenger(&self) -> Arc<TokioMutex<Messenger>> {
        Arc::clone(&self.shared_messenger)
    }

    /// The session that calls the daemon as the command line, signing with
    /// the key of the command line that the daemon wrote at its boot.
    pub fn command_line_handle(&self) -> MessengerHandle {
        let signer =
            pmi::ClientCredential::read(&PeppyDirs::new(&self.root).command_line_key_path())
                .expect("the daemon wrote the key of the command line")
                .into_signer();
        MessengerHandle::from_shared(self.messenger()).signing_calls_with(signer)
    }

    pub fn temp_dir(&self) -> &Path {
        &self.root
    }

    pub fn daemon_state_path(&self) -> &Path {
        &self.daemon_state_path
    }

    pub fn core_node_name(&self) -> &str {
        &self.core_node_name
    }
}

impl Drop for ServeCommandEmulation {
    fn drop(&mut self) {
        self.shutdown_token.cancel();
        self.core_node_task.abort();
    }
}
