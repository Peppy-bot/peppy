//! Real-lifecycle test helpers.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use config::node::NodeConfig;
use config::runtime::Name;
use core_node_api::NodeStage as SerializedNodeStage;
use daemon_config::consts::PeppyDirs;
use log_export::{LogExporter, LogKind};
use node_stack::{
    ActionLog, Announcer, BuildContext, EntityHandle, InstanceEnds, NodeEntity, NodeStack,
    OutputSinks, StartContext,
    build_io::{FeedbackLine, OutputReaderHooks},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Portable long-running start command used by fixture spawns. Traps SIGTERM
/// so `stop_instance` + `kill -TERM` cleanly shuts it down.
pub(crate) const LONG_RUNNING_START_CMD: &[&str] = &[
    "sh",
    "-c",
    "trap 'exit 0' TERM; while true; do sleep 0.1; done",
];

static FIXTURE_INSTANCE_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Returns a process-wide unique fixture instance name. Used as the default
/// when a caller doesn't supply an explicit instance id.
pub(crate) fn fixture_instance_name() -> Name {
    let n = FIXTURE_INSTANCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    Name::new(format!("fixture-inst-{n}")).expect("fixture instance name")
}

struct NoOpHooks;
impl OutputReaderHooks for NoOpHooks {}

/// The spawn of a new fixture instance under the default policy, from a
/// goal of its own.
pub(crate) fn new_spawn(instance_id: &Name) -> node_stack::SpawnTarget {
    node_stack::SpawnTarget::New(node_stack::FirstStart::fixture(
        instance_id,
        "fixture",
        "v1",
    ))
}

/// Tempdir-backed plumbing for real-lifecycle fixture calls. Callers keep
/// this alive for the duration of the test; dropping it cleans up the
/// tempdirs and aborts the feedback-drain task.
pub(crate) struct LifecycleHarness {
    pub peppy_root: tempfile::TempDir,
    pub peppy_dirs: PeppyDirs,
    pub working_dir: tempfile::TempDir,
    pub log: ActionLog,
    pub feedback_tx: mpsc::UnboundedSender<FeedbackLine>,
    pub publish_enabled: Arc<AtomicBool>,
    pub hooks: Arc<dyn OutputReaderHooks>,
    /// The key file each fixture start names, which the start owns once it
    /// gets it.
    pub credential: PathBuf,
    /// The ends a fixture start waits for, and what cancels that wait.
    pub ends: InstanceEnds,
    pub cancel_token: CancellationToken,
    feedback_drain: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for LifecycleHarness {
    fn drop(&mut self) {
        if let Some(h) = self.feedback_drain.take() {
            h.abort();
        }
    }
}

impl LifecycleHarness {
    pub(crate) fn output_sinks(&self) -> OutputSinks {
        OutputSinks {
            announcer: Announcer::new(self.log.clone(), self.feedback_tx.clone()),
            publish_enabled: Arc::clone(&self.publish_enabled),
            hooks: Arc::clone(&self.hooks),
        }
    }

    /// The start context of a fixture spawn of `instance_id`: an empty
    /// runtime config, the key file of the harness, no slot bindings, the
    /// wall clock, no launch identity or copy, and no extra env vars or
    /// mounts.
    pub(crate) fn start_context<'a>(&'a self, instance_id: &'a Name) -> StartContext<'a> {
        StartContext {
            core_node: "cn-a",
            run_log_path: std::path::Path::new("run.log"),
            instance_id,
            runtime_config_json5: "{}",
            slot_bindings: BTreeMap::new(),
            clock: Default::default(),
            launch: None,
            spawn: new_spawn(instance_id),
            ends: &self.ends,
            cancel_token: &self.cancel_token,
            env_vars: &[],
            mount_paths_resolved: &[],
            credential: &self.credential,
            peppy_dirs: &self.peppy_dirs,
            output_sinks: self.output_sinks(),
        }
    }
}

/// Constructs a fresh [`LifecycleHarness`] with isolated tempdirs and a
/// background feedback-drain task so the internal channel does not fill up.
pub(crate) fn lifecycle_harness() -> LifecycleHarness {
    let peppy_root = tempfile::tempdir().expect("peppy_root tempdir");
    let peppy_dirs = PeppyDirs::new(peppy_root.path().to_path_buf());
    let working_dir = tempfile::tempdir().expect("working_dir tempdir");
    let log = ActionLog::create(
        peppy_root.path(),
        "test.log",
        LogKind::Build,
        LogExporter::disabled(),
    )
    .expect("create log");
    let (feedback_tx, mut feedback_rx) = mpsc::unbounded_channel::<FeedbackLine>();
    let feedback_drain = tokio::spawn(async move { while feedback_rx.recv().await.is_some() {} });
    let credential = peppy_dirs.instance_key_path("fixture", 0);
    std::fs::create_dir_all(peppy_dirs.instance_keys_dir()).expect("key file directory");
    std::fs::write(&credential, "{}").expect("key file");
    LifecycleHarness {
        peppy_root,
        peppy_dirs,
        working_dir,
        log,
        feedback_tx,
        publish_enabled: Arc::new(AtomicBool::new(true)),
        hooks: Arc::new(NoOpHooks),
        credential,
        ends: InstanceEnds::default(),
        cancel_token: CancellationToken::new(),
        feedback_drain: Some(feedback_drain),
    }
}

/// Rewrites `config.execution` so that the build path runs the trivial
/// `archive_dir_to_storage` branch (no apptainer, no user `build_cmd`) and the
/// later spawn runs `run_cmd`. Fixture callers that pass arbitrary configs
/// are opting into this override.
pub(crate) fn override_execution_for_fixture(
    mut config: NodeConfig,
    run_cmd: &[&str],
) -> NodeConfig {
    config.execution.container = None;
    config.execution.build_cmd = None;
    config.execution.run_cmd = Some(run_cmd.iter().map(ToString::to_string).collect());
    config
}

/// Pushes `config` into `stack`, rewrites its execution fields for fixture
/// use, then drives the real `NodeEntity::build` to produce a `Ready` entity
/// with an on-disk archive in `harness.peppy_dirs.built_nodes_dir()`. Its
/// spawns run the portable long-running shell loop.
///
/// Returns the `Ready` entity handle.
pub(crate) async fn build_ready(
    stack: &NodeStack,
    harness: &LifecycleHarness,
    config: NodeConfig,
    config_path: impl Into<PathBuf>,
) -> EntityHandle {
    build_ready_as_is(
        stack,
        harness,
        override_execution_for_fixture(config, LONG_RUNNING_START_CMD),
        config_path,
    )
    .await
}

/// Pushes `config` into `stack` with its execution fields as they are, then
/// drives the real `NodeEntity::build` to produce a `Ready` entity. The
/// config must build without apptainer or a user `build_cmd`; a test that
/// needs its own `run_cmd` passes it to [`override_execution_for_fixture`].
///
/// Returns the `Ready` entity handle.
pub(crate) async fn build_ready_as_is(
    stack: &NodeStack,
    harness: &LifecycleHarness,
    config: NodeConfig,
    config_path: impl Into<PathBuf>,
) -> EntityHandle {
    let config_path = config_path.into();
    let name = config.manifest.name.as_str().to_owned();
    let tag = config.manifest.tag.clone();

    stack
        .push_config(config, Vec::new(), false, &config_path)
        .expect("test fixture: push_config should succeed");
    let handle = stack
        .find(&name, &tag)
        .expect("test fixture: just-pushed entity should exist");

    NodeEntity::build(
        &handle,
        BuildContext {
            working_dir: harness.working_dir.path(),
            peppy_dirs: &harness.peppy_dirs,
            announcer: Announcer::new(harness.log.clone(), harness.feedback_tx.clone()),
            env_vars: &[],
            cancel_token: CancellationToken::new(),
            rebuild: false,
            pypi_mirror: None,
        },
    )
    .await
    .expect("test fixture: build should succeed on process node");

    handle
}

/// RAII guard for a fixture-spawned `Running` instance. On drop, calls
/// `stop_instance` on the entity and sends SIGTERM to the child process.
/// Tests that want to observe `stop_instance` side-effects (e.g. that it
/// returns `true` on the first call and `false` afterwards) can drop the
/// guard mid-test.
pub(crate) struct RunningInstanceGuard {
    pub handle: EntityHandle,
    pub instance_id: Name,
    pub pid: u32,
}

impl Drop for RunningInstanceGuard {
    fn drop(&mut self) {
        self.handle.write().stop_instance(&self.instance_id);
        // Best-effort termination. The `trap 'exit 0' TERM` loop in
        // `LONG_RUNNING_START_CMD` exits cleanly on SIGTERM.
        let _ = std::process::Command::new("kill")
            .arg("-TERM")
            .arg(self.pid.to_string())
            .status();
    }
}

/// Drives the real start lifecycle for `handle`: calls `prepare_and_spawn`
/// to register a `Starting` instance + spawn the child, then `commit_started`
/// to flip it to `Running`. Returns a guard that cleans up the child on drop.
///
/// The entity must be in `Ready` (typically produced by [`build_ready`]) and
/// its `run_cmd` must be spawnable; [`build_ready`] sets this up for you.
pub(crate) async fn spawn_running_instance(
    handle: EntityHandle,
    harness: &LifecycleHarness,
    instance_id: Name,
) -> RunningInstanceGuard {
    let (child, started_ctx) =
        NodeEntity::prepare_and_spawn(&handle, harness.start_context(&instance_id))
            .await
            .expect("test fixture: prepare_and_spawn should succeed on Ready entity");

    let pid = child.id().expect("fixture: spawned child should have pid");
    NodeEntity::commit_started(
        &handle,
        child,
        started_ctx,
        instance_id.clone(),
        Vec::new(),
        std::time::Instant::now(),
    )
    .await
    .expect("test fixture: commit_started should succeed");

    RunningInstanceGuard {
        handle,
        instance_id,
        pid,
    }
}

/// Waits until `handle`'s entity is in `Building`, driven by the entity's
/// stage-change broadcast rather than wall-clock polling. Used by lifecycle
/// tests that drive a real `NodeEntity::build` into `Building` (via a blocking
/// `build_cmd`) before exercising the rollback path. `wait_for` inspects the
/// current stage first, so a transition that already happened is still
/// observed; otherwise it parks until the entity broadcasts its next stage.
pub(crate) async fn wait_for_building(handle: &EntityHandle) {
    let mut stages = handle.read().subscribe_stage();
    stages
        .wait_for(|stage| matches!(stage, SerializedNodeStage::Building))
        .await
        .expect("entity stage channel closed before reaching Building");
}
