use super::*;
use crate::test_support::LogCapture;
use peppylib::CoreNodePresenceMessenger;
use pmi::{MessengerAdapter, MessengerBackend, MockAdapter};
use std::assert_matches;
use std::num::NonZeroU32;

async fn wait_for_log(capture: &LogCapture, needle: &str) {
    let observed = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if capture.logs().contains(needle) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;

    assert!(
        observed.is_ok(),
        "timed out waiting for log entry `{needle}`; captured logs:\n{}",
        capture.logs()
    );
}

async fn create_mock_messenger() -> Arc<Mutex<Messenger>> {
    let adapter = MockAdapter::default();
    let mut messenger = Messenger::new(MessengerAdapter::Mock(adapter));
    messenger
        .start_session()
        .await
        .expect("failed to start mock session");
    Arc::new(Mutex::new(messenger))
}

/// A messenger handle over a started in-memory mock session, enough for
/// service listeners and publisher loops to register and exchange messages.
/// Shared with the sibling modules' unit tests (clock, presence).
pub(crate) async fn started_mock_messenger() -> MessengerHandle {
    MessengerHandle::from_shared(create_mock_messenger().await)
}

/// A named core node booted to its ready signal on a fresh mock messenger,
/// holding the pieces the presence tests poke afterwards.
struct BootedCoreNode {
    /// Owns the on-disk layout backing the boot's `PeppyDirs`.
    _root: tempfile::TempDir,
    core_node: Arc<CoreNode>,
    /// Second handle on the boot messenger, for presence queries.
    presence_handle: MessengerHandle,
    boot_task: JoinHandle<Result<()>>,
}

impl BootedCoreNode {
    async fn start(core_node_name: &str) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let messenger = create_mock_messenger().await;
        let presence_handle = MessengerHandle::from_shared(Arc::clone(&messenger));
        let core_node = Arc::new(CoreNode::new(test_core_node_config(
            messenger,
            Some(core_node_name),
            PeppyDirs::new(root.path()),
        )));

        let boot = Arc::clone(&core_node);
        let (ready_tx, ready_rx) = oneshot::channel();
        let boot_task = tokio::spawn(async move { boot.start_with_ready(Some(ready_tx)).await });
        tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .expect("presence-based boot should reach ready promptly")
            .expect("ready signal should fire");

        Self {
            _root: root,
            core_node,
            presence_handle,
            boot_task,
        }
    }

    /// Stops the serving task and drops the core node, modeling the serve
    /// runner's shutdown boundary (the last owner releases the retained
    /// presence token).
    async fn shut_down(self) {
        self.boot_task.abort();
        let _ = self.boot_task.await;
        drop(self.core_node);
    }
}

/// Live presence claims for one name, bounded for a mock router that answers
/// immediately.
async fn live_claims(handle: &MessengerHandle, core_node_name: &str) -> Vec<pmi::CoreNodePresence> {
    CoreNodePresenceMessenger::list_live(handle, Some(core_node_name), Duration::from_secs(1))
        .await
        .expect("presence list should succeed")
}

fn test_node_arguments() -> CoreNodeArguments {
    CoreNodeArguments {
        node_startup_timeout: Duration::from_secs(5),
        default_setup_timeout: config::node::SetupTimeout::from_secs(5).expect("in range"),
        health_monitor: HealthMonitorPolicy {
            interval: Duration::from_secs(5),
            timeout: Duration::from_secs(3),
            failure_threshold: NonZeroU32::new(3).expect("non-zero"),
            kill_after: None,
        },
        topic_monitor: crate::test_support::idle_topic_monitor(),
        restart_backoff: crate::test_support::parked_restart_backoff(),
        clock_publish_interval: Duration::from_millis(100),
        heartbeat_interval: Duration::from_secs(5),
        // Zero: the in-memory mock broker is authoritative immediately, so
        // there is no propagation lag for a settle window to cover; the
        // settling behavior has its own dedicated presence tests.
        name_claim_settle: Duration::ZERO,
        time_source: TimeSource::System,
        reply_bounds: ReplyBounds::DEFAULT,
        artifact_version: Err(NoArtifactVersion::Untagged),
    }
}

/// Builds a `CoreNodeConfig` for the constructor tests; the cases differ only in
/// the messenger, the explicit name, and the dirs.
fn test_core_node_config(
    messenger: Arc<Mutex<Messenger>>,
    node_name: Option<&str>,
    peppy_dirs: PeppyDirs,
) -> CoreNodeConfig {
    CoreNodeConfig {
        messenger,
        node_name: node_name.map(str::to_string),
        arguments: test_node_arguments(),
        host_addresses: Some(Vec::new()),
        root_dir: std::env::temp_dir(),
        peppy_dirs,
        peppy_config: daemon_config::peppy_config::PeppyConfig::default(),
        namespace: config::namespace::Namespace::local(),
        shutdown_token: CancellationToken::new(),
        log_exporter: log_export::LogExporter::disabled(),
        machine_certificate: None,
        held_launch_values: daemon_config::launcher::LaunchValues::default(),
    }
}

/// Verifies that the core node is configured to run in-process, not as a spawned
/// subprocess or inside a container.
#[tokio::test]
async fn core_node_execution_has_no_run_cmd_and_no_container() {
    let messenger = create_mock_messenger().await;
    let peppy_dirs = PeppyDirs::new(std::env::temp_dir());
    let core_node = CoreNode::new(test_core_node_config(
        messenger,
        Some("test_core_node"),
        peppy_dirs,
    ));

    let execution = &core_node.node_config().execution;
    assert!(
        execution.run_cmd.is_none(),
        "core node must not have a run_cmd (it runs in-process, not as a spawned process)"
    );
    assert!(
        execution.container.is_none(),
        "core node must not have a container config"
    );
}

/// Verifies that, with no explicit name, the core node derives a deterministic
/// machine-uid based name with the `cn-` prefix. Two instances built on
/// the same machine must produce the same name.
#[tokio::test]
async fn core_node_default_name_is_deterministic_and_machine_uid_based() {
    let peppy_dirs = PeppyDirs::new(std::env::temp_dir());

    let a = CoreNode::new(test_core_node_config(
        create_mock_messenger().await,
        None,
        peppy_dirs.clone(),
    ));
    let b = CoreNode::new(test_core_node_config(
        create_mock_messenger().await,
        None,
        peppy_dirs,
    ));

    let name_a = a.node_config().manifest.name.as_str();
    let name_b = b.node_config().manifest.name.as_str();
    assert_eq!(
        name_a, name_b,
        "default core node name must be deterministic across instances on the same machine"
    );
    assert!(
        name_a.starts_with("cn-"),
        "default core node name must use the `cn-` prefix, got `{name_a}`"
    );
    assert!(
        name_a.len() > "cn-".len(),
        "default core node name must include a machine-uid suffix, got `{name_a}`"
    );
}

/// Verifies the explicit `node_name` override wins over the machine-uid default.
#[tokio::test]
async fn core_node_explicit_name_overrides_machine_uid() {
    let messenger = create_mock_messenger().await;
    let peppy_dirs = PeppyDirs::new(std::env::temp_dir());
    let core_node = CoreNode::new(test_core_node_config(
        messenger,
        Some("custom_name"),
        peppy_dirs,
    ));
    assert_eq!(
        core_node.node_config().manifest.name.as_str(),
        "custom_name"
    );
}

/// The derived name is a pure function of the host identifier: same id, same
/// name, with the digest deterministically seeding the readable generator.
#[test]
fn derived_name_is_deterministic_per_host_id() {
    assert_eq!(
        derive_name_from_host_id("host-a"),
        derive_name_from_host_id("host-a"),
    );
    assert_ne!(
        derive_name_from_host_id("host-a"),
        derive_name_from_host_id("host-b"),
    );
}

/// Shape: `cn-{adjective}-{animal}`, omitting the generator's numeric block,
/// and the result passes `Name::new` validation.
#[test]
fn derived_name_has_compact_two_word_shape() {
    let name = derive_name_from_host_id("some-machine-uid");
    let name = name.as_str();

    assert!(
        name.starts_with("cn-"),
        "derived name must use the `cn-` prefix, got `{name}`"
    );
    let segments: Vec<_> = name.split('-').collect();
    assert_eq!(
        segments.len(),
        3,
        "derived name must contain only the prefix, adjective, and animal: `{name}`"
    );
    assert_eq!(segments[0], "cn");
    assert!(!segments[1].is_empty());
    assert!(!segments[2].is_empty());
    assert!(
        !segments
            .iter()
            .any(|segment| { segment.chars().all(|c| c.is_ascii_digit()) })
    );

    Name::new(name.to_string()).unwrap();
}

/// A second `start_with_ready` on the same instance is rejected rather than
/// re-running the destructive setup and double-registering listeners.
#[tokio::test]
async fn start_with_ready_rejects_a_second_start() {
    // The boot clears the instances dir and writes the repositories file, so
    // it runs on a root of its own.
    let root = tempfile::tempdir().expect("tempdir");
    let core_node = Arc::new(CoreNode::new(test_core_node_config(
        create_mock_messenger().await,
        Some("dup_start_node"),
        PeppyDirs::new(root.path()),
    )));

    // Drive the first start on a task: it registers listeners then serves until
    // the session closes. The ready signal is a deterministic barrier: once it
    // fires, the `started` flag is set.
    let first = Arc::clone(&core_node);
    let (ready_tx, ready_rx) = oneshot::channel();
    let first_task = tokio::spawn(async move { first.start_with_ready(Some(ready_tx)).await });
    ready_rx
        .await
        .expect("first start should reach the ready signal");

    let err = core_node
        .start_with_ready(None)
        .await
        .expect_err("a second start must be rejected");
    assert_matches!(err, crate::Error::AlreadyStarted);

    first_task.abort();
}

/// Boot refuses with `CoreNodeNameTaken` when a foreign daemon presence token
/// already claims the same core-node name. The refusal must also happen before
/// any destructive setup: the instances dir survives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_refuses_to_boot_when_name_already_claimed() {
    let messenger = create_mock_messenger().await;

    // Simulate a foreign daemon generation. Keep the token alive until after
    // the boot attempt so the presence query observes the claim.
    let _foreign_presence = CoreNodePresenceMessenger::declare(
        &MessengerHandle::from_shared(Arc::clone(&messenger)),
        "collision_node",
        "foreign_instance",
    )
    .await
    .expect("foreign presence token should be declared");

    let root = tempfile::tempdir().expect("tempdir");
    let peppy_dirs = PeppyDirs::new(root.path());
    let marker = peppy_dirs.instances_dir().join("stale_instance");
    std::fs::create_dir_all(&marker).expect("pre-existing instances dir");

    let core_node = CoreNode::new(test_core_node_config(
        messenger,
        Some("collision_node"),
        peppy_dirs,
    ));

    let err = core_node
        .start_with_ready(None)
        .await
        .expect_err("boot must refuse while the name is claimed");
    assert_matches!(&err, crate::Error::CoreNodeNameTaken { name } if name == "collision_node",
        "expected CoreNodeNameTaken for `collision_node`, got: {err}"
    );
    assert!(
        marker.exists(),
        "a refused boot must not clear the instances dir"
    );
}

/// The boot clears what the instances of an earlier daemon left: their
/// directories, and the scratch directories of their container commands,
/// which hold the unpacked image of a container that was killed. The rest of
/// the temporary directory of the daemon stays.
#[cfg(unix)]
#[test]
fn the_boot_clears_the_instance_dirs_and_the_container_scratch_dirs() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().expect("tempdir");
    let peppy_dirs = PeppyDirs::new(root.path());
    let stale_instance = peppy_dirs.instances_dir().join("stale_instance");
    std::fs::create_dir_all(&stale_instance).expect("instance dir of an earlier daemon");
    // An unpacked image holds directories with the mode that they have in
    // the image: here one that its owner cannot write to.
    let unpacked_image = peppy_dirs
        .container_scratch_dir()
        .join("41_0/rootfs-1/root/usr");
    std::fs::create_dir_all(&unpacked_image).expect("unpacked image of a killed container");
    std::fs::write(unpacked_image.join("file"), b"content").expect("file of the image");
    std::fs::set_permissions(&unpacked_image, std::fs::Permissions::from_mode(0o555))
        .expect("read-only directory");
    let kept = peppy_dirs.tmp_dir().join("kept");
    std::fs::write(&kept, b"kept").expect("another temporary file");

    clear_instances_dir(&peppy_dirs);

    assert!(!peppy_dirs.instances_dir().exists());
    assert!(!peppy_dirs.container_scratch_dir().exists());
    assert!(kept.exists());
}

/// With no other daemon advertising the name, boot proceeds to the ready
/// signal and the daemon's own presence token is live immediately.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_boots_clean_when_name_unclaimed() {
    let booted = BootedCoreNode::start("unclaimed_node").await;

    let live = live_claims(&booted.presence_handle, "unclaimed_node").await;
    assert_eq!(live.len(), 1, "exactly this daemon should claim the name");
    assert_eq!(live[0].core_node, "unclaimed_node");
    assert_eq!(live[0].instance_id, booted.core_node.instance_id());

    booted.shut_down().await;
}

/// Two daemons with the same derived default name arbitrate on their generation
/// ids: one reaches ready and retains the only live claim, while the other
/// fails with `CoreNodeNameTaken`. This is the uniqueness guarantee behind the
/// compact generated format, including cloned machine ids and the finite
/// readable-name space.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn simultaneous_daemons_with_same_derived_name_allow_exactly_one_claim() {
    let messenger = create_mock_messenger().await;
    let presence_handle = MessengerHandle::from_shared(Arc::clone(&messenger));
    let first_root = tempfile::tempdir().expect("first tempdir");
    let second_root = tempfile::tempdir().expect("second tempdir");
    let first = Arc::new(CoreNode::new(test_core_node_config(
        Arc::clone(&messenger),
        None,
        PeppyDirs::new(first_root.path()),
    )));
    let second = Arc::new(CoreNode::new(test_core_node_config(
        messenger,
        None,
        PeppyDirs::new(second_root.path()),
    )));
    let core_node_name = first.node_name().to_string();
    assert_eq!(second.node_name(), core_node_name);

    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let (first_ready_tx, first_ready_rx) = oneshot::channel();
    let (second_ready_tx, second_ready_rx) = oneshot::channel();
    let first_task = {
        let core_node = Arc::clone(&first);
        let barrier = Arc::clone(&barrier);
        tokio::spawn(async move {
            barrier.wait().await;
            core_node.start_with_ready(Some(first_ready_tx)).await
        })
    };
    let second_task = {
        let core_node = Arc::clone(&second);
        let barrier = Arc::clone(&barrier);
        tokio::spawn(async move {
            barrier.wait().await;
            core_node.start_with_ready(Some(second_ready_tx)).await
        })
    };

    barrier.wait().await;
    let (first_ready, second_ready) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(first_ready_rx, second_ready_rx)
    })
    .await
    .expect("both startup outcomes should settle promptly");
    assert_eq!(
        usize::from(first_ready.is_ok()) + usize::from(second_ready.is_ok()),
        1,
        "exactly one competing daemon must reach ready"
    );

    let live = live_claims(&presence_handle, &core_node_name).await;
    assert_eq!(live.len(), 1, "exactly one claim must remain live");
    let expected_winner = if first_ready.is_ok() {
        first.instance_id()
    } else {
        second.instance_id()
    };
    assert_eq!(live[0].instance_id, expected_winner);

    let (winner_task, loser_task) = if first_ready.is_ok() {
        (first_task, second_task)
    } else {
        (second_task, first_task)
    };
    let loser_error = loser_task
        .await
        .expect("losing startup task should not panic")
        .expect_err("losing startup must fail");
    assert_matches!(
        &loser_error,
        crate::Error::CoreNodeNameTaken { name } if name == &core_node_name);
    winner_task.abort();
}

/// Generation teardown must be able to withdraw presence *before* the core node
/// object drops, so a managed router can propagate the undeclare while its
/// upstream link is still alive. Without this, the serve runner's only way to
/// release the token is dropping `CoreNode`, which happens after the messaging
/// router has already closed the session and the undeclare has nowhere to go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn presence_token_can_be_released_before_core_node_drop() {
    let booted = BootedCoreNode::start("explicitly_released_node").await;
    let presence_handle = booted.presence_handle.clone();

    assert_eq!(
        live_claims(&presence_handle, "explicitly_released_node")
            .await
            .len(),
        1
    );

    booted.core_node.release_presence();

    assert!(
        live_claims(&presence_handle, "explicitly_released_node")
            .await
            .is_empty(),
        "release_presence must withdraw the declaration without dropping the core node"
    );

    booted.shut_down().await;
}

/// Dropping a stopped core node drops its retained token, removing the daemon
/// generation from presence enumeration without an explicit heartbeat grace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn presence_token_is_released_when_core_node_drops() {
    let booted = BootedCoreNode::start("released_node").await;
    let presence_handle = booted.presence_handle.clone();

    assert_eq!(
        live_claims(&presence_handle, "released_node").await.len(),
        1
    );

    booted.shut_down().await;

    assert!(
        live_claims(&presence_handle, "released_node")
            .await
            .is_empty(),
        "dropping the core node must release its retained presence token"
    );
}

/// A foreign token appearing after boot is observed by the daemon's real
/// history-enabled watcher and produces one error alarm. A second foreign
/// `Alive` within the cooldown is consumed but must not produce another alarm.
#[tokio::test]
async fn duplicate_name_presence_alarm_is_rate_limited() {
    const CORE_NODE_NAME: &str = "duplicate_alarm_node";
    const FIRST_FOREIGN_INSTANCE: &str = "foreign_instance_one";
    const SECOND_FOREIGN_INSTANCE: &str = "foreign_instance_two";
    const ALARM: &str = "core-node name collision:";

    // A current-thread runtime keeps this scoped subscriber active for the
    // daemon's spawned watcher tasks, avoiding process-global log state and
    // interference with parallel tests.
    let log_capture = LogCapture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(log_capture.clone())
        .finish();
    let _subscriber_guard = tracing::subscriber::set_default(subscriber);

    let booted = BootedCoreNode::start(CORE_NODE_NAME).await;

    let _first_foreign = CoreNodePresenceMessenger::declare(
        &booted.presence_handle,
        CORE_NODE_NAME,
        FIRST_FOREIGN_INSTANCE,
    )
    .await
    .expect("first foreign presence should be declared");
    wait_for_log(&log_capture, FIRST_FOREIGN_INSTANCE).await;
    assert_eq!(
        log_capture.logs().matches(ALARM).count(),
        1,
        "the first foreign Alive must emit one collision alarm; logs:\n{}",
        log_capture.logs()
    );

    let _second_foreign = CoreNodePresenceMessenger::declare(
        &booted.presence_handle,
        CORE_NODE_NAME,
        SECOND_FOREIGN_INSTANCE,
    )
    .await
    .expect("second foreign presence should be declared");
    // The debug observation proves the watcher consumed the second Alive; the
    // unchanged error count therefore exercises the cooldown, not scheduling.
    wait_for_log(&log_capture, SECOND_FOREIGN_INSTANCE).await;
    assert_eq!(
        log_capture.logs().matches(ALARM).count(),
        1,
        "a second foreign Alive within the cooldown must not emit another alarm; logs:\n{}",
        log_capture.logs()
    );

    booted.shut_down().await;
}
