use peppy::commands::stack::{
    LaunchSelection, LauncherArgs, StackTimeouts, resolve_rendered, write_selection_records,
};
use peppy::context::AppContext;
use peppy::test_support::{InstanceLifetime, ServeCommandEmulation};
use peppylib::MessengerHandle;
use peppylib::messaging::SenderTarget;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) const TEST_NODE_TAG: &str = "v1";

/// Asserts that the CLI error `err` names the failure `kind` that the daemon
/// gave, as "({kind})", and that it contains `text`.
#[track_caller]
pub(crate) fn assert_daemon_failure(
    err: &impl std::fmt::Display,
    kind: config::failure_kind::PeppyFailureKind,
    text: &str,
) {
    let message = err.to_string();
    assert!(
        message.contains(&format!("({})", kind.name())),
        "the error does not name the failure kind `{kind}`: {message}"
    );
    assert!(
        message.contains(text),
        "the error does not contain {text:?}: {message}"
    );
}

/// The caller a test names itself in a request to the daemon: the command
/// line, whose key [`ServeCommandEmulation::command_line_handle`] signs with.
pub(crate) const CALLER_INSTANCE_ID: &str = core_node_api::names::COMMAND_LINE_INSTANCE_ID;

/// How long a `stack list` request may take before a test gives up on it.
const STACK_LIST_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a daemon gets to boot: write its state file, start its router.
pub(crate) const DAEMON_BOOT: Duration = Duration::from_secs(60);

/// SIGKILLs the daemon on drop so a failing/panicking test never leaks it.
pub(crate) struct DaemonGuard(pub Child);

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The messaging engine a spawned daemon runs.
#[derive(Clone, Copy)]
pub(crate) enum MessagingEngine {
    Mock,
    /// A managed honezd listening on this port. Only the Linux e2e in
    /// `daemon_lifecycle_e2e` boots one.
    #[cfg_attr(
        not(target_os = "linux"),
        expect(dead_code, reason = "only the Linux end-to-end tests start a honezd")
    )]
    Honez {
        port: u16,
    },
}

/// Spawn `peppy service serve` in an isolated home, capturing stdout and
/// stderr so tests can inspect the daemon's output.
pub(crate) fn spawn_daemon(
    home: &std::path::Path,
    engine: MessagingEngine,
) -> (DaemonGuard, Arc<Mutex<String>>) {
    spawn_daemon_with_env(home, engine, &[])
}

/// [`spawn_daemon`] with `envs` added to the daemon's environment.
pub(crate) fn spawn_daemon_with_env(
    home: &std::path::Path,
    engine: MessagingEngine,
    envs: &[(&str, &str)],
) -> (DaemonGuard, Arc<Mutex<String>>) {
    spawn_draining_output(daemon_command(home, engine, envs))
}

/// Spawns the daemon that `command` starts, with its stdout and stderr
/// drained into a shared buffer.
pub(crate) fn spawn_draining_output(mut command: Command) -> (DaemonGuard, Arc<Mutex<String>>) {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn peppy service serve");

    // Drain both streams into a shared buffer so tests can wait for output and
    // the child never blocks on a full pipe. The serve daemon logs to stdout.
    let logs = Arc::new(Mutex::new(String::new()));
    let streams: [Box<dyn std::io::Read + Send>; 2] = [
        Box::new(child.stdout.take().expect("piped stdout")),
        Box::new(child.stderr.take().expect("piped stderr")),
    ];
    for stream in streams {
        let logs_writer = Arc::clone(&logs);
        std::thread::spawn(move || drain_lines_into(stream, &logs_writer));
    }

    (DaemonGuard(child), logs)
}

/// The `peppy service serve` command of a daemon under test, on the data root
/// `home`, with `envs` added to its environment. The caller sets its output.
pub(crate) fn daemon_command(
    home: &std::path::Path,
    engine: MessagingEngine,
    envs: &[(&str, &str)],
) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_peppy"));
    command
        .envs(envs.iter().copied())
        .args(["service", "serve", "--messaging-engine"])
        .arg(match engine {
            MessagingEngine::Mock => "mock",
            MessagingEngine::Honez { .. } => "honez",
        })
        // Pin the child's data root to this per-test home explicitly, so it stays
        // isolated even when the CI job exports its own per-run PEPPY_HOME. The
        // state file needs no extra pinning: it lives in the data root.
        .env(config::consts::PEPPY_HOME_ENV, home)
        .env("TMPDIR", home)
        // A developer's shell may pin a router config, select an external
        // router, or silence the log lines the tests wait for.
        .env_remove("ZENOH_CONFIG")
        .env_remove(config::consts::PEPPY_CONFIG_ENV)
        .env_remove("RUST_LOG");
    if let MessagingEngine::Honez { port } = engine {
        command.env(
            daemon_config::consts::PEPPY_MESSAGING_PORT_VAR_NAME,
            port.to_string(),
        );
    }
    start_with_sighup_at_its_default_action(&mut command);
    command
}

/// Starts the process of `command` with SIGHUP at its default action, whatever
/// the test process inherited (`nohup cargo test` ignores SIGHUP). A daemon
/// keeps a SIGHUP that it starts with ignored, and the tests that send SIGHUP
/// expect a stop.
fn start_with_sighup_at_its_default_action(command: &mut Command) {
    use std::os::unix::process::CommandExt as _;

    // SAFETY: the closure runs in the child between fork and exec. It calls
    // only `signal`, which is async-signal-safe, and touches no memory that
    // another thread of the parent could hold.
    unsafe {
        command.pre_exec(|| {
            if libc::signal(libc::SIGHUP, libc::SIG_DFL) == libc::SIG_ERR {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Appends every line `stream` yields to `logs` until the stream ends. The
/// line is read as bytes and decoded lossily, because `read_line` fails on a
/// line that is not UTF-8.
fn drain_lines_into(stream: impl std::io::Read, logs: &Mutex<String>) {
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line).unwrap_or(0) > 0 {
        logs.lock()
            .unwrap()
            .push_str(&String::from_utf8_lossy(&line));
        line.clear();
    }
}

/// A line that is not UTF-8 (a child of the daemon may print one) does not
/// end the drain: a drain that stopped would leave the pipe to fill and the
/// daemon to block on its next log write.
#[test]
fn the_drain_reads_past_a_line_that_is_not_utf8() {
    let logs = Mutex::new(String::new());
    drain_lines_into(std::io::Cursor::new(b"first\n\xff\nlast\n".to_vec()), &logs);
    assert_eq!(*logs.lock().unwrap(), "first\n\u{fffd}\nlast\n");
}

/// The line a daemon prints once its serve loop is up.
pub(crate) const SERVE_INITIALIZED: &str = "Serve command initialized!";
/// The daemon's refusal of a taken honez port, and honezd's own bind failure
/// quoted from its log. The honez boot helpers below serve the Linux e2e in
/// `daemon_lifecycle_e2e` and every `log_export_e2e` test.
#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "only the Linux end-to-end tests start a honezd")
)]
const PORT_IN_USE: [&str; 2] = ["Honez router port already in use", "Address already in use"];
/// How many times a test boots a honez daemon again on a new port. The port
/// comes from the ephemeral range other tests' honez sessions draw from.
#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "only the Linux end-to-end tests start a honezd")
)]
pub(crate) const PORT_ATTEMPTS: usize = 3;

/// A port that was free a moment ago.
#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "only the Linux end-to-end tests start a honezd")
)]
pub(crate) fn free_port() -> u16 {
    std::net::TcpListener::bind("0.0.0.0:0")
        .expect("bind an ephemeral port")
        .local_addr()
        .expect("local address")
        .port()
}

/// How the boot of a honez daemon went.
#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "only the Linux end-to-end tests start a honezd")
)]
pub(crate) enum Boot {
    Ready,
    /// Another process took the honez port first.
    PortCollision,
}

/// Waits for `ready` in the daemon's logs, or a port collision.
#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "only the Linux end-to-end tests start a honezd")
)]
pub(crate) fn wait_for_boot(
    daemon: &mut DaemonGuard,
    logs: &Arc<Mutex<String>>,
    ready: &str,
) -> Boot {
    wait_for_daemon(daemon, logs, DAEMON_BOOT, ready, |snapshot| {
        if PORT_IN_USE.iter().any(|needle| snapshot.contains(needle)) {
            return Some(Boot::PortCollision);
        }
        snapshot.contains(ready).then_some(Boot::Ready)
    })
}

/// A daemon on its own home and honez port, spawned from the `peppy`
/// binary: the `peppy` commands a test runs reach it as second processes.
/// Linux only: the managed honezd is what lets a second process reach the
/// daemon.
#[cfg(target_os = "linux")]
pub(crate) struct HonezDaemon {
    pub home: tempfile::TempDir,
    pub port: u16,
    pub guard: DaemonGuard,
    pub logs: Arc<Mutex<String>>,
}

#[cfg(target_os = "linux")]
impl HonezDaemon {
    /// Boots a daemon whose config file holds its core node name and
    /// `config_fields`, with `envs` added to its environment. `prepare`
    /// writes the other files of its home before the boot. A port that
    /// another process takes first gets a new home and port, up to
    /// [`PORT_ATTEMPTS`] times.
    pub(crate) fn boot(
        core_node_name: &str,
        config_fields: &str,
        envs: &[(&str, &str)],
        prepare: impl Fn(&daemon_config::consts::PeppyDirs),
    ) -> Self {
        for _ in 0..PORT_ATTEMPTS {
            let home = tempfile::tempdir().expect("temp home");
            let dirs = daemon_config::consts::PeppyDirs::new(home.path());
            std::fs::create_dir_all(dirs.conf_dir()).expect("create the conf dir");
            std::fs::write(
                dirs.conf_dir().join("peppy_config.json5"),
                format!("{{ core_node_name: \"{core_node_name}\", {config_fields} }}\n"),
            )
            .expect("write the config");
            prepare(&dirs);

            let port = free_port();
            let (mut guard, logs) =
                spawn_daemon_with_env(home.path(), MessagingEngine::Honez { port }, envs);
            if matches!(
                wait_for_boot(&mut guard, &logs, SERVE_INITIALIZED),
                Boot::Ready
            ) {
                return Self {
                    home,
                    port,
                    guard,
                    logs,
                };
            }
        }
        panic!("{PORT_ATTEMPTS} attempts in a row hit a port collision");
    }

    pub(crate) fn dirs(&self) -> daemon_config::consts::PeppyDirs {
        daemon_config::consts::PeppyDirs::new(self.home.path())
    }

    /// The command `peppy` with `args` against this daemon, not started yet.
    pub(crate) fn peppy_command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_peppy"));
        command
            .args(args)
            .env(config::consts::PEPPY_HOME_ENV, self.home.path())
            .env(
                daemon_config::consts::PEPPY_MESSAGING_PORT_VAR_NAME,
                self.port.to_string(),
            )
            .env_remove("ZENOH_CONFIG")
            .env_remove(config::consts::PEPPY_CONFIG_ENV);
        command
    }

    /// Runs `peppy` with `args` against this daemon. Returns whether it
    /// succeeded and what it printed.
    pub(crate) fn peppy_outcome(&self, args: &[&str]) -> (bool, String) {
        let output = self.peppy_command(args).output().expect("run peppy");
        let printed = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.success(), printed)
    }

    /// Runs `peppy` with `args` against this daemon, which succeeds. Returns
    /// what it printed.
    pub(crate) fn peppy(&self, args: &[&str]) -> String {
        let (success, printed) = self.peppy_outcome(args);
        assert!(
            success,
            "`peppy {}` failed:\n{printed}\nDaemon output:\n{}",
            args.join(" "),
            self.logs.lock().unwrap()
        );
        printed
    }

    /// Stages `manifest` as the node `name` in a new nodes directory. Returns
    /// the nodes directory, which the caller holds for as long as the daemon
    /// may read the node, and the node directory.
    pub(crate) fn install_node(
        &self,
        name: &str,
        manifest: &str,
    ) -> (tempfile::TempDir, std::path::PathBuf) {
        let nodes = tempfile::tempdir().expect("temp nodes dir");
        // A node directory is added by the binary that generated its code.
        let git_hash =
            read_daemon_git_hash(&daemon::state::DaemonState::state_file_in(self.home.path()));
        let node_dir = install_node_manifest(nodes.path(), name, &git_hash, manifest);
        (nodes, node_dir)
    }

    /// Stops the daemon with SIGTERM and waits for it to exit. Returns its
    /// home and what it printed.
    pub(crate) fn stop(mut self, exit_bound: Duration) -> (tempfile::TempDir, String) {
        let pid = rustix::process::Pid::from_child(&self.guard.0);
        rustix::process::kill_process(pid, rustix::process::Signal::TERM)
            .expect("signal the daemon");
        let status = wait_for_exit(&mut self.guard.0, exit_bound);
        let printed = self.logs.lock().unwrap().clone();
        assert!(status.success(), "the daemon exits cleanly:\n{printed}");
        (self.home, printed)
    }
}

/// Polls `probe` until it yields a value, or panics after `bound` naming `what`.
pub(crate) fn poll_for<T>(bound: Duration, what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + bound;
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {bound:?} waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Polls `probe` over the daemon's log snapshot until it yields a value. A
/// daemon that exits first, or yields nothing within `bound`, fails the test
/// with its logs.
pub(crate) fn wait_for_daemon<T>(
    daemon: &mut DaemonGuard,
    logs: &Arc<Mutex<String>>,
    bound: Duration,
    what: &str,
    mut probe: impl FnMut(&str) -> Option<T>,
) -> T {
    let deadline = Instant::now() + bound;
    loop {
        let snapshot = logs.lock().unwrap().clone();
        if let Some(value) = probe(&snapshot) {
            return value;
        }
        if let Some(status) = daemon.0.try_wait().expect("poll the daemon") {
            panic!("the daemon exited with {status} before {what}. Logs:\n{snapshot}");
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {bound:?} waiting for {what}. Logs:\n{snapshot}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Wait for the child to exit, returning its status, or panic after `timeout`.
pub(crate) fn wait_for_exit(child: &mut Child, timeout: Duration) -> std::process::ExitStatus {
    poll_for(timeout, "the daemon's exit", || {
        child.try_wait().expect("try_wait")
    })
}

/// The node graph `stack list` reports for `core_node_name`, as the caller
/// every test asks with.
pub(crate) async fn stack_graph(
    messenger: &MessengerHandle,
    core_node_name: &str,
) -> core_node_api::SerializedNodeGraph {
    let response = stack_list(messenger, core_node_name).await;
    serde_json::from_str(&response.graph_json).expect("graph_json should parse")
}

/// Asserts that `stack list` shows `expected` instances of `node_name` at the
/// standard test tag. `moment` names the point of the test ("before run",
/// "after stop") in the failure.
pub(crate) async fn assert_instance_count(
    messenger: &MessengerHandle,
    core_node_name: &str,
    node_name: &str,
    expected: usize,
    moment: &str,
) {
    let graph = stack_graph(messenger, core_node_name).await;
    let node = graph
        .find_node(node_name, TEST_NODE_TAG)
        .unwrap_or_else(|| {
            panic!(
                "graph should contain the added node. Got: {:?}",
                graph
                    .nodes
                    .iter()
                    .map(core_node_api::SerializedNode::label)
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(
        node.instance_count(),
        expected,
        "graph should show {expected} instance(s) {moment}. Got: {:?}",
        graph
            .nodes
            .iter()
            .map(|n| (n.label(), n.instance_count()))
            .collect::<Vec<_>>()
    );
}

/// One `stack list` answer from `core_node_name`.
async fn stack_list(
    messenger: &MessengerHandle,
    core_node_name: &str,
) -> core_node_api::encoding::StackListResponse {
    peppylib::core_node::transport::poll(
        &core_node_api::encoding::StackListRequest::new(),
        messenger,
        core_node_name,
        CALLER_INSTANCE_ID,
        core_node_name,
        STACK_LIST_TIMEOUT,
    )
    .await
    .expect("stack_list request should complete")
}

/// Builds a node-shaped [`SenderTarget`] with the standard test tag. Panics on
/// invalid names; tests use known-good values only.
pub(crate) fn test_node_target(name: &str) -> SenderTarget {
    SenderTarget::node(name, TEST_NODE_TAG).expect("test node target")
}

/// Parses a `--core-node` target. Panics on an invalid name; tests use
/// known-good values only.
pub(crate) fn test_core_node_name(name: &str) -> config::runtime::CoreNodeName {
    config::runtime::CoreNodeName::parse(name).expect("test core node name")
}

pub(crate) fn read_daemon_git_hash(daemon_state_path: &std::path::Path) -> String {
    let state = daemon::state::DaemonState::read_from(daemon_state_path)
        .expect("daemon state should read and parse");
    assert!(
        !state.git_hash.is_empty(),
        "daemon state should include a non-empty git_hash"
    );
    state.git_hash
}

/// The on-disk layout the daemon expects of a staged node, written once: the
/// manifest, its codegen fingerprint, and the `git.hash` under the peppy output
/// dir. Every staging helper builds on this and differs only in how it
/// produces `manifest`.
pub(crate) fn install_node_manifest(
    nodes_directory: &std::path::Path,
    node_name: &str,
    git_hash: &str,
    manifest: &str,
) -> std::path::PathBuf {
    let node_dir = nodes_directory.join(node_name);
    std::fs::create_dir_all(&node_dir).expect("failed to create node directory");
    let node_config_path = node_dir.join(config::consts::NODE_CONFIG_FILE);
    std::fs::write(&node_config_path, manifest).expect("failed to write node config");
    config::fingerprint::create_codegen_fingerprint(
        &node_config_path,
        std::path::Path::new(config::consts::PEPPYGEN_OUTPUT_PATH),
    );

    let peppy_output_dir = node_dir.join(daemon_config::consts::PEPPY_OUTPUT_DIR);
    std::fs::create_dir_all(&peppy_output_dir).expect("failed to create peppy output directory");
    std::fs::write(peppy_output_dir.join("git.hash"), git_hash)
        .expect("failed to write node git hash");
    node_dir
}

/// The `run_cmd` array body of a manifest, one JSON5 string per argument.
pub(crate) fn run_cmd_json5(run_cmd: &[impl AsRef<str>]) -> String {
    run_cmd
        .iter()
        .map(|arg| serde_json::to_string(arg.as_ref()).expect("run_cmd arg should serialize"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Writes the smallest manifest a test node runs from: a name, a tag and an
/// explicit `run_cmd` (so the daemon's build phase is skipped), the
/// [`write_node_config_for_helper`] manifest without any optional block.
pub(crate) fn write_minimal_node_config(
    nodes_directory: &std::path::Path,
    node_name: &str,
    node_tag: &str,
    git_hash: &str,
    run_cmd: &[impl AsRef<str>],
) -> std::path::PathBuf {
    write_node_config_for_helper(
        nodes_directory,
        node_name,
        node_tag,
        git_hash,
        run_cmd,
        None,
        None,
        None,
    )
}

/// Writes a minimal peppy.json5 with an explicit `run_cmd` (so the daemon's
/// build phase is skipped), optional `depends_on` / `implements` manifest
/// blocks, and an optional top-level `interfaces` block, staged via
/// [`install_node_manifest`].
#[expect(
    clippy::too_many_arguments,
    reason = "a test helper takes each value that a test varies as one argument"
)]
pub(crate) fn write_node_config_for_helper(
    nodes_directory: &std::path::Path,
    node_name: &str,
    node_tag: &str,
    git_hash: &str,
    run_cmd: &[impl AsRef<str>],
    depends_on_json5: Option<&str>,
    implements_json5: Option<&str>,
    interfaces_json5: Option<&str>,
) -> std::path::PathBuf {
    let run_cmd_json5 = run_cmd_json5(run_cmd);
    let manifest_extra = implements_json5
        .map_or_default(|implements| format!(",\n            implements: {implements}"))
        + &depends_on_json5.map_or_default(|deps| format!(",\n            depends_on: {deps}"));
    let interfaces_extra =
        interfaces_json5.map_or_default(|ifaces| format!(",\n            interfaces: {ifaces}"));
    let body = format!(
        r#"{{
            peppy_schema: "node/v1",
            manifest: {{
                name: "{node_name}",
                tag: "{node_tag}",
                description: ["A test node."]{manifest_extra}
            }}{interfaces_extra},
            execution: {{
                language: "rust",
                run_cmd: [{run_cmd_json5}]
            }}
        }}"#
    );
    install_node_manifest(nodes_directory, node_name, git_hash, &body)
}

/// Writes `dir/peppy.json5`, the smallest node manifest a repository indexes:
/// no interfaces, and `true` as its build and run commands.
pub(crate) fn write_indexable_node(dir: &std::path::Path, name: &str, tag: &str) {
    std::fs::create_dir_all(dir).expect("create node dir");
    std::fs::write(
        dir.join(config::consts::NODE_CONFIG_FILE),
        format!(
            r#"{{
  peppy_schema: "node/v1",
  manifest: {{ name: "{name}", tag: "{tag}", description: ["A test node."] }},
  interfaces: {{}},
  execution: {{ language: "rust", build_cmd: ["true"], run_cmd: ["true"] }},
}}"#
        ),
    )
    .expect("write peppy.json5");
}

/// Registers node directories in the daemon's node cache (`cache/nodes.json5`)
/// so a `name:tag` reference (a launcher deployment source, or a dependency
/// absent from the stack) resolves without a full `repo refresh`.
/// `peppy_root` is the serve emulation's peppy dir root (`serve.temp_dir()`).
/// Call this AFTER the node configs' final bytes are on disk (a pinned add
/// verifies the manifest bytes against the entry's fingerprint) and after any
/// `repo refresh` in the test, which rewrites the cache file.
pub(crate) fn register_repo_caches(
    peppy_root: impl AsRef<std::path::Path>,
    nodes: &[(&str, &str, &std::path::Path)],
) {
    let peppy_dirs = daemon_config::consts::PeppyDirs::new(peppy_root.as_ref());
    std::fs::create_dir_all(peppy_dirs.cache_dir()).expect("failed to create cache dir");

    let node_entries: Vec<serde_json::Value> = nodes
        .iter()
        .map(|(name, tag, dir)| {
            let manifest_path = dir.join(config::consts::NODE_CONFIG_FILE);
            let content =
                std::fs::read_to_string(&manifest_path).expect("node manifest should exist");
            let parsed = config::node::NodeConfigParser::from_content(&content)
                .expect("node manifest should parse");
            serde_json::json!({
                "node_name": name,
                "node_tag": tag,
                "sha256": config::fingerprint::fingerprint_for_bytes(content.as_bytes()),
                // The origin, the links and the descriptions are serialized
                // from the types `repo refresh` writes, so a change to their
                // shape reaches this fixture.
                "origin": daemon_config::repository::EntryOrigin::Fs { path: manifest_path },
                "links": core_node::DeclaredLinks::from(&parsed.manifest),
                "descriptions": core_node::CachedDescriptions::of_document(
                    &parsed.manifest.description
                ),
            })
        })
        .collect();
    std::fs::write(
        core_node::nodes_repo_cache_path(&peppy_dirs),
        serde_json::to_string_pretty(&node_entries).expect("serialize nodes cache"),
    )
    .expect("failed to write nodes.json5");
}

/// The record `stack resolve --selections` owes one selection: what `stack
/// resolve` gives for that selection alone, the flat launcher read back as
/// JSON.
pub(crate) fn record_of_a_lone_resolve(
    dirs: &daemon_config::consts::PeppyDirs,
    launcher: &std::path::Path,
    selection: &LaunchSelection,
) -> serde_json::Value {
    match resolve_rendered(
        dirs,
        launcher.to_path_buf(),
        &selection.words,
        &selection.joins,
    ) {
        Ok((document, report)) => {
            let flat: serde_json::Value =
                json5::from_str(&document).expect("the flat launcher parses");
            serde_json::json!({ "launcher": flat, "report": report })
        }
        Err(error) => serde_json::json!({ "error": error.to_string() }),
    }
}

/// The records `write_selection_records` writes for `selections`, one parsed
/// line each.
pub(crate) fn selection_records(
    dirs: &daemon_config::consts::PeppyDirs,
    launcher: &std::path::Path,
    selections: &[LaunchSelection],
) -> Vec<serde_json::Value> {
    let mut written = Vec::new();
    write_selection_records(dirs, launcher.to_path_buf(), selections, &mut written)
        .expect("the launcher loads");
    String::from_utf8(written)
        .expect("the records are UTF-8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("each line is one JSON record"))
        .collect()
}

/// A `build_cmd` that appends one line to `counter` per run. The counter
/// lives outside the node directory so it never enters the staged tree, which
/// is what lets a test build the same sources twice and count the builds.
pub(crate) fn counting_build_cmd(counter: &std::path::Path) -> Vec<String> {
    vec![
        "sh".to_string(),
        "-c".to_string(),
        format!("echo built >> '{}'", counter.display()),
    ]
}

/// How many times [`counting_build_cmd`] ran.
pub(crate) fn build_count(counter: &std::path::Path) -> usize {
    std::fs::read_to_string(counter).map_or(0, |contents| contents.lines().count())
}

/// The build logs the daemon rooted at `peppy_root` wrote for `name:tag`,
/// oldest first: their file names carry a millisecond timestamp, so name order
/// is creation order.
pub(crate) fn build_logs_for(peppy_root: &std::path::Path, name: &str, tag: &str) -> Vec<String> {
    let log_dir = daemon_config::consts::PeppyDirs::new(peppy_root).logs_dir_build();
    let prefix = format!("{name}_{tag}_");
    let mut paths: Vec<std::path::PathBuf> = std::fs::read_dir(&log_dir)
        .unwrap_or_else(|e| panic!("build log dir {} should exist: {e}", log_dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&prefix))
        })
        .collect();
    paths.sort();
    paths
        .iter()
        .map(|path| std::fs::read_to_string(path).expect("build log should be readable"))
        .collect()
}

/// The artifacts stored for `name:tag` under `peppy_root`, in name order.
pub(crate) fn built_artifacts_for(
    peppy_root: &std::path::Path,
    name: &str,
    tag: &str,
) -> Vec<std::path::PathBuf> {
    let dir = daemon_config::consts::PeppyDirs::new(peppy_root).built_node_dir(name, tag);
    let mut paths: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("built node dir {} should exist: {e}", dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    paths.sort();
    paths
}

/// The standard local-path `node add` (no sync, build, no run), for tests
/// that assert on the outcome themselves; [`add_built_node`] wraps it for the
/// expect-success case.
pub(crate) fn node_add_command(source: &std::path::Path) -> peppy::commands::node::NodeCommand {
    peppy::commands::node::NodeCommand {
        command: peppy::commands::node::NodeCommands::Add {
            clock: None,
            publish_clock: None,
            restart: None,
            max_restarts: None,
            source: Some(source.display().to_string()),
            git_ref: None,
            sync: false,
            build: true,
            run: false,
            args: Vec::new(),
            instance_id: None,
            links: Vec::new(),
            vacant_links: Vec::new(),
            idle_timeout: 60,
            max_timeout: 3600,
            force: false,
        },
    }
}

/// Writes a node config and adds/builds it without running an instance.
pub(crate) fn add_built_node(ctx: &Arc<AppContext>, dir: &std::path::Path, config: &str) {
    use peppy::commands::Command;
    std::fs::write(dir.join(config::consts::NODE_CONFIG_FILE), config).expect("write node config");
    node_add_command(dir)
        .execute(ctx)
        .expect("node add should succeed");
}

/// The target of a link, as `--link` reads it.
pub(crate) fn link_target(target: &str) -> config::runtime::LinkTarget {
    target.parse().expect("a link target")
}

/// Builds the standard `node run` command used by pairing/observer e2e tests.
pub(crate) fn node_run_command(
    instance_id: &str,
    node: &str,
    links: Vec<(String, String)>,
    vacant_links: Vec<(String, String)>,
) -> peppy::commands::node::NodeCommand {
    let links = links
        .into_iter()
        .map(|(link_id, target)| (link_id, link_target(&target)))
        .collect();
    let vacant_links = vacant_links
        .into_iter()
        .map(|(link_id, reason)| {
            let reason = daemon_config::launcher::VacantReason::new(&reason)
                .expect("test reasons say something");
            (link_id, reason)
        })
        .collect();
    peppy::commands::node::NodeCommand {
        command: peppy::commands::node::NodeCommands::Run {
            clock: None,
            publish_clock: None,
            restart: None,
            max_restarts: None,
            node_ref: None,
            node_name: Some(node.to_string()),
            tag: Some(TEST_NODE_TAG.to_string()),
            args: Vec::new(),
            instance_id: Some(instance_id.to_string()),
            links,
            vacant_links,
            idle_timeout: 60,
            max_timeout: 3600,
            build: false,
        },
    }
}

/// Starts the ready and health services every emulated test instance exposes.
pub(crate) async fn emulate_startup_services(
    messenger: &MessengerHandle,
    core_node_name: &str,
    node_name: &str,
    instance_id: &str,
) {
    peppylib::services::ready::listen_for_node_ready(
        messenger,
        core_node_name,
        instance_id,
        test_node_target(node_name),
    )
    .await
    .expect("ready service should start");
    peppylib::services::health::listen_for_node_health(
        messenger,
        core_node_name,
        instance_id,
        test_node_target(node_name),
    )
    .await
    .expect("health service should start");
}

/// Starts the services an emulated test instance exposes when the test ends
/// the instance's process itself: the [`emulate_startup_services`] pair, which
/// a launch polls before it counts the instance started, and a shutdown
/// service that answers the daemon's cooperative stop request without ending
/// the process. The services run until the test ends: their task handles
/// detach on drop.
pub(crate) async fn emulate_node_services(
    messenger: &MessengerHandle,
    core_node_name: &str,
    node_name: &str,
    instance_id: &str,
) {
    emulate_startup_services(messenger, core_node_name, node_name, instance_id).await;
    let (_shutdown, _) = peppylib::services::shutdown::listen_for_shutdown(
        messenger,
        core_node_name,
        instance_id,
        test_node_target(node_name),
    )
    .await
    .expect("shutdown service should start");
}

/// Installs the shutdown service an emulated instance owes, wired to actually
/// end the process: the daemon's cooperative request is answered *and* the
/// `run_cmd` is killed, so the stop completes at once.
///
/// Without this a stopped instance answers nothing and the daemon falls back to
/// waiting out its deadline (~12s per stop, 5s on a run-failure unwind), which
/// is pure dead time in tests that stop instances.
///
/// `pidfile` is where the node's own `run_cmd` recorded `$$`. It is read at
/// shutdown time, not at install time, so it names the live process even for a
/// run that failed before the CLI could log a pid. A node whose instances run
/// sequentially (the usual emulated shape) therefore always kills the right
/// one; the file is rewritten by each spawn.
pub(crate) async fn emulate_cooperative_shutdown(
    messenger: &MessengerHandle,
    core_node_name: &str,
    node_name: &str,
    instance_id: &str,
    pidfile: std::path::PathBuf,
) {
    let (_shutdown, shutdown_rx) = peppylib::services::shutdown::listen_for_shutdown(
        messenger,
        core_node_name,
        instance_id,
        test_node_target(node_name),
    )
    .await
    .expect("shutdown service should start");
    tokio::spawn(async move {
        if shutdown_rx.await.is_err() {
            return;
        }
        let Ok(pid) = std::fs::read_to_string(&pidfile) else {
            return;
        };
        let pid = pid.trim();
        if !pid.is_empty() {
            let _ = Command::new("kill").args(["-KILL", pid]).status();
        }
    });
}

/// A node declaring one `arm_link/v1` participant slot of the given
/// `cardinality`, with the `interfaces.topics` entries the role owes: `emits`
/// must cover the role's topics exactly, `consumes` names the counterpart's.
/// `run_cmd` is a keep-alive so the daemon has a real process to own; the
/// node's services are emulated in-process by the test. The keep-alive lasts
/// as long as `instances`: the pairing tests drive long
/// establish/stop/repair/remove sequences and every step needs its instances
/// still in the stack.
pub(crate) fn pairing_node_config(
    name: &str,
    role: &str,
    link_id: &str,
    cardinality: config::node::Cardinality,
    instances: &InstanceLifetime,
    pidfile: &std::path::Path,
) -> String {
    pairing_node_config_writing_pid_to(
        name,
        role,
        link_id,
        cardinality,
        instances,
        &format!("'{}'", pidfile.display()),
    )
}

/// [`pairing_node_config`] with the pidfile as a shell word, so a node whose
/// instances share one manifest can key the file on the instance: the
/// working directory's name is the instance id, so
/// `'<dir>/'$(basename \"$PWD\")'.pid'` names one file per instance.
pub(crate) fn pairing_node_config_writing_pid_to(
    name: &str,
    role: &str,
    link_id: &str,
    cardinality: config::node::Cardinality,
    instances: &InstanceLifetime,
    pidfile_word: &str,
) -> String {
    let cardinality = cardinality.as_str();
    let (emits, consumes) = arm_link_topics(role);
    // Records the daemon-tracked pid ($$ is the shell it spawned) before
    // waiting, so `emulate_cooperative_shutdown` can end this exact process.
    let run_cmd = format!(
        r#"["sh", "-c", "echo $$ > {pidfile_word}; {}"]"#,
        instances.keep_alive_script()
    );
    format!(
        r#"{{
            peppy_schema: "node/v1",
            manifest: {{
                name: "{name}",
                tag: "{TEST_NODE_TAG}",
                description: ["A test node."],
                depends_on: {{
                    pairings: [
                        {{ name: "arm_link", tag: "v1", role: "{role}", link_id: "{link_id}", cardinality: "{cardinality}" }}
                    ]
                }}
            }},
            interfaces: {{
                topics: {{
                    emits: [{{ link_id: "{link_id}", name: "{emits}" }}],
                    consumes: [{{ link_id: "{link_id}", name: "{consumes}" }}]
                }}
            }},
            execution: {{ language: "rust", run_cmd: {run_cmd} }}
        }}"#
    )
}

/// The `(emitted, consumed)` topic names of [`ARM_LINK_PAIRING`] for a role,
/// so a manifest's entries stay in step with the document.
pub(crate) fn arm_link_topics(role: &str) -> (&'static str, &'static str) {
    match role {
        "controller" => ("joint_commands", "joint_states"),
        "arm" => ("joint_states", "joint_commands"),
        other => panic!("arm_link declares no role `{other}`"),
    }
}

/// Starts the in-process services an emulated pairing instance exposes (ready,
/// health, shutdown) plus its `peer_update` endpoint, and hands back the
/// pairing slot's set watch. For tests that drive several pairing instances
/// through one launch and read the set each one is delivered.
pub(crate) async fn emulate_pairing_node_services(
    messenger: &MessengerHandle,
    core_node_name: &str,
    node_name: &str,
    instance_id: &str,
    link_id: &str,
    cardinality: config::node::Cardinality,
) -> tokio::sync::watch::Receiver<peppylib::messaging::PeerSetState> {
    emulate_node_services(messenger, core_node_name, node_name, instance_id).await;

    serve_peer_update(
        messenger,
        core_node_name,
        node_name,
        instance_id,
        link_id,
        cardinality,
    )
    .await
}

/// Emulates a spawned pairing instance's in-process services (ready, health,
/// shutdown, `peer_update`) and hands back the pairing slot's set watch. Unlike
/// [`emulate_pairing_node_services`] its shutdown ends the `run_cmd` process
/// whose pid `pidfile` holds.
pub(crate) async fn emulate_pairing_instance(
    messenger: &MessengerHandle,
    core_node_name: &str,
    node_name: &str,
    instance_id: &str,
    link_id: &str,
    cardinality: config::node::Cardinality,
    pidfile: &std::path::Path,
) -> tokio::sync::watch::Receiver<peppylib::messaging::PeerSetState> {
    emulate_startup_services(messenger, core_node_name, node_name, instance_id).await;
    emulate_cooperative_shutdown(
        messenger,
        core_node_name,
        node_name,
        instance_id,
        pidfile.to_path_buf(),
    )
    .await;

    serve_peer_update(
        messenger,
        core_node_name,
        node_name,
        instance_id,
        link_id,
        cardinality,
    )
    .await
}

/// The channels a node's processor hands a slot-update service, one per
/// declared slot.
pub(crate) type SlotChannels<S> =
    Arc<std::collections::BTreeMap<String, peppylib::services::slot_update::SlotChannel<S>>>;

/// The watches that read those channels, keyed by the slot's link id.
pub(crate) type SlotWatches<S> =
    std::collections::BTreeMap<String, tokio::sync::watch::Receiver<S>>;

/// Serves `peer_update` for one pairing slot of the given cardinality and
/// hands back the watch that reads what the daemon delivers to it.
pub(crate) async fn serve_peer_update(
    messenger: &MessengerHandle,
    core_node_name: &str,
    node_name: &str,
    instance_id: &str,
    link_id: &str,
    cardinality: config::node::Cardinality,
) -> tokio::sync::watch::Receiver<peppylib::messaging::PeerSetState> {
    let (slots, rx) = pairing_slot_channel(link_id, cardinality);
    peppylib::services::peer_update::listen_for_peer_update(
        messenger,
        core_node_name,
        instance_id,
        test_node_target(node_name),
        slots,
    )
    .await
    .expect("peer_update service should start");
    rx
}

/// One pairing slot's channel, declared `cardinality` as a node's processor
/// seeds it from the manifest, and the watch that reads it.
pub(crate) fn pairing_slot_channel(
    link_id: &str,
    cardinality: config::node::Cardinality,
) -> (
    SlotChannels<peppylib::messaging::PeerSetState>,
    tokio::sync::watch::Receiver<peppylib::messaging::PeerSetState>,
) {
    let (tx, rx) = tokio::sync::watch::channel(peppylib::messaging::PeerSetState::empty());
    let slots = Arc::new(std::collections::BTreeMap::from([(
        link_id.to_string(),
        peppylib::services::slot_update::SlotChannel::new(cardinality, tx),
    )]));
    (slots, rx)
}

/// One `zero_or_more` observer slot channel per link id, as a node's
/// processor seeds them, and the watches that read them, keyed by link id.
pub(crate) fn observer_slot_channels(
    link_ids: &[&str],
) -> (
    SlotChannels<peppylib::messaging::ObservationState>,
    SlotWatches<peppylib::messaging::ObservationState>,
) {
    let mut senders = std::collections::BTreeMap::new();
    let mut receivers = std::collections::BTreeMap::new();
    for link_id in link_ids {
        let (tx, rx) =
            tokio::sync::watch::channel(peppylib::messaging::ObservationState::unregistered());
        senders.insert(
            link_id.to_string(),
            peppylib::services::slot_update::SlotChannel::new(
                config::node::Cardinality::ZeroOrMore,
                tx,
            ),
        );
        receivers.insert(link_id.to_string(), rx);
    }
    (Arc::new(senders), receivers)
}

/// A minimal two-role pairing document, shared by the pairing e2e tests
/// (`node_pair`, `node_observe`, `repo_refresh`, `node_sync`).
pub(crate) const ARM_LINK_PAIRING: &str = r#"{
    peppy_schema: "pairing/v1",
    manifest: { name: "arm_link", tag: "v1", description: ["A test pairing."] },
    roles: ["controller", "arm"],
    topics: [
        {
            emitted_by: "controller",
            name: "joint_commands",
            description: "A test topic.",
            qos_profile: "reliable",
            message_format: { target_positions: { $type: "array", $items: "f64", $length: 3 } }
        },
        {
            emitted_by: "arm",
            name: "joint_states",
            description: "A test topic.",
            qos_profile: "sensor_data",
            message_format: { positions: { $type: "array", $items: "f64", $length: 3 } }
        }
    ]
}"#;

/// Publishes `root`'s `peppy_repository.json5`, which is what a repository
/// offers a daemon. Call it once the repository holds every item the test
/// expects refresh to find.
pub(crate) fn publish_repo_index(root: &std::path::Path) {
    core_node::publish_repository_index(root)
        .expect("a well-formed test repository can be published");
}

/// Seeds the daemon's `repositories.json5` with one fs repo containing the
/// `arm_link` pairing doc and refreshes, so the doc lands in the daemon's
/// pairing cache.
pub(crate) fn seed_pairing_repo(
    serve: &ServeCommandEmulation,
    ctx: &Arc<AppContext>,
    repo_dir: &std::path::Path,
) {
    std::fs::write(repo_dir.join("arm_link.json5"), ARM_LINK_PAIRING).expect("write pairing doc");
    seed_docs_repo(serve, ctx, repo_dir);
}

/// `repo add SOURCE [--ref REF]` at the default priority and id.
pub(crate) fn add_repo(
    ctx: &Arc<AppContext>,
    source: &str,
    git_ref: Option<&str>,
) -> peppy::error::Result<()> {
    use peppy::commands::Command;
    peppy::commands::repo::RepoCommand {
        command: peppy::commands::repo::RepoCommands::Add {
            source: source.to_string(),
            git_ref: git_ref
                .map(|name| core_node_api::encoding::GitRepoRef::Named(name.to_string())),
            top: false,
            id: None,
        },
    }
    .execute(ctx)
}

/// Points the emulated daemon at `repo_dirs` as its fs repositories, with ids
/// from 1 in the given order: the `repositories.json5` that `repo refresh`
/// reads.
pub(crate) fn write_fs_repositories(serve: &ServeCommandEmulation, repo_dirs: &[&std::path::Path]) {
    let conf_dir = daemon_config::consts::PeppyDirs::new(serve.temp_dir()).conf_dir();
    std::fs::create_dir_all(&conf_dir).expect("create conf dir");
    let entries: Vec<serde_json::Value> = repo_dirs
        .iter()
        .zip(1..)
        .map(|(repo_dir, id)| {
            serde_json::json!({ "id": id, "type": "fs", "path": repo_dir.to_string_lossy() })
        })
        .collect();
    let repos_content = serde_json::to_string_pretty(&entries).expect("serialize repos");
    std::fs::write(conf_dir.join("repositories.json5"), repos_content).expect("write repos");
}

/// The general form of [`seed_pairing_repo`]: publishes whatever documents
/// the caller already wrote into `repo_dir`, points the daemon at it as its
/// single fs repo, and refreshes so every doc lands in the daemon's caches.
pub(crate) fn seed_docs_repo(
    serve: &ServeCommandEmulation,
    ctx: &Arc<AppContext>,
    repo_dir: &std::path::Path,
) {
    use peppy::commands::Command;
    publish_repo_index(repo_dir);
    write_fs_repositories(serve, &[repo_dir]);

    peppy::commands::repo::RepoCommand {
        command: peppy::commands::repo::RepoCommands::Refresh { strict: false },
    }
    .execute(ctx)
    .expect("repo refresh should discover the seeded documents");
}

/// A CLI context rooted at `root_dir` and wired to the emulated daemon: its
/// messenger and its state file.
pub(crate) fn serve_app_context(
    serve: &ServeCommandEmulation,
    root_dir: impl AsRef<std::path::Path>,
) -> Arc<AppContext> {
    Arc::new(
        AppContext::with_messenger(root_dir, serve.messenger())
            .with_daemon_state_file(serve.daemon_state_path()),
    )
}

pub(crate) fn setup() -> (
    tokio::runtime::Runtime,
    ServeCommandEmulation,
    Arc<AppContext>,
    tempfile::TempDir,
) {
    let rt = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");
    let serve = rt
        .block_on(ServeCommandEmulation::with_mock())
        .expect("failed to create serve emulation");
    let work_dir = tempfile::tempdir().expect("failed to create temp work dir");
    let ctx = serve_app_context(&serve, work_dir.path());
    (rt, serve, ctx, work_dir)
}

/// The budgets these tests launch and build under: idle windows generous
/// enough that a slow machine never trips one, and a deadline where the test
/// wants the whole command bounded.
pub(crate) fn timeouts(max_timeout_secs: Option<u64>) -> StackTimeouts {
    StackTimeouts {
        node_add_idle_timeout_secs: 60,
        node_build_idle_timeout_secs: 60,
        node_run_idle_timeout_secs: 60,
        max_timeout_secs,
    }
}

/// What a `stack launch` or `stack build` of `launcher_config_path` takes
/// here: one machine, the options the launcher defaults to, and a cached
/// build wherever one fits.
pub(crate) fn launcher_args(
    launcher_config_path: std::path::PathBuf,
    max_timeout_secs: Option<u64>,
) -> LauncherArgs {
    LauncherArgs {
        launcher_config_path,
        placement: Default::default(),
        with: Default::default(),
        joins: Default::default(),
        timeouts: timeouts(max_timeout_secs),
        rebuild: false,
        no_prebuild: false,
    }
}
