//! Tests focused on the `NodeStage` lifecycle transitions managed by
//! `NodeEntity`.

use parking_lot::RwLock;
use std::assert_matches;
use std::path::PathBuf;
use std::sync::Arc;

use config::runtime::Name;
use daemon_config::peppy_config::PackagesBaseUrl;
use httpmock::Method::HEAD;
use httpmock::MockServer;
use log_export::{LogExporter, LogKind};
use node_stack::{
    ActionLog, Announcer, Artifact, BuildContext, CACHED_BUILD_REUSE_PREFIX, EntityHandle,
    FORKS_A_TERM_IGNORER, InstanceState, NodeEntity, NodeStack, NodeStackError, NodeStage,
    WorkingDirGuard,
};
use tokio_util::sync::CancellationToken;

use crate::helpers::config_common::core_node_config;
use crate::helpers::graph_query;
use crate::helpers::real_lifecycle;

fn sensor_config() -> config::node::NodeConfig {
    json5::from_str::<config::node::NodeConfig>(
        r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "sensor",
                tag: "v1",
                description: ["A test node."],
            },
            interfaces: {
                topics: {
                    emits: [
                        { name: "data_stream", description: "A test topic.", qos_profile: "sensor_data" }
                    ]
                }
            },
            execution: {
                language: "rust",
                run_cmd: ["sensor"]
            }
        }"#,
    )
    .expect("valid sensor config")
}

#[test]
fn push_config_creates_entity_in_added_stage() {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let config_path = PathBuf::from("/tmp/sensor/peppy.json5");

    stack
        .push_config(sensor_config(), Vec::new(), false, &config_path)
        .expect("push_config should succeed");

    let handle = stack.find("sensor", "v1").expect("entity should exist");
    let guard = handle.read();

    if let NodeStage::Added { config_path: cp } = guard.stage() {
        assert_eq!(cp, &config_path);
    } else {
        panic!("expected Added stage, got {:?}", guard.stage());
    }
    assert_eq!(guard.config_path(), config_path.as_path());
    assert!(guard.artifact_path().is_none());
    assert!(guard.instances().is_empty());
}

#[tokio::test]
async fn ready_with_running_instance_round_trip() {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let harness = real_lifecycle::lifecycle_harness();
    let config_path = harness.peppy_root.path().join("sensor.json5");

    let handle = real_lifecycle::build_ready(&stack, &harness, sensor_config(), &config_path).await;
    let _guard = real_lifecycle::spawn_running_instance(
        Arc::clone(&handle),
        &harness,
        Name::new("inst-1").unwrap(),
    )
    .await;

    let guard = handle.read();
    match guard.stage() {
        NodeStage::Ready {
            config_path: cp,
            artifact: sp,
            instances,
        } => {
            assert_eq!(cp, &config_path);
            assert!(sp.path().is_file(), "archive should exist on disk");
            assert_eq!(instances.len(), 1);
            assert_eq!(instances[0].instance_id().as_str(), "inst-1");
            assert!(instances[0].pid().is_some());
            assert_eq!(instances[0].state(), InstanceState::Running);
        }
        other => panic!("expected Ready, got {other:?}"),
    }
}

#[tokio::test]
async fn stop_instance_removes_last_instance_keeps_ready() {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let harness = real_lifecycle::lifecycle_harness();
    let config_path = harness.peppy_root.path().join("sensor.json5");

    let handle = real_lifecycle::build_ready(&stack, &harness, sensor_config(), &config_path).await;
    let instance_id = Name::new("only-inst").unwrap();
    let _running =
        real_lifecycle::spawn_running_instance(Arc::clone(&handle), &harness, instance_id.clone())
            .await;

    // Remove the only instance: entity stays in Ready with an empty list.
    let removed = handle.write().stop_instance(&instance_id).is_some();
    assert!(removed, "stop_instance should report success");

    let guard = handle.read();
    match guard.stage() {
        NodeStage::Ready {
            config_path: cp,
            artifact: sp,
            instances,
        } => {
            assert_eq!(cp, &config_path);
            assert!(sp.path().is_file(), "archive should exist on disk");
            assert!(
                instances.is_empty(),
                "instances list should be empty after removing the only instance"
            );
        }
        other => panic!("expected Ready, got {other:?}"),
    }
    assert!(guard.artifact_path().is_some());
    assert!(guard.instances().is_empty());
}

/// The stack reports the incarnation of the process an instance id runs,
/// none once the instance is stopped, and a newer one for the next instance
/// started under the same id.
#[tokio::test]
async fn live_incarnation_follows_the_process_under_an_id() {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let harness = real_lifecycle::lifecycle_harness();
    let config_path = harness.peppy_root.path().join("sensor.json5");

    let handle = real_lifecycle::build_ready(&stack, &harness, sensor_config(), &config_path).await;
    let instance_id = Name::new("reused-inst").unwrap();
    assert_eq!(
        stack.live_incarnation("reused-inst"),
        None,
        "nothing runs yet"
    );

    let (child, started_ctx) =
        NodeEntity::prepare_and_spawn(&handle, harness.start_context(&instance_id))
            .await
            .expect("the entity is Ready");
    let first_run = real_lifecycle::RunningInstanceGuard {
        handle: Arc::clone(&handle),
        instance_id: instance_id.clone(),
        pid: child.id().expect("a spawned child has a pid"),
    };
    let first = stack
        .live_incarnation("reused-inst")
        .expect("a forked start is live");
    NodeEntity::commit_started(
        &handle,
        child,
        started_ctx,
        instance_id.clone(),
        Vec::new(),
        std::time::Instant::now(),
    )
    .await
    .expect("the start commits");
    assert_eq!(
        stack.live_incarnation("reused-inst"),
        Some(first),
        "the commit to Running keeps the process's incarnation"
    );
    assert!(handle.write().stop_instance(&instance_id).is_some());
    drop(first_run);
    assert_eq!(
        stack.live_incarnation("reused-inst"),
        None,
        "a stopped instance is not live"
    );

    let _second_run =
        real_lifecycle::spawn_running_instance(Arc::clone(&handle), &harness, instance_id).await;
    let second = stack
        .live_incarnation("reused-inst")
        .expect("the re-run is live");
    assert!(second > first, "the re-run's process is newer");
    assert_eq!(stack.live_incarnation("other-inst"), None);
}

#[tokio::test]
async fn stop_instance_keeps_other_instances_when_one_removed() {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let harness = real_lifecycle::lifecycle_harness();
    let config_path = harness.peppy_root.path().join("sensor.json5");

    let handle = real_lifecycle::build_ready(&stack, &harness, sensor_config(), &config_path).await;

    let id_a = Name::new("inst-a").unwrap();
    let id_b = Name::new("inst-b").unwrap();
    let _a =
        real_lifecycle::spawn_running_instance(Arc::clone(&handle), &harness, id_a.clone()).await;
    let _b =
        real_lifecycle::spawn_running_instance(Arc::clone(&handle), &harness, id_b.clone()).await;

    let removed = handle.write().stop_instance(&id_a).is_some();
    assert!(removed);

    let guard = handle.read();
    match guard.stage() {
        NodeStage::Ready { instances, .. } => {
            assert_eq!(instances.len(), 1);
            assert_eq!(instances[0].instance_id(), &id_b);
        }
        other => panic!("expected Ready with one instance, got {other:?}"),
    }
}

#[tokio::test]
async fn stop_instance_returns_none_when_instance_not_tracked() {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let harness = real_lifecycle::lifecycle_harness();
    let config_path = harness.peppy_root.path().join("sensor.json5");
    let handle = real_lifecycle::build_ready(&stack, &harness, sensor_config(), &config_path).await;
    let _only = real_lifecycle::spawn_running_instance(
        Arc::clone(&handle),
        &harness,
        Name::new("only").unwrap(),
    )
    .await;

    let removed = handle
        .write()
        .stop_instance(&Name::new("nonexistent").unwrap())
        .is_some();
    assert!(!removed);
}

#[tokio::test]
async fn stop_instance_skips_starting_instances() {
    // stop_instance only acts on Running instances. A Starting instance is
    // an in-flight prepare_and_spawn that hasn't been committed yet; it
    // can't be stopped via the messenger because it hasn't subscribed.
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let harness = real_lifecycle::lifecycle_harness();
    let config_path = harness.peppy_root.path().join("sensor.json5");
    let handle = real_lifecycle::build_ready(&stack, &harness, sensor_config(), &config_path).await;

    // Drive prepare_and_spawn to produce a Starting instance, but do NOT
    // commit_started; the instance stays in Starting.
    let id = Name::new("starting-inst").unwrap();
    let (mut child, _started_ctx) =
        NodeEntity::prepare_and_spawn(&handle, harness.start_context(&id))
            .await
            .expect("prepare_and_spawn should succeed");

    let removed = handle.write().stop_instance(&id).is_some();
    assert!(
        !removed,
        "stop_instance must not remove a Starting instance"
    );
    // The Starting instance is still in the list.
    {
        let guard = handle.read();
        assert_eq!(guard.instances().len(), 1);
        assert_eq!(guard.instances()[0].state(), InstanceState::Starting);
    }

    // Cleanup: kill the still-starting child.
    let _ = child.kill().await;
}

#[tokio::test]
async fn push_config_resets_existing_entity_to_added() {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let harness = real_lifecycle::lifecycle_harness();
    let config_path_v1 = harness.peppy_root.path().join("sensor_v1.json5");
    let config_path_v2 = harness.peppy_root.path().join("sensor_v2.json5");

    // Initial push + real build.
    let handle =
        real_lifecycle::build_ready(&stack, &harness, sensor_config(), &config_path_v1).await;

    assert!(handle.read().artifact_path().is_some());

    // Re-push with the same config but a different config_path. The entity
    // should be reset to Added with the new config_path; artifact_path is gone.
    stack
        .push_config(sensor_config(), Vec::new(), false, &config_path_v2)
        .expect("second push_config should succeed");

    let handle_after = stack.find("sensor", "v1").expect("entity should exist");
    let guard = handle_after.read();
    match guard.stage() {
        NodeStage::Added { config_path: cp } => {
            assert_eq!(cp, &config_path_v2);
        }
        other => panic!("expected Added after re-push, got {other:?}"),
    }
    assert!(guard.artifact_path().is_none());
    assert!(guard.instances().is_empty());
}

#[test]
fn push_config_rewires_when_dependency_keys_change_with_unchanged_interfaces() {
    // Re-pushing a config that keeps the same interfaces but depends on
    // another producer rewires the dependencies: an unchanged interface set
    // does not mean an unchanged graph.
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));

    let producer_a: config::node::NodeConfig = json5::from_str(
        r#"{
            peppy_schema: "node/v1",
            manifest: { name: "producer_a", tag: "v1", description: ["A test node."] },
            interfaces: { services: { exposes: [ { name: "reset_sensor", description: "A test service." } ] } },
            execution: { language: "rust", run_cmd: ["producer_a"] }
        }"#,
    )
    .expect("valid producer_a config");

    let producer_b: config::node::NodeConfig = json5::from_str(
        r#"{
            peppy_schema: "node/v1",
            manifest: { name: "producer_b", tag: "v1", description: ["A test node."] },
            interfaces: { services: { exposes: [ { name: "reset_sensor", description: "A test service." } ] } },
            execution: { language: "rust", run_cmd: ["producer_b"] }
        }"#,
    )
    .expect("valid producer_b config");

    let consumer_pointing_at = |producer_name: &str| -> config::node::NodeConfig {
        let link_id = format!("p_{producer_name}");
        json5::from_str(
            &r#"{
                peppy_schema: "node/v1",
                manifest: {
                    name: "consumer",
                    tag: "v1",
                    description: ["A test node."],
                    depends_on: {
                        nodes: [
                            { name: "PRODUCER", tag: "v1", link_id: "LINK_ID" }
                        ]
                    },
                },
                interfaces: {
                    services: {
                        consumes: [
                            { link_id: "LINK_ID", name: "reset_sensor" }
                        ]
                    }
                },
                execution: { language: "rust", run_cmd: ["consumer"] }
            }"#
            .replace("PRODUCER", producer_name)
            .replace("LINK_ID", &link_id),
        )
        .expect("valid consumer config")
    };

    stack
        .push_config(
            producer_a,
            Vec::new(),
            false,
            PathBuf::from("/tmp/producer_a.json5"),
        )
        .expect("push producer_a");
    stack
        .push_config(
            producer_b,
            Vec::new(),
            false,
            PathBuf::from("/tmp/producer_b.json5"),
        )
        .expect("push producer_b");
    stack
        .push_config(
            consumer_pointing_at("producer_a"),
            Vec::new(),
            false,
            PathBuf::from("/tmp/consumer_v1.json5"),
        )
        .expect("first consumer push");

    // Initially the consumer depends on producer_a.
    let deps_a = graph_query::dependency_names(&stack, "consumer", "v1");
    assert_eq!(deps_a, vec!["producer_a".to_string()]);

    // Re-push the consumer with the same interfaces, but pointed at
    // producer_b. The drift of its dependency keys triggers the rewire.
    stack
        .push_config(
            consumer_pointing_at("producer_b"),
            Vec::new(),
            false,
            PathBuf::from("/tmp/consumer_v2.json5"),
        )
        .expect("second consumer push");

    let deps_b = graph_query::dependency_names(&stack, "consumer", "v1");
    assert_eq!(
        deps_b,
        vec!["producer_b".to_string()],
        "consumer must be rewired to producer_b after dependency-spec drift"
    );
}

#[tokio::test]
async fn push_config_rejects_replacement_with_live_instances() {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let harness = real_lifecycle::lifecycle_harness();
    let config_path_v1 = harness.peppy_root.path().join("sensor_v1.json5");
    let config_path_v2 = harness.peppy_root.path().join("sensor_v2.json5");

    let handle =
        real_lifecycle::build_ready(&stack, &harness, sensor_config(), &config_path_v1).await;
    let _running = real_lifecycle::spawn_running_instance(
        Arc::clone(&handle),
        &harness,
        Name::new("inst-1").unwrap(),
    )
    .await;

    let err = stack
        .push_config(sensor_config(), Vec::new(), false, &config_path_v2)
        .expect_err("re-push should be rejected when live instances exist");
    match err {
        NodeStackError::CannotOverwriteNodeWithLiveInstances {
            node_name,
            node_tag,
        } => {
            assert_eq!(node_name, "sensor");
            assert_eq!(node_tag, "v1");
        }
        other => panic!("expected CannotOverwriteNodeWithLiveInstances, got {other:?}"),
    }
}

#[tokio::test]
async fn concurrent_builds_are_rejected_immediately() {
    // Process node (no container): `NodeEntity::build` runs the pure-Rust
    // archive path, no apptainer required.
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let config_path = PathBuf::from("/tmp/sensor/peppy.json5");

    // Isolated peppy_dirs root for this test.
    let peppy_root = tempfile::tempdir().expect("tempdir peppy_root");
    let peppy_dirs = daemon_config::consts::PeppyDirs::new(peppy_root.path().to_path_buf());

    // The winning build blocks in Phase 2 on a build_cmd that waits for this
    // proceed file, holding the entity in `Building` until the test explicitly
    // unblocks it. That makes the second build's rejection deterministic
    // (always observed from `Building`), with no wall-clock sleep or timeout.
    let proceed_file = peppy_root.path().join("proceed");
    let blocking_cmd = format!(
        "while [ ! -f '{}' ]; do sleep 0.02; done; exit 0",
        proceed_file.display()
    );
    stack
        .push_config(
            sensor_config_with_build_cmd(&blocking_cmd),
            Vec::new(),
            false,
            &config_path,
        )
        .expect("push_config should succeed");

    let handle = stack.find("sensor", "v1").expect("entity should exist");

    // Working directory with some content to archive.
    let working_dir = tempfile::tempdir().expect("tempdir working_dir");
    std::fs::write(working_dir.path().join("hello.txt"), b"hi").unwrap();

    let log = ActionLog::create(
        peppy_root.path(),
        "build.log",
        LogKind::Build,
        LogExporter::disabled(),
    )
    .expect("create log");
    let (feedback_tx, _feedback_rx) =
        tokio::sync::mpsc::unbounded_channel::<node_stack::build_io::FeedbackLine>();

    // Winner: the build that will sit in `Building` until we touch the proceed
    // file. Spawned so it runs concurrently with the loser below.
    let winner = {
        let handle = Arc::clone(&handle);
        let working_dir = working_dir.path().to_path_buf();
        let peppy_dirs = peppy_dirs.clone();
        let feedback_tx = feedback_tx.clone();
        let log = log.clone();
        tokio::spawn(async move {
            NodeEntity::build(
                &handle,
                BuildContext {
                    working_dir: &working_dir,
                    peppy_dirs: &peppy_dirs,
                    announcer: Announcer::new(log, feedback_tx),
                    env_vars: &[],
                    cancel_token: CancellationToken::new(),
                    rebuild: false,
                    pypi_mirror: None,
                },
            )
            .await
        })
    };

    // Deterministically wait until the winner has entered `Building`.
    real_lifecycle::wait_for_building(&handle).await;

    // Loser: a build attempted while the entity is `Building` must be rejected
    // immediately with `InvalidStageTransition` and no queueing. The winner is
    // provably still in `Building` (blocked on the proceed file), so the
    // rejection is deterministically `Building -> Ready`.
    let loser = NodeEntity::build(
        &handle,
        BuildContext {
            working_dir: working_dir.path(),
            peppy_dirs: &peppy_dirs,
            announcer: Announcer::new(log.clone(), feedback_tx.clone()),
            env_vars: &[],
            cancel_token: CancellationToken::new(),
            rebuild: false,
            pypi_mirror: None,
        },
    )
    .await;
    match loser {
        Err(NodeStackError::InvalidStageTransition { from, to, .. }) => {
            assert_eq!(from, "Building");
            assert_eq!(to, "Ready");
        }
        other => panic!("a concurrent build should be rejected from Building, got {other:?}"),
    }

    // Unblock the winner and let it finish.
    std::fs::write(&proceed_file, b"").expect("touch proceed file");
    let winner_result = winner.await.expect("winner task panicked");
    assert!(
        winner_result.is_ok(),
        "the in-flight build should succeed: {winner_result:?}"
    );

    // Entity ended up in Ready, with the archive present exactly once.
    assert_matches!(handle.read().stage(), NodeStage::Ready { .. });
    let archive = winner_result.expect("checked above");
    assert_keyed_artifact_path(&archive, &peppy_dirs);
    assert!(archive.is_file(), "expected archive at {archive:?}");
}

// ===========================================================================
// Build with build_cmd: Added → Building → Ready (a failure leaves the entity in Building)
// ===========================================================================

/// Returns a Rust sensor config whose `execution.build_cmd` runs the given
/// shell snippet.
fn sensor_config_with_build_cmd(build_cmd_shell: &str) -> config::node::NodeConfig {
    sensor_config_in_language("rust", build_cmd_shell)
}

/// Returns a sensor config in `language` whose `execution.build_cmd` runs
/// the given shell snippet.
///
/// Builds the config programmatically (rather than format!-ing JSON) so the
/// shell snippet can contain quotes, backslashes, and braces without breaking
/// the JSON5 parser.
fn sensor_config_in_language(language: &str, build_cmd_shell: &str) -> config::node::NodeConfig {
    // Embed the snippet via serde_json so any special characters are escaped
    // correctly into a JSON string literal.
    let escaped_snippet =
        json5::to_string(&build_cmd_shell.to_string()).expect("snippet should be JSON-encodable");
    let json = format!(
        r#"{{
            peppy_schema: "node/v1",
            manifest: {{
                name: "sensor",
                tag: "v1",
                description: ["A test node."],
            }},
            interfaces: {{
                topics: {{
                    emits: [
                        {{ name: "data_stream", description: "A test topic.", qos_profile: "sensor_data" }}
                    ]
                }}
            }},
            execution: {{
                language: "{language}",
                build_cmd: ["sh", "-c", {escaped_snippet}],
                run_cmd: ["sensor"]
            }}
        }}"#
    );
    json5::from_str::<config::node::NodeConfig>(&json).expect("valid sensor+build_cmd config")
}

/// Helper that constructs the `BuildContext` fields shared across tests.
struct BuildHarness {
    working_dir: tempfile::TempDir,
    /// Owns the directory that `peppy_dirs` points into, so the directory
    /// lives as long as the harness.
    _peppy_root: tempfile::TempDir,
    peppy_dirs: daemon_config::consts::PeppyDirs,
    log: ActionLog,
    feedback_tx: tokio::sync::mpsc::UnboundedSender<node_stack::build_io::FeedbackLine>,
    feedback_rx: tokio::sync::mpsc::UnboundedReceiver<node_stack::build_io::FeedbackLine>,
}

impl BuildHarness {
    /// Every feedback line emitted since the previous drain.
    fn drain_feedback(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        while let Ok(line) = self.feedback_rx.try_recv() {
            lines.push(line.line);
        }
        lines
    }

    /// Entries of the storage directory holding `sensor:v1`'s artifacts.
    fn sensor_artifacts(&self) -> Vec<PathBuf> {
        let mut entries: Vec<PathBuf> =
            std::fs::read_dir(self.peppy_dirs.built_node_dir("sensor", "v1"))
                .expect("built node dir should exist")
                .map(|entry| entry.expect("dir entry").path())
                .collect();
        entries.sort();
        entries
    }
}

fn build_harness() -> BuildHarness {
    let working_dir = tempfile::tempdir().expect("tempdir working_dir");
    let peppy_root = tempfile::tempdir().expect("tempdir peppy_root");
    let peppy_dirs = daemon_config::consts::PeppyDirs::new(peppy_root.path().to_path_buf());
    let log = ActionLog::create(
        peppy_root.path(),
        "build.log",
        LogKind::Build,
        LogExporter::disabled(),
    )
    .expect("create log");
    let (feedback_tx, feedback_rx) =
        tokio::sync::mpsc::unbounded_channel::<node_stack::build_io::FeedbackLine>();
    BuildHarness {
        working_dir,
        _peppy_root: peppy_root,
        peppy_dirs,
        log,
        feedback_tx,
        feedback_rx,
    }
}

/// A `build_cmd` that appends one line to `counter`. The counter lives
/// outside the working dir, so running it never changes the staged tree's
/// fingerprint.
fn counting_build_cmd(counter: &std::path::Path) -> String {
    format!("echo built >> '{}'", counter.display())
}

fn build_count(counter: &std::path::Path) -> usize {
    std::fs::read_to_string(counter).map_or(0, |contents| contents.lines().count())
}

/// Pushes a fresh `sensor:v1` entity with `build_cmd_shell` into a new stack
/// and drives the real `NodeEntity::build` over the harness's working dir,
/// returning the published artifact.
async fn build_sensor(h: &BuildHarness, build_cmd_shell: &str, rebuild: bool) -> PathBuf {
    build_sensor_from(
        h,
        sensor_config_with_build_cmd(build_cmd_shell),
        rebuild,
        None,
    )
    .await
}

/// [`build_sensor`] for any `sensor:v1` config, with a PyPI mirror.
async fn build_sensor_from(
    h: &BuildHarness,
    config: config::node::NodeConfig,
    rebuild: bool,
    pypi_mirror: Option<&PackagesBaseUrl>,
) -> PathBuf {
    try_build_sensor_from(h, config, rebuild, pypi_mirror, CancellationToken::new())
        .await
        .expect("build should succeed")
}

/// [`build_sensor_from`] for a build that may fail.
async fn try_build_sensor_from(
    h: &BuildHarness,
    config: config::node::NodeConfig,
    rebuild: bool,
    pypi_mirror: Option<&PackagesBaseUrl>,
    cancel_token: CancellationToken,
) -> Result<PathBuf, NodeStackError> {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let config_path = PathBuf::from("/tmp/sensor/peppy.json5");
    stack
        .push_config(config, Vec::new(), false, &config_path)
        .expect("push_config should succeed");
    let handle = stack.find("sensor", "v1").expect("entity should exist");
    NodeEntity::build(
        &handle,
        BuildContext {
            working_dir: h.working_dir.path(),
            peppy_dirs: &h.peppy_dirs,
            announcer: Announcer::new(h.log.clone(), h.feedback_tx.clone()),
            env_vars: &[],
            cancel_token,
            rebuild,
            pypi_mirror,
        },
    )
    .await
}

/// The text of the file at `path`, relative to the archived tree, in the
/// `.tar.zst` archive of a process build, or `None` when it has no such file.
fn archived_text(archive: &std::path::Path, path: &str) -> Option<String> {
    use std::io::Read;

    let file = std::fs::File::open(archive).expect("open archive");
    let decoder = zstd::stream::read::Decoder::new(file).expect("zstd decoder");
    let mut tar = tar::Archive::new(decoder);
    for entry in tar.entries().expect("tar entries") {
        let mut entry = entry.expect("tar entry");
        let entry_path = entry.path().expect("entry path").into_owned();
        if entry_path.trim_prefix(".") == std::path::Path::new(path) {
            let mut text = String::new();
            entry.read_to_string(&mut text).expect("read archived file");
            return Some(text);
        }
    }
    None
}

fn assert_keyed_artifact_path(
    path: &std::path::Path,
    peppy_dirs: &daemon_config::consts::PeppyDirs,
) {
    assert_eq!(
        path.parent(),
        Some(peppy_dirs.built_node_dir("sensor", "v1").as_path()),
        "the artifact lives in the node identity's directory"
    );
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .expect("file name");
    let stem = file_name
        .strip_suffix(".tar.zst")
        .unwrap_or_else(|| panic!("a process artifact ends in .tar.zst, got {file_name}"));
    assert_eq!(
        stem.len(),
        16,
        "the stem is the 16-hex fingerprint, got {stem}"
    );
    assert!(stem.chars().all(|c| c.is_ascii_hexdigit()), "got {stem}");
}

#[tokio::test]
async fn build_runs_build_cmd_for_process_node() {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let config_path = PathBuf::from("/tmp/sensor/peppy.json5");
    stack
        .push_config(
            sensor_config_with_build_cmd("echo built > marker.txt"),
            Vec::new(),
            false,
            &config_path,
        )
        .expect("push_config should succeed");

    let handle = stack.find("sensor", "v1").expect("entity should exist");
    let h = build_harness();

    let archive = NodeEntity::build(
        &handle,
        BuildContext {
            working_dir: h.working_dir.path(),
            peppy_dirs: &h.peppy_dirs,
            announcer: Announcer::new(h.log.clone(), h.feedback_tx.clone()),
            env_vars: &[],
            cancel_token: CancellationToken::new(),
            rebuild: false,
            pypi_mirror: None,
        },
    )
    .await
    .expect("build should succeed when build_cmd exits 0");

    // The entity is Ready.
    let guard = handle.read();
    assert_matches!(guard.stage(), NodeStage::Ready { .. });
    assert_eq!(guard.artifact_path(), Some(archive.as_path()));
    drop(guard);

    // The archive sits at its keyed slot and contains the marker file
    // produced by build_cmd.
    assert_keyed_artifact_path(&archive, &h.peppy_dirs);
    assert!(archive.is_file(), "expected archive at {archive:?}");

    assert!(
        archived_text(&archive, "marker.txt").is_some(),
        "marker.txt produced by build_cmd should be in archive"
    );
}

#[tokio::test]
async fn a_second_build_of_an_identical_tree_reuses_the_archive_without_running_build_cmd() {
    let mut h = build_harness();
    let control = tempfile::tempdir().expect("control tempdir");
    let counter = control.path().join("builds");
    let build_cmd = counting_build_cmd(&counter);
    std::fs::write(h.working_dir.path().join("hello.txt"), b"hi").expect("stage sources");

    let first = build_sensor(&h, &build_cmd, false).await;
    assert_eq!(build_count(&counter), 1);
    let first_lines = h.drain_feedback();
    assert!(
        !first_lines
            .iter()
            .any(|line| line.starts_with(CACHED_BUILD_REUSE_PREFIX)),
        "a first build has nothing to reuse, got {first_lines:?}"
    );

    let second = build_sensor(&h, &build_cmd, false).await;
    assert_eq!(second, first, "the same tree resolves to the same artifact");
    assert_eq!(build_count(&counter), 1, "build_cmd must not run on a hit");
    assert_eq!(h.sensor_artifacts(), vec![first.clone()]);
    let second_lines = h.drain_feedback();
    assert!(
        second_lines
            .iter()
            .any(|line| line.starts_with(&format!("{CACHED_BUILD_REUSE_PREFIX} sensor:v1"))),
        "the hit is announced on the feedback channel, got {second_lines:?}"
    );
}

#[tokio::test]
async fn a_changed_tree_rebuilds_and_prunes_the_previous_artifact() {
    let h = build_harness();
    let control = tempfile::tempdir().expect("control tempdir");
    let counter = control.path().join("builds");
    let build_cmd = counting_build_cmd(&counter);
    let source = h.working_dir.path().join("hello.txt");
    std::fs::write(&source, b"hi").expect("stage sources");

    let first = build_sensor(&h, &build_cmd, false).await;

    std::fs::write(&source, b"hello").expect("edit sources");
    let second = build_sensor(&h, &build_cmd, false).await;

    assert_ne!(second, first, "a changed tree has a new fingerprint");
    assert_eq!(build_count(&counter), 2);
    assert_eq!(
        h.sensor_artifacts(),
        vec![second],
        "storage keeps one artifact per node identity"
    );
}

#[tokio::test]
async fn rebuild_replaces_a_cached_artifact() {
    let mut h = build_harness();
    let control = tempfile::tempdir().expect("control tempdir");
    let counter = control.path().join("builds");
    let build_cmd = counting_build_cmd(&counter);
    std::fs::write(h.working_dir.path().join("hello.txt"), b"hi").expect("stage sources");

    let first = build_sensor(&h, &build_cmd, false).await;
    h.drain_feedback();

    let rebuilt = build_sensor(&h, &build_cmd, true).await;
    assert_eq!(
        rebuilt, first,
        "an unchanged tree publishes over the same slot"
    );
    assert_eq!(build_count(&counter), 2, "--rebuild runs build_cmd again");
    assert_eq!(h.sensor_artifacts(), vec![first]);
    let lines = h.drain_feedback();
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("Rebuilding sensor:v1")),
        "the bypass is announced, got {lines:?}"
    );
    assert!(
        !lines
            .iter()
            .any(|line| line.starts_with(CACHED_BUILD_REUSE_PREFIX)),
        "a rebuild never reports a reuse, got {lines:?}"
    );
}

#[tokio::test]
async fn a_missing_working_dir_fails_the_build_at_fingerprinting() {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let config_path = PathBuf::from("/tmp/sensor/peppy.json5");
    stack
        .push_config(
            sensor_config_with_build_cmd("true"),
            Vec::new(),
            false,
            &config_path,
        )
        .expect("push_config should succeed");
    let handle = stack.find("sensor", "v1").expect("entity should exist");
    let h = build_harness();

    let err = NodeEntity::build(
        &handle,
        BuildContext {
            working_dir: std::path::Path::new("/nonexistent-peppy-staged-tree"),
            peppy_dirs: &h.peppy_dirs,
            announcer: Announcer::new(h.log.clone(), h.feedback_tx.clone()),
            env_vars: &[],
            cancel_token: CancellationToken::new(),
            rebuild: false,
            pypi_mirror: None,
        },
    )
    .await
    .expect_err("a tree that cannot be read cannot be built");

    match err {
        NodeStackError::BuildFailed { reason, .. } => assert!(
            reason.contains("fingerprint"),
            "the failure names the fingerprinting step, got: {reason}"
        ),
        other => panic!("expected BuildFailed, got {other:?}"),
    }
    assert_matches!(
        handle.read().stage(),
        NodeStage::Building { .. },
        "the failure contract leaves the entity in Building"
    );
}

// ===========================================================================
// Build: the PyPI mirror of Python builds
// ===========================================================================

const PYPI_PACKAGES_BASE: &str = "https://files.pythonhosted.org/packages/";
/// A wheel the test mirror has, with the size the lock records.
const WHEEL_ON_MIRROR: &str = "aa/bb/1f2e/on_mirror-1.0-py3-none-any.whl";
/// A wheel the test mirror does not have.
const WHEEL_NOT_ON_MIRROR: &str = "cc/dd/3a4b/not_on_mirror-1.0-py3-none-any.whl";

/// A lock that pins [`WHEEL_ON_MIRROR`] and [`WHEEL_NOT_ON_MIRROR`] on PyPI.
fn lock_with_two_pypi_wheels() -> String {
    format!(
        r#"version = 1
revision = 3
requires-python = ">=3.12"

[[package]]
name = "not-on-mirror"
version = "1.0"
source = {{ registry = "https://pypi.org/simple" }}
wheels = [
    {{ url = "{PYPI_PACKAGES_BASE}{WHEEL_NOT_ON_MIRROR}", hash = "sha256:11", size = 50, upload-time = "2026-09-16T20:45:19.163Z" }},
]

[[package]]
name = "on-mirror"
version = "1.0"
source = {{ registry = "https://pypi.org/simple" }}
wheels = [
    {{ url = "{PYPI_PACKAGES_BASE}{WHEEL_ON_MIRROR}", hash = "sha256:22", size = 40, upload-time = "2026-09-16T20:45:19.163Z" }},
]
"#
    )
}

/// A loopback PyPI mirror on a mock server that has [`WHEEL_ON_MIRROR`]
/// alone and answers `404` for anything else.
struct TestMirror<'a> {
    base: PackagesBaseUrl,
    mocks: [httpmock::Mock<'a>; 2],
}

impl<'a> TestMirror<'a> {
    async fn serve_on(server: &'a MockServer) -> Self {
        let on_mirror = server
            .mock_async(|when, then| {
                when.method(HEAD)
                    .path(format!("/packages/{WHEEL_ON_MIRROR}"));
                then.status(200).header("content-length", "40");
            })
            .await;
        // Defined last, so it answers only what the mock above does not.
        let anything_else = server
            .mock_async(|when, then| {
                when.any_request();
                then.status(404);
            })
            .await;
        Self {
            base: PackagesBaseUrl::loopback_http_for_tests(&server.url("/packages/")),
            mocks: [on_mirror, anything_else],
        }
    }

    /// Every request the mirror received.
    async fn requests(&self) -> usize {
        let mut requests = 0;
        for mock in &self.mocks {
            requests += mock.calls_async().await;
        }
        requests
    }
}

fn python_sensor_config() -> config::node::NodeConfig {
    sensor_config_in_language("python", "true")
}

#[tokio::test]
async fn a_python_build_with_a_mirror_points_the_files_the_mirror_has_at_it() {
    let mut h = build_harness();
    let lock = lock_with_two_pypi_wheels();
    std::fs::write(h.working_dir.path().join("uv.lock"), &lock).expect("stage the lock");
    let server = MockServer::start_async().await;
    let mirror = TestMirror::serve_on(&server).await;

    let archive = build_sensor_from(&h, python_sensor_config(), false, Some(&mirror.base)).await;

    let mirror_url = format!("{}{WHEEL_ON_MIRROR}", mirror.base.as_str());
    assert_eq!(
        archived_text(&archive, "uv.lock").as_deref(),
        Some(
            lock.replacen(
                &format!("{PYPI_PACKAGES_BASE}{WHEEL_ON_MIRROR}"),
                &mirror_url,
                1
            )
            .as_str()
        ),
        "the file the mirror has points at it, and the other one stays on PyPI"
    );
    assert_eq!(mirror.requests().await, 2, "one HEAD per locked file");
    let lines = h.drain_feedback();
    let summary = format!(
        "PyPI mirror: {}; uv.lock: 1 of 2 locked files from the mirror, 1 from files.pythonhosted.org",
        mirror.base.host()
    );
    assert!(lines.contains(&summary), "{lines:?}");
}

#[tokio::test]
async fn the_artifact_of_a_mirrored_build_is_keyed_by_the_tree_before_the_rewrite() {
    let without_mirror = build_harness();
    let with_mirror = build_harness();
    for h in [&without_mirror, &with_mirror] {
        std::fs::write(
            h.working_dir.path().join("uv.lock"),
            lock_with_two_pypi_wheels(),
        )
        .expect("stage the lock");
    }
    let server = MockServer::start_async().await;
    let mirror = TestMirror::serve_on(&server).await;

    let plain = build_sensor_from(&without_mirror, python_sensor_config(), false, None).await;
    let mirrored = build_sensor_from(
        &with_mirror,
        python_sensor_config(),
        false,
        Some(&mirror.base),
    )
    .await;

    assert_ne!(
        archived_text(&mirrored, "uv.lock"),
        archived_text(&plain, "uv.lock"),
        "the mirrored build rewrote its staged lock"
    );
    assert_eq!(
        mirrored.file_name(),
        plain.file_name(),
        "both artifacts are named after the fingerprint of the same staged tree"
    );
}

/// A failed build puts the original lock back in the staged tree, which a
/// cancelled build hands to the next build of the node.
#[tokio::test]
async fn a_python_build_that_fails_puts_the_staged_lock_back() {
    let h = build_harness();
    let lock = lock_with_two_pypi_wheels();
    let staged_lock = h.working_dir.path().join("uv.lock");
    std::fs::write(&staged_lock, &lock).expect("stage the lock");
    let server = MockServer::start_async().await;
    let mirror = TestMirror::serve_on(&server).await;
    let control = tempfile::tempdir().expect("control tempdir");
    let seen_by_build = control.path().join("seen.lock");
    let config = sensor_config_in_language(
        "python",
        &format!("cp uv.lock '{}'; exit 1", seen_by_build.display()),
    );

    let error = try_build_sensor_from(
        &h,
        config,
        false,
        Some(&mirror.base),
        CancellationToken::new(),
    )
    .await
    .expect_err("build_cmd exits 1");

    assert_matches!(error, NodeStackError::BuildFailed { .. }, "{error:?}");
    let mirror_url = format!("{}{WHEEL_ON_MIRROR}", mirror.base.as_str());
    assert!(
        std::fs::read_to_string(&seen_by_build)
            .expect("build_cmd copied the lock it saw")
            .contains(&mirror_url),
        "the build step saw the rewritten lock"
    );
    assert_eq!(std::fs::read_to_string(&staged_lock).unwrap(), lock);
}

/// A publish that fails after the build step puts the original lock back
/// too.
#[tokio::test]
async fn a_python_build_whose_publish_fails_puts_the_staged_lock_back() {
    let h = build_harness();
    let lock = lock_with_two_pypi_wheels();
    let staged_lock = h.working_dir.path().join("uv.lock");
    std::fs::write(&staged_lock, &lock).expect("stage the lock");
    // A file where the storage directory of the node goes fails the publish.
    let storage = h.peppy_dirs.built_node_dir("sensor", "v1");
    std::fs::create_dir_all(storage.parent().expect("storage has a parent"))
        .expect("create the storage root");
    std::fs::write(&storage, b"not a directory").expect("block the storage dir");
    let server = MockServer::start_async().await;
    let mirror = TestMirror::serve_on(&server).await;

    let error = try_build_sensor_from(
        &h,
        python_sensor_config(),
        false,
        Some(&mirror.base),
        CancellationToken::new(),
    )
    .await
    .expect_err("the publish fails");

    match error {
        NodeStackError::BuildFailed { reason, .. } => assert!(
            reason.contains("failed to archive node directory"),
            "{reason}"
        ),
        other => panic!("expected BuildFailed, got {other:?}"),
    }
    assert_eq!(mirror.requests().await, 2, "the mirror step ran");
    assert_eq!(std::fs::read_to_string(&staged_lock).unwrap(), lock);
}

/// A build cancelled while the mirror check waits on a mirror that does
/// not answer stops before its build step: `build_cmd` never runs.
#[tokio::test]
async fn a_build_cancelled_during_the_mirror_check_never_starts_its_build() {
    let h = build_harness();
    let lock = lock_with_two_pypi_wheels();
    std::fs::write(h.working_dir.path().join("uv.lock"), &lock).expect("stage the lock");
    // Accepts each connection and never answers on it.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the silent mirror");
    let port = listener.local_addr().expect("silent mirror address").port();
    tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((connection, _)) = listener.accept().await {
            open.push(connection);
        }
    });
    let mirror =
        PackagesBaseUrl::loopback_http_for_tests(&format!("http://127.0.0.1:{port}/packages/"));
    let control = tempfile::tempdir().expect("control tempdir");
    let marker = control.path().join("built");
    let config = sensor_config_in_language("python", &format!("touch '{}'", marker.display()));
    let cancel_token = CancellationToken::new();
    cancel_token.cancel();

    let error = try_build_sensor_from(&h, config, false, Some(&mirror), cancel_token)
        .await
        .expect_err("a cancelled build fails");

    match error {
        NodeStackError::BuildFailed { reason, .. } => {
            assert_eq!(reason, "build cancelled");
        }
        other => panic!("expected BuildFailed, got {other:?}"),
    }
    assert!(!marker.exists(), "build_cmd must not run");
    assert_eq!(
        std::fs::read_to_string(h.working_dir.path().join("uv.lock")).unwrap(),
        lock
    );
}

#[tokio::test]
async fn a_build_that_reuses_an_artifact_asks_the_mirror_nothing() {
    let mut h = build_harness();
    let lock = lock_with_two_pypi_wheels();
    let staged_lock = h.working_dir.path().join("uv.lock");
    std::fs::write(&staged_lock, &lock).expect("stage the lock");
    let server = MockServer::start_async().await;
    let mirror = TestMirror::serve_on(&server).await;
    let first = build_sensor_from(&h, python_sensor_config(), false, None).await;
    h.drain_feedback();

    let reused = build_sensor_from(&h, python_sensor_config(), false, Some(&mirror.base)).await;

    assert_eq!(reused, first);
    assert_eq!(mirror.requests().await, 0);
    assert_eq!(std::fs::read_to_string(&staged_lock).unwrap(), lock);
    let lines = h.drain_feedback();
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with(CACHED_BUILD_REUSE_PREFIX)),
        "{lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line.starts_with("PyPI mirror")),
        "{lines:?}"
    );
}

#[tokio::test]
async fn a_rust_build_and_a_python_build_without_a_mirror_leave_the_lock_alone() {
    let server = MockServer::start_async().await;
    let mirror = TestMirror::serve_on(&server).await;
    let lock = lock_with_two_pypi_wheels();
    for (config, pypi_mirror) in [
        (sensor_config_with_build_cmd("true"), Some(&mirror.base)),
        (python_sensor_config(), None),
    ] {
        let mut h = build_harness();
        std::fs::write(h.working_dir.path().join("uv.lock"), &lock).expect("stage the lock");

        let archive = build_sensor_from(&h, config, false, pypi_mirror).await;

        assert_eq!(
            archived_text(&archive, "uv.lock").as_deref(),
            Some(lock.as_str())
        );
        let lines = h.drain_feedback();
        assert!(
            !lines.iter().any(|line| line.starts_with("PyPI mirror")),
            "{lines:?}"
        );
    }
    assert_eq!(mirror.requests().await, 0);
}

// ===========================================================================
// Start: prepare_and_spawn / commit_started / abort_started
// ===========================================================================

/// Returns a sensor config that uses a long-running shell loop as `run_cmd`.
/// The loop traps SIGTERM so `child.kill()` cleanly terminates it.
fn long_running_sensor_config() -> config::node::NodeConfig {
    json5::from_str::<config::node::NodeConfig>(
        r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "sensor",
                tag: "v1",
                description: ["A test node."],
            },
            interfaces: {
                topics: {
                    emits: [
                        { name: "data_stream", description: "A test topic.", qos_profile: "sensor_data" }
                    ]
                }
            },
            execution: {
                language: "rust",
                run_cmd: ["sh", "-c", "trap 'exit 0' TERM; while true; do sleep 0.1; done"]
            }
        }"#,
    )
    .expect("valid long-running sensor config")
}

/// Pushes a long-running sensor into the stack and drives the real build path
/// to land it in `Ready`
async fn push_built_long_running_sensor(
    stack: &NodeStack,
    harness: &real_lifecycle::LifecycleHarness,
) -> EntityHandle {
    let config_path = harness.peppy_root.path().join("long_running_sensor.json5");
    real_lifecycle::build_ready(stack, harness, long_running_sensor_config(), config_path).await
}

/// Sets up a start-test harness: a `real_lifecycle::LifecycleHarness` plus a
/// pre-baked instance id. The lifecycle harness provides `peppy_dirs`, log,
/// `feedback_tx` + drain task, `publish_enabled`, and `output_sinks()`.
fn start_harness(instance_id_str: &str) -> (Name, real_lifecycle::LifecycleHarness) {
    (
        Name::new(instance_id_str).expect("valid instance id"),
        real_lifecycle::lifecycle_harness(),
    )
}

#[tokio::test]
async fn prepare_and_spawn_rejects_when_not_built() {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    stack
        .push_config(
            sensor_config(),
            Vec::new(),
            false,
            PathBuf::from("/tmp/sensor"),
        )
        .expect("push_config should succeed");
    let handle = stack.find("sensor", "v1").expect("entity should exist");
    let (instance_id, h) = start_harness("test-inst-1");

    let err = NodeEntity::prepare_and_spawn(&handle, h.start_context(&instance_id))
        .await
        .expect_err("prepare_and_spawn should fail on Added entity");

    match err {
        NodeStackError::InvalidStageTransition { from, to, .. } => {
            assert_eq!(from, "Added");
            assert_eq!(to, "spawn instance");
        }
        other => panic!("expected InvalidStageTransition, got {other:?}"),
    }

    // Entity remained in Added.
    let guard = handle.read();
    assert_matches!(guard.stage(), NodeStage::Added { .. });
}

#[tokio::test]
async fn prepare_and_spawn_marks_instance_starting_then_commit_marks_running() {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let (instance_id, h) = start_harness("test-inst-2");
    let handle = push_built_long_running_sensor(&stack, &h).await;

    let (child, started_ctx) =
        NodeEntity::prepare_and_spawn(&handle, h.start_context(&instance_id))
            .await
            .expect("prepare_and_spawn should succeed on Ready entity");

    // Entity is in Ready with the new instance in Starting state.
    {
        let guard = handle.read();
        assert_matches!(
            guard.stage(),
            NodeStage::Ready { .. },
            "entity should remain in Ready during prepare_and_spawn, got {:?}",
            guard.stage()
        );
        let inst = guard
            .instances()
            .iter()
            .find(|i| i.instance_id() == &instance_id)
            .expect("just-registered instance should be present");
        assert_eq!(
            inst.state(),
            InstanceState::Starting,
            "instance should be in Starting state until commit_started runs"
        );
        assert_eq!(
            inst.pid(),
            child.id(),
            "Starting instance must carry the spawned child's pid before \
             commit_started so a daemon teardown during the start window can \
             force-kill it"
        );
    }

    let pid = child.id().expect("child has pid");
    assert!(pid > 0, "spawned child should have a valid pid");

    let mut returned_child = NodeEntity::commit_started(
        &handle,
        child,
        started_ctx,
        instance_id.clone(),
        Vec::new(),
        std::time::Instant::now(),
    )
    .await
    .expect("commit_started should succeed")
    .child;
    assert_eq!(
        returned_child.id(),
        Some(pid),
        "commit_started hands back the same live child it committed"
    );

    // Entity is still in Ready, but the instance is now Running.
    {
        let guard = handle.read();
        match guard.stage() {
            NodeStage::Ready { instances, .. } => {
                assert_eq!(instances.len(), 1);
                assert_eq!(instances[0].instance_id(), &instance_id);
                assert_eq!(instances[0].pid(), Some(pid));
                assert_eq!(instances[0].state(), InstanceState::Running);
            }
            other => panic!("expected Ready, got {other:?}"),
        }
    }

    // Tear down: stop the instance and kill the child using the owned handle so
    // it is reaped, not left as a zombie parented to the test process.
    handle.write().stop_instance(&instance_id);
    let _ = returned_child.kill().await;
}

/// How long a test waits on a process group: for it to empty (an orphan
/// that was killed answers `kill -0` until it is reaped), to grow, or for
/// the pid file one of its processes writes.
const GROUP_EMPTY_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Starts an instance of a ready node whose process runs `script` under `sh -c`.
async fn spawn_for_abort(
    stack: &NodeStack,
    h: &real_lifecycle::LifecycleHarness,
    instance_id: &Name,
    script: &str,
) -> (
    Arc<RwLock<NodeEntity>>,
    tokio::process::Child,
    node_stack::StartedInstanceCtx,
) {
    let handle = real_lifecycle::build_ready_as_is(
        stack,
        h,
        real_lifecycle::override_execution_for_fixture(
            long_running_sensor_config(),
            &["sh", "-c", script],
        ),
        h.peppy_root.path().join("long_running_sensor.json5"),
    )
    .await;
    let (child, started_ctx) = NodeEntity::prepare_and_spawn(&handle, h.start_context(instance_id))
        .await
        .expect("prepare_and_spawn should succeed");
    (handle, child, started_ctx)
}

/// Polls until the group `pgid` leads is empty; false when it still has a
/// process after [`GROUP_EMPTY_WAIT`].
async fn group_empties(pgid: u32) -> bool {
    tokio::time::timeout(GROUP_EMPTY_WAIT, async {
        while node_stack::process_group_exists(pgid) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .is_ok()
}

/// Polls until the group `pgid` leads holds at least `count` processes.
async fn wait_for_group_size(pgid: u32, count: usize) {
    let grown = tokio::time::timeout(GROUP_EMPTY_WAIT, async {
        while node_stack::process_group_size(pgid) < count {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        grown.is_ok(),
        "the group led by {pgid} reached {count} processes"
    );
}

/// A start that fails kills what the node forked too: a child that ignores
/// SIGTERM does not survive it.
#[tokio::test]
async fn abort_started_kills_the_process_group() {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let (instance_id, h) = start_harness("test-inst-group");
    let (handle, child, started_ctx) =
        spawn_for_abort(&stack, &h, &instance_id, FORKS_A_TERM_IGNORER).await;
    let pid = child.id().expect("child has pid");
    wait_for_group_size(pid, 2).await;

    let started = std::time::Instant::now();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        NodeEntity::abort_started(
            &handle,
            child,
            started_ctx,
            "synthetic failure".to_string(),
            &instance_id,
            &node_stack::TimeSource::System,
        ),
    )
    .await
    .expect("the abort returns once the group is killed");
    assert!(
        started.elapsed() < node_stack::OUTPUT_READER_JOIN_BUDGET,
        "the group dies before the readers are joined, so they close at once"
    );
    assert!(group_empties(pid).await, "the group led by {pid} is empty");
}

/// A startup probe that sees the process exit reaps it; the abort that
/// follows still kills the child the process left behind.
#[tokio::test]
async fn abort_started_kills_the_group_of_a_leader_a_probe_reaped() {
    const FORKS_THEN_EXITS: &str =
        "sh -c 'trap \"\" TERM; while true; do sleep 0.1; done' & exit 3";
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let (instance_id, h) = start_harness("test-inst-reaped");
    let (handle, mut child, started_ctx) =
        spawn_for_abort(&stack, &h, &instance_id, FORKS_THEN_EXITS).await;
    let pid = child.id().expect("child has pid");
    let reaped = tokio::time::timeout(GROUP_EMPTY_WAIT, async {
        while child.try_wait().expect("try_wait").is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(reaped.is_ok(), "the leader exited and was reaped");
    assert!(child.id().is_none(), "a reaped child has no pid");
    assert!(
        node_stack::process_group_exists(pid),
        "the forked child outlived its leader"
    );

    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        NodeEntity::abort_started(
            &handle,
            child,
            started_ctx,
            "node process exited during startup".to_string(),
            &instance_id,
            &node_stack::TimeSource::System,
        ),
    )
    .await
    .expect("the abort returns once the group is killed");
    assert!(group_empties(pid).await, "the group led by {pid} is empty");
}

/// A process that left the node's group and holds its output open does not
/// keep a failed start waiting: the readers are given up after
/// `OUTPUT_READER_JOIN_BUDGET`.
#[tokio::test]
async fn abort_started_gives_up_a_reader_held_outside_the_group() {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let (instance_id, h) = start_harness("test-inst-holder");
    let holder_pidfile = h.peppy_root.path().join("holder.pid");
    let script = format!(
        "setsid sh -c 'echo $$ > {}; exec sleep 300' & while true; do sleep 0.1; done",
        holder_pidfile.display()
    );
    let (handle, child, started_ctx) = spawn_for_abort(&stack, &h, &instance_id, &script).await;
    let holder_started = tokio::time::timeout(GROUP_EMPTY_WAIT, async {
        while std::fs::read_to_string(&holder_pidfile)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
            .is_none()
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(holder_started.is_ok(), "the holder wrote its pid");
    let holder_pid = std::fs::read_to_string(&holder_pidfile)
        .expect("read the holder's pid")
        .trim()
        .to_owned();

    let started = std::time::Instant::now();
    let aborted = tokio::time::timeout(
        node_stack::OUTPUT_READER_JOIN_BUDGET * 5,
        NodeEntity::abort_started(
            &handle,
            child,
            started_ctx,
            "synthetic failure".to_string(),
            &instance_id,
            &node_stack::TimeSource::System,
        ),
    )
    .await;
    let took = started.elapsed();
    let _ = std::process::Command::new("kill")
        .args(["-KILL", &holder_pid])
        .status();
    aborted.expect("the abort gives the held reader up");
    assert!(
        took >= node_stack::OUTPUT_READER_JOIN_BUDGET,
        "the abort waited on the held reader for the bound, took {took:?}"
    );
    assert!(
        took < node_stack::OUTPUT_READER_JOIN_BUDGET + std::time::Duration::from_secs(1),
        "both readers share the one bound, took {took:?}"
    );
}

#[tokio::test]
async fn abort_started_removes_starting_instance_and_kills_child() {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let (instance_id, h) = start_harness("test-inst-3");
    let handle = push_built_long_running_sensor(&stack, &h).await;

    let (child, started_ctx) =
        NodeEntity::prepare_and_spawn(&handle, h.start_context(&instance_id))
            .await
            .expect("prepare_and_spawn should succeed");

    let pid = child.id().expect("child has pid");

    let msg = NodeEntity::abort_started(
        &handle,
        child,
        started_ctx,
        "synthetic failure".to_string(),
        &instance_id,
        &node_stack::TimeSource::System,
    )
    .await;
    assert!(
        msg.contains("synthetic failure"),
        "abort message should include the original error, got: {msg}"
    );

    // Entity is still in Ready, but the Starting instance was removed.
    {
        let guard = handle.read();
        assert_matches!(
            guard.stage(),
            NodeStage::Ready { .. },
            "entity should remain in Ready after abort, got {:?}",
            guard.stage()
        );
        assert!(
            guard.instances().is_empty(),
            "the in-flight Starting instance should have been removed, got {:?}",
            guard.instances()
        );
    }

    // The child process is dead: kill_and_collect_error called child.kill() + child.wait().
    // Best-effort verification: the PID should no longer be a running process.
    // (Use `kill -0` which returns success only if the process exists.)
    let still_alive = std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .status()
        .is_ok_and(|s| s.success());
    assert!(
        !still_alive,
        "child PID {pid} should be dead after abort_started, but kill -0 reported alive"
    );
}

/// The start path feeds the child's stderr, and not its stdout, into the
/// tail that `abort_started` quotes after the original error.
#[tokio::test]
async fn abort_started_quotes_the_stderr_of_the_child_and_not_its_stdout() {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let (instance_id, h) = start_harness("test-inst-stderr");
    let config = real_lifecycle::override_execution_for_fixture(
        long_running_sensor_config(),
        &["sh", "-c", "echo on-stdout; echo on-stderr >&2"],
    );
    let config_path = h.peppy_root.path().join("printing_sensor.json5");
    let handle = real_lifecycle::build_ready_as_is(&stack, &h, config, config_path).await;

    let (mut child, started_ctx) =
        NodeEntity::prepare_and_spawn(&handle, h.start_context(&instance_id))
            .await
            .expect("prepare_and_spawn should succeed");
    // Waiting for the child to exit puts both lines in the pipes before
    // abort_started kills it, so the readers it drains have seen them.
    child
        .wait()
        .await
        .expect("the child should exit on its own");

    let msg = NodeEntity::abort_started(
        &handle,
        child,
        started_ctx,
        "synthetic failure".to_string(),
        &instance_id,
        &node_stack::TimeSource::System,
    )
    .await;
    assert_eq!(
        msg,
        "synthetic failure\n\n--- stderr (last lines) ---\non-stderr"
    );
}

#[tokio::test]
async fn prepare_and_spawn_starts_additional_instance_alongside_existing() {
    // This is the multi-instance launch case: a node is already running and
    // the daemon launches a *second* instance of the same node. The entity
    // stays in Ready throughout; the new instance is appended to the
    // existing instances list, in Starting state, and flipped to Running by
    // commit_started.
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let (instance_id, h) = start_harness("test-inst-second");
    let handle = push_built_long_running_sensor(&stack, &h).await;

    // Pre-populate with one real Running instance via spawn_running_instance.
    let existing_id = Name::new("existing-inst").unwrap();
    let _existing_guard =
        real_lifecycle::spawn_running_instance(Arc::clone(&handle), &h, existing_id.clone()).await;

    // Now spawn a second instance via the regular start API.
    let (child, started_ctx) =
        NodeEntity::prepare_and_spawn(&handle, h.start_context(&instance_id))
            .await
            .expect("prepare_and_spawn should succeed on Ready entity with existing instances");

    // Entity is still in Ready. Both instances visible: existing Running
    // and new Starting.
    {
        let guard = handle.read();
        assert_matches!(
            guard.stage(),
            NodeStage::Ready { .. },
            "expected Ready, got {:?}",
            guard.stage()
        );
        let visible = guard.instances();
        assert_eq!(visible.len(), 2, "both instances should be visible");
        let existing = visible
            .iter()
            .find(|i| i.instance_id() == &existing_id)
            .expect("existing instance still present");
        assert_eq!(existing.state(), InstanceState::Running);
        let new_inst = visible
            .iter()
            .find(|i| i.instance_id() == &instance_id)
            .expect("new instance present");
        assert_eq!(new_inst.state(), InstanceState::Starting);
    }

    let new_pid = child.id().expect("child has pid");
    let mut returned_child = NodeEntity::commit_started(
        &handle,
        child,
        started_ctx,
        instance_id.clone(),
        Vec::new(),
        std::time::Instant::now(),
    )
    .await
    .expect("commit_started should succeed")
    .child;
    assert_eq!(
        returned_child.id(),
        Some(new_pid),
        "commit_started hands back the same live child it committed"
    );

    // After commit, both instances are Running.
    {
        let guard = handle.read();
        match guard.stage() {
            NodeStage::Ready { instances, .. } => {
                assert_eq!(instances.len(), 2, "should have both instances");
                for inst in instances {
                    assert_eq!(inst.state(), InstanceState::Running);
                }
                let new_inst = instances
                    .iter()
                    .find(|i| i.instance_id() == &instance_id)
                    .unwrap();
                assert_eq!(new_inst.pid(), Some(new_pid));
            }
            other => panic!("expected Ready, got {other:?}"),
        }
    }

    // Tear down: stop the new instance and kill the real child using the owned
    // handle so it is reaped, not left as a zombie parented to the test process.
    handle.write().stop_instance(&instance_id);
    let _ = returned_child.kill().await;
}

/// Asserts that the start of `instance_id` waits for the last instance under
/// its id: the log of the start says so, and the new slot holds the id with no
/// process.
fn assert_waits_for_the_last_instance(
    handle: &EntityHandle,
    h: &real_lifecycle::LifecycleHarness,
    instance_id: &Name,
) {
    let log = std::fs::read_to_string(h.log.path()).expect("the log of the start");
    let waits = format!("waiting for the last instance `{instance_id}` to end");
    assert!(log.contains(&waits), "{log}");
    let entity = handle.read();
    let slot = entity
        .instance(instance_id)
        .expect("the new instance holds the id");
    assert_eq!((slot.state(), slot.pid()), (InstanceState::Starting, None));
}

/// The process of a new instance starts once the end of the last instance
/// under its id is over, whatever ends of another id are under way.
#[tokio::test]
async fn prepare_and_spawn_starts_the_process_after_the_end_of_the_last_instance() {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let (instance_id, h) = start_harness("test-inst-again");
    let handle = push_built_long_running_sensor(&stack, &h).await;
    let _of_another_id = h.ends.begin(&Name::new("test-inst-other").unwrap());
    let end = h.ends.begin(&instance_id);

    let mut start = std::pin::pin!(NodeEntity::prepare_and_spawn(
        &handle,
        h.start_context(&instance_id)
    ));
    assert!(futures::poll!(&mut start).is_pending());
    assert_waits_for_the_last_instance(&handle, &h, &instance_id);

    drop(end);
    let (mut child, _started_ctx) = start.await.expect("the start goes on");
    let slot = handle.read().instance(&instance_id).cloned();
    assert_eq!(slot.expect("the slot of the start").pid(), child.id());
    let _ = child.kill().await;
}

/// A start that is cancelled while it waits for the last instance under its id
/// forks nothing and frees the id.
#[tokio::test]
async fn prepare_and_spawn_undoes_a_start_cancelled_before_the_last_instance_ended() {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let (instance_id, h) = start_harness("test-inst-cancelled");
    let handle = push_built_long_running_sensor(&stack, &h).await;
    let _end = h.ends.begin(&instance_id);

    let mut start = std::pin::pin!(NodeEntity::prepare_and_spawn(
        &handle,
        h.start_context(&instance_id)
    ));
    assert!(futures::poll!(&mut start).is_pending());
    assert_waits_for_the_last_instance(&handle, &h, &instance_id);

    h.cancel_token.cancel();
    let error = start.await.expect_err("the start is cancelled");
    assert_matches!(error, NodeStackError::StartCancelled { .. });
    assert!(handle.read().instances().is_empty());
    assert!(!h.credential.exists(), "the key file goes with the start");
}

#[tokio::test]
async fn prepare_and_spawn_rejects_duplicate_instance_id_when_running_already_present() {
    // prepare_and_spawn must reject an instance_id that's already tracked,
    // *before* spawning anything. The check is atomic with the append under
    // the same write lock.
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let (instance_id, h) = start_harness("dup-inst");
    let handle = push_built_long_running_sensor(&stack, &h).await;

    // Spawn a real Running instance whose id will collide with the next
    // prepare_and_spawn attempt.
    let _existing =
        real_lifecycle::spawn_running_instance(Arc::clone(&handle), &h, instance_id.clone()).await;

    let err = NodeEntity::prepare_and_spawn(&handle, h.start_context(&instance_id))
        .await
        .expect_err("prepare_and_spawn should reject duplicate instance id");

    match err {
        NodeStackError::DuplicateInstanceId {
            instance_id: id,
            core_node,
            ..
        } => {
            assert_eq!(id, instance_id.as_str());
            assert_eq!(core_node, "cn-a", "the refusal names the start's daemon");
        }
        other => panic!("expected DuplicateInstanceId, got {other:?}"),
    }

    // The entity remained in Ready with exactly the original instance;
    // no Starting instance was registered.
    let guard = handle.read();
    match guard.stage() {
        NodeStage::Ready { instances, .. } => {
            assert_eq!(instances.len(), 1);
            assert_eq!(instances[0].instance_id(), &instance_id);
            assert_eq!(instances[0].state(), InstanceState::Running);
        }
        other => panic!("expected Ready, got {other:?}"),
    }
}

// ===========================================================================
// Backwards / sideways transition rejection (exhaustive)
// ===========================================================================
//
// These tests verify the rejection rules embedded in `NodeEntity::build` and
// `NodeEntity::prepare_and_spawn` by exercising the pure validators
// (`NodeStage::ensure_buildable` / `ensure_spawnable`) that production code
// dispatches through. They construct `NodeStage` values directly (no entity,
// no backdoor), which is why they cover stages like `Building` that have no
// non-racy real-lifecycle production path.
//
// The happy path (and the rejection-from-Added integration cases) are still
// covered against real entities elsewhere in this file:
// `prepare_and_spawn_rejects_when_not_built` exercises an `Added` entity
// through the real lifecycle method, which proves the validator is actually
// dispatched from production code.

mod backwards_transitions_are_rejected {
    use super::*;
    use node_stack::TrackedNodeInstance;

    fn ready_empty() -> NodeStage {
        NodeStage::Ready {
            config_path: PathBuf::from("/tmp/sensor"),
            artifact: Artifact::Built(PathBuf::from("/tmp/sensor.sif")),
            instances: vec![],
        }
    }

    fn ready_with_running_instance() -> NodeStage {
        NodeStage::Ready {
            config_path: PathBuf::from("/tmp/sensor"),
            artifact: Artifact::Built(PathBuf::from("/tmp/sensor.sif")),
            instances: vec![TrackedNodeInstance::new(
                Name::new("inst").unwrap(),
                InstanceState::Running,
                std::collections::BTreeMap::new(),
            )],
        }
    }

    fn building() -> NodeStage {
        NodeStage::Building {
            config_path: PathBuf::from("/tmp/sensor"),
        }
    }

    fn added() -> NodeStage {
        NodeStage::Added {
            config_path: PathBuf::from("/tmp/sensor"),
        }
    }

    #[test]
    fn build_is_accepted_from_added_only() {
        let cases = [
            (added(), Ok(())),
            (building(), Err("Building")),
            (ready_empty(), Err("Ready")),
            (ready_with_running_instance(), Err("Ready")),
        ];
        for (stage, expected) in cases {
            assert_eq!(stage.ensure_buildable(), expected, "{stage:?}");
        }
    }

    #[test]
    fn prepare_and_spawn_is_accepted_from_ready_only() {
        let cases = [
            (added(), Err("Added")),
            (building(), Err("Building")),
            (ready_empty(), Ok(())),
            (ready_with_running_instance(), Ok(())),
        ];
        for (stage, expected) in cases {
            assert_eq!(stage.ensure_spawnable(), expected, "{stage:?}");
        }
    }
}

/// `rollback_to_added_if_matches` is the node-stack API the `node_build`
/// `--force` cancellation path calls: it rolls a `Building` entity back to
/// `Added` and re-attaches the staged working dir so the forced rebuild can
/// reuse it, but only when the handle + generation + `Building` slot identity
/// still matches.
#[tokio::test]
async fn rollback_to_added_if_matches_rolls_building_back_and_reattaches_working_dir() {
    let stack = NodeStack::new(core_node_config(), None, PathBuf::from("/tmp"));
    let harness = real_lifecycle::lifecycle_harness();
    let config_path = harness.peppy_root.path().join("sensor_v1.json5");

    // Push a node with a blocking build_cmd and drive it into `Building`, the
    // legitimate way to observe the stage with no backdoor.
    let control_dir = tempfile::tempdir().expect("control tempdir");
    let proceed_file = control_dir.path().join("proceed");
    let blocking_config = sensor_config_with_build_cmd(&format!(
        "while [ ! -f '{}' ]; do sleep 0.02; done; exit 0",
        proceed_file.display()
    ));
    stack
        .push_config(blocking_config, Vec::new(), false, &config_path)
        .expect("push_config should succeed");
    let handle = stack.find("sensor", "v1").expect("entity should exist");
    let captured_generation = handle.read().generation();
    let original_config_path = handle.read().config_path().to_path_buf();

    let working_dir = tempfile::tempdir().expect("working_dir tempdir");
    let working_path = working_dir.path().to_path_buf();
    let peppy_dirs_clone = harness.peppy_dirs.clone();
    let feedback_tx_clone = harness.feedback_tx.clone();
    let log_clone = harness.log.clone();
    let build_handle_clone = Arc::clone(&handle);
    let build_task = tokio::spawn(async move {
        NodeEntity::build(
            &build_handle_clone,
            BuildContext {
                working_dir: &working_path,
                peppy_dirs: &peppy_dirs_clone,
                announcer: Announcer::new(log_clone, feedback_tx_clone),
                env_vars: &[],
                cancel_token: CancellationToken::new(),
                rebuild: false,
                pypi_mirror: None,
            },
        )
        .await
    });

    real_lifecycle::wait_for_building(&handle).await;

    // The working dir to re-attach on a successful rollback, plus a scratch dir
    // for the throwaway guards the mismatch cases never store.
    let restaged = tempfile::tempdir().expect("restaged dir");
    let restaged_path = restaged.path().to_path_buf();
    let scratch = tempfile::tempdir().expect("scratch dir");
    let scratch_guard = || Arc::new(WorkingDirGuard::new(scratch.path().to_path_buf()));

    // Mismatch cases mutate nothing and return false.
    assert!(
        !stack.rollback_to_added_if_matches(
            "sensor",
            "v1",
            &handle,
            captured_generation + 1,
            scratch_guard(),
        ),
        "a generation mismatch must not roll back"
    );
    let unrelated_handle = Arc::new(RwLock::new(NodeEntity::new(
        sensor_config(),
        &config_path,
        Vec::new(),
    )));
    assert!(
        !stack.rollback_to_added_if_matches(
            "sensor",
            "v1",
            &unrelated_handle,
            captured_generation,
            scratch_guard(),
        ),
        "a different handle must not roll back"
    );
    assert_matches!(
        handle.read().stage(),
        NodeStage::Building { .. },
        "the entity must still be Building after the mismatch cases"
    );

    // Success: rolls back to `Added`, preserving config_path and re-attaching
    // the staged working dir.
    assert!(
        stack.rollback_to_added_if_matches(
            "sensor",
            "v1",
            &handle,
            captured_generation,
            Arc::new(WorkingDirGuard::new(restaged_path.clone())),
        ),
        "a matching handle + generation + Building slot must roll back"
    );
    {
        let guard = handle.read();
        match guard.stage() {
            NodeStage::Added { config_path } => assert_eq!(config_path, &original_config_path),
            other => panic!("expected Added after rollback, got {other:?}"),
        }
        assert_eq!(
            guard.pending_working_dir().map(|g| g.path().to_path_buf()),
            Some(restaged_path.clone()),
            "the staged working dir must be re-attached so the rebuild can reuse it"
        );
    }

    // Rolling back again is a no-op: the entity is no longer `Building`.
    assert!(
        !stack.rollback_to_added_if_matches(
            "sensor",
            "v1",
            &handle,
            captured_generation,
            scratch_guard(),
        ),
        "a non-Building entity must not roll back"
    );

    // Unblock and drain the build task so it does not leak. Its Phase 3 commit
    // observes the entity is no longer `Building` and returns an error.
    std::fs::write(&proceed_file, b"").expect("touch proceed file");
    let _ = build_task.await.expect("build task should not panic");
}
