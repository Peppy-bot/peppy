mod common;

use common::{
    GOAL_TIMEOUT, RESULT_TIMEOUT, StartedCoreNode, TIMEOUTS, WAIT, add_and_build_forking_node,
    add_and_build_process_node, answer_readiness, build_staged_node,
    install_kill_on_shutdown_listener, is_process_running, poll_core_node,
    poll_core_node_with_timeout, send_node_add_and_wait, send_node_add_then_build,
    send_node_run_and_wait, send_node_run_and_wait_with_env, spawn_real_running_instance,
    spawn_real_stuck_instance, start_core_node_with_mock_messenger,
    start_core_node_with_real_messenger, wait_for_forked_grandchildren,
    wait_until_grandchildren_exit, wait_until_process_exits, write_peppy_json5,
};
use config::failure_kind::{FailureKindName, PeppyFailureKind};
use config::runtime::Name;
use core_node_api::ServiceRequest;
use core_node_api::encoding::{StackListRequest, StackResetRequest, StackTopicsRequest};
use node_stack::NodeStack;
use peppylib::PeppyResult;
use peppylib::core_node::transport;
use std::path::PathBuf;
use std::time::Duration;

/// How long a test waits for the answer to a stack reset: the bound of the
/// daemon on the reset, then [`WAIT`].
fn reset_timeout(started: &StartedCoreNode) -> Duration {
    core_node::stack_reset_timeout(started.node_stack.shutdown_grace().as_secs()) + WAIT
}

/// The instance id of the stack's root, which is the core node itself. A
/// reset keeps it.
fn root_instance_id(node_stack: &NodeStack) -> String {
    node_stack
        .root()
        .read()
        .instances()
        .first()
        .expect("root should have exactly one instance")
        .instance_id()
        .as_str()
        .to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listen_for_node_reset_clears_node_stack() {
    const TARGET_NODE_A_NAME: &str = "resettable_node_a";
    const TARGET_NODE_A_TAG: &str = "v1";
    const TARGET_NODE_A_INSTANCE_ID: &str = "resettable_instance_a";

    const TARGET_NODE_B_NAME: &str = "resettable_node_b";
    const TARGET_NODE_B_TAG: &str = "v2";

    let started_core_node = start_core_node_with_mock_messenger().await;
    let node_stack = started_core_node.node_stack.clone();
    let root_instance_id_before = root_instance_id(&node_stack);

    let source_dir_a = tempfile::tempdir().expect("failed to create temp source dir");
    let source_dir_b = tempfile::tempdir().expect("failed to create temp source dir");

    let peppy_json5_a = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "{TARGET_NODE_A_NAME}",
                tag: "{TARGET_NODE_A_TAG}",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                run_cmd: ["sleep", "10"]
            }
        }"#
    .replace("{TARGET_NODE_A_NAME}", TARGET_NODE_A_NAME)
    .replace("{TARGET_NODE_A_TAG}", TARGET_NODE_A_TAG);
    write_peppy_json5(source_dir_a.path(), &peppy_json5_a);

    let add_response_a = send_node_add_and_wait(
        &started_core_node.caller_handle,
        &started_core_node.core_node_name,
        source_dir_a.path(),
        GOAL_TIMEOUT,
        RESULT_TIMEOUT,
        None,
    )
    .await
    .expect("node_add should complete");

    add_response_a.completed();

    let peppy_json5_b = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "{TARGET_NODE_B_NAME}",
                tag: "{TARGET_NODE_B_TAG}",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                run_cmd: ["sleep", "10"]
            }
        }"#
    .replace("{TARGET_NODE_B_NAME}", TARGET_NODE_B_NAME)
    .replace("{TARGET_NODE_B_TAG}", TARGET_NODE_B_TAG);
    write_peppy_json5(source_dir_b.path(), &peppy_json5_b);

    let add_response_b = send_node_add_and_wait(
        &started_core_node.caller_handle,
        &started_core_node.core_node_name,
        source_dir_b.path(),
        GOAL_TIMEOUT,
        RESULT_TIMEOUT,
        None,
    )
    .await
    .expect("node_add should complete");

    add_response_b.completed();

    assert!(node_stack.contains(TARGET_NODE_A_NAME, TARGET_NODE_A_TAG));
    assert!(node_stack.contains(TARGET_NODE_B_NAME, TARGET_NODE_B_TAG));
    assert_eq!(node_stack.len(), 3, "root + two added nodes");
    build_staged_node(&started_core_node, TARGET_NODE_A_NAME, TARGET_NODE_A_TAG).await;
    build_staged_node(&started_core_node, TARGET_NODE_B_NAME, TARGET_NODE_B_TAG).await;

    let instance_id_a = Name::new(TARGET_NODE_A_INSTANCE_ID).expect("valid instance id");
    // Kept alive past the reset (not dropped, not forgotten) so that the reset,
    // not the guard's stop-on-drop, is what terminates the process.
    let running_a = spawn_real_running_instance(
        &started_core_node,
        TARGET_NODE_A_NAME,
        TARGET_NODE_A_TAG,
        &instance_id_a,
    )
    .await;
    let node_a_pid = running_a.pid;
    assert!(
        is_process_running(node_a_pid),
        "node A process {node_a_pid} should be running before reset"
    );
    let entity_a = node_stack
        .find(TARGET_NODE_A_NAME, TARGET_NODE_A_TAG)
        .expect("node A should exist in stack");
    assert_eq!(
        entity_a.read().instances().len(),
        1,
        "node A should have one instance"
    );
    drop(entity_a);

    poll_core_node(&started_core_node, &StackResetRequest::new()).await;

    assert_eq!(node_stack.len(), 1, "only root should remain");
    assert!(
        !node_stack.contains(TARGET_NODE_A_NAME, TARGET_NODE_A_TAG),
        "node A should be removed from node stack"
    );
    assert!(
        !node_stack.contains(TARGET_NODE_B_NAME, TARGET_NODE_B_TAG),
        "node B should be removed from node stack"
    );

    // The reset must terminate the running instance's process, not only drop it
    // from tracking, or the process outlives the cleared stack as an orphan.
    // `running_a` is still alive here, so the reset is the only thing that
    // could have killed it.
    wait_until_process_exits(
        node_a_pid,
        WAIT,
        &format!("node A process {node_a_pid} should be terminated by reset, not orphaned"),
    )
    .await;

    let root_after = node_stack.root();
    let root_guard = root_after.read();
    assert_eq!(
        root_guard.config().manifest.name.as_str(),
        started_core_node.core_node_name,
        "root node name should be preserved"
    );
    assert_eq!(
        root_guard.config().manifest.tag,
        started_core_node.core_node_tag,
        "root node tag should be preserved"
    );
    drop(root_guard);
    let root_instance_id_after = root_instance_id(&node_stack);
    assert_eq!(
        root_instance_id_after, root_instance_id_before,
        "root instance id should be preserved"
    );
}

/// A `stack reset` must cooperatively-then-force terminate the running stack's
/// processes, not orphan them. This node ignores the cooperative
/// `SHUTDOWN_SERVICE` (a "stuck" instance) and forks two grandchildren in its
/// process group, so the reset must time out the graceful phase and SIGKILL the
/// whole group. Mirrors `teardown_all_instances`'s force-kill test, but drives
/// it through the `node_reset` request path that backs `peppy stack reset`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_reset_force_kills_whole_process_group() {
    const NODE_NAME: &str = "reset_doomed_node";
    const NODE_TAG: &str = "v1";
    const INSTANCE_ID: &str = "reset_doomed_instance";

    let started_core_node = start_core_node_with_mock_messenger().await;
    let node_stack = started_core_node.node_stack.clone();

    let _source_dir = add_and_build_forking_node(&started_core_node, NODE_NAME, NODE_TAG).await;

    let instance_id = Name::new(INSTANCE_ID).expect("valid instance id");
    // "stuck": never answers SHUTDOWN_SERVICE, so the reset must force-kill.
    let running =
        spawn_real_stuck_instance(&started_core_node, NODE_NAME, NODE_TAG, &instance_id).await;
    let node_pid = running.pid;
    // Keep `running` in scope: the reset is what kills the process group, but
    // its Drop stays as a teardown fallback if an assertion panics first. On the
    // success path the reset already reaped everything, so the guard's
    // stop-on-drop is a harmless no-op.

    let grandchildren = wait_for_forked_grandchildren(node_pid).await;
    assert!(
        is_process_running(node_pid),
        "node process {node_pid} should be running before reset"
    );
    for &gc in &grandchildren {
        assert!(
            is_process_running(gc),
            "grandchild {gc} should be running before reset"
        );
    }

    // The reset request waits out the stuck node's cooperative window, then
    // force-kills its group, within the bound of the daemon on a reset.
    poll_core_node_with_timeout(
        &started_core_node,
        &StackResetRequest::new(),
        reset_timeout(&started_core_node),
    )
    .await;

    assert_eq!(node_stack.len(), 1, "only root should remain after reset");

    // The node and every grandchild must be gone, with no orphans left behind.
    wait_until_process_exits(
        node_pid,
        WAIT,
        &format!("node process {node_pid} should be gone after reset"),
    )
    .await;
    wait_until_grandchildren_exit(&grandchildren, "reset").await;

    // The root/core node, which is this test process, must be untouched.
    assert!(
        is_process_running(std::process::id()),
        "reset must never kill the root/core node (the daemon itself)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listen_for_node_reset_is_idempotent() {
    let started_core_node = start_core_node_with_mock_messenger().await;
    let node_stack = started_core_node.node_stack.clone();
    assert_eq!(node_stack.len(), 1, "only root should exist initially");

    let root_instance_id_before = root_instance_id(&node_stack);

    poll_core_node(&started_core_node, &StackResetRequest::new()).await;

    assert_eq!(node_stack.len(), 1, "only root should remain after reset");

    let root_instance_id_after = root_instance_id(&node_stack);
    assert_eq!(
        root_instance_id_after, root_instance_id_before,
        "root instance id should be preserved"
    );
}

/// A service that runs no daemon calls the daemon with a key that a boot
/// credential of its own endorses. The daemon answers what it reads, and
/// refuses the reset of the stack.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_without_a_daemon_reads_the_stack_and_does_not_reset_it() {
    const BRIDGE: &str = "project_bridge";
    const BRIDGE_INSTANCE: &str = "bridge_inst";

    async fn call<R: ServiceRequest>(
        started: &StartedCoreNode,
        request: &R,
    ) -> PeppyResult<R::Response> {
        transport::poll(
            request,
            &started.remote_handle_as(BRIDGE, BRIDGE_INSTANCE),
            BRIDGE,
            BRIDGE_INSTANCE,
            &started.core_node_name,
            WAIT,
        )
        .await
    }

    let started = start_core_node_with_mock_messenger().await;
    call(&started, &StackListRequest::new())
        .await
        .expect("the daemon lists its stack");
    call(&started, &StackTopicsRequest::new())
        .await
        .expect("the daemon reports its topics");

    let error = call(&started, &StackResetRequest::new())
        .await
        .expect_err("the daemon refuses the reset");
    let failure = error.failure().expect("the daemon answers with a failure");
    assert_eq!(
        failure.kind(),
        &FailureKindName::from(PeppyFailureKind::Rejected)
    );
    assert!(
        failure
            .message()
            .contains("raw call `stack_reset` from `bridge_inst` of `project_bridge`"),
        "{}",
        failure.message()
    );
}

/// `stack reset` of a node that has a LIVE exit watcher (started through the
/// real `node_run` path) must clear the stack to the root and remove the
/// instance from every lifecycle state, and the teardown force-kill must never
/// be recorded as a crash. The reset teardown claims each instance
/// (`mark_stopping`, via `collect_doomed_instances`) before signaling it, so its
/// watcher leaves removal to the teardown rather than relabeling the kill -
/// exactly the claim the launch/relaunch teardown shares. The other reset tests
/// drive instances spawned without a watcher, so this is the one that exercises
/// the watcher-versus-teardown interaction end to end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_reset_with_live_exit_watcher_clears_without_recording_a_crash() {
    const TARGET_NODE_NAME: &str = "watched_resettable_node";
    const TARGET_NODE_TAG: &str = "v1";
    const TARGET_INSTANCE_ID: &str = "watched_resettable_instance";

    let started = start_core_node_with_mock_messenger().await;

    let peppy_json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "{TARGET_NODE_NAME}",
                tag: "{TARGET_NODE_TAG}",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                run_cmd: ["sleep", "300"]
            }
        }"#
    .replace("{TARGET_NODE_NAME}", TARGET_NODE_NAME)
    .replace("{TARGET_NODE_TAG}", TARGET_NODE_TAG);
    let source_dir = tempfile::tempdir().expect("failed to create temp source dir");
    write_peppy_json5(source_dir.path(), &peppy_json5);

    send_node_add_then_build(
        &started.caller_handle,
        &started.core_node_name,
        source_dir.path(),
    )
    .await
    .expect("node_add should succeed");

    // Mocks satisfy the readiness gate so the real node_run path commits the
    // instance and spawns its exit watcher.
    let _responders = answer_readiness(&started, TARGET_NODE_NAME, TARGET_INSTANCE_ID).await;

    let instance_plan = common::default_instance_plan(TARGET_INSTANCE_ID);
    let start_response = send_node_run_and_wait(
        &started.caller_handle,
        &started.core_node_name,
        instance_plan,
        TARGET_NODE_NAME,
        TARGET_NODE_TAG,
        &TIMEOUTS,
        None,
    )
    .await
    .expect("node_run action should complete");
    let pid = start_response
        .end
        .completed()
        .pid
        .expect("should have a PID on success");
    let instance_id = Name::new(TARGET_INSTANCE_ID).expect("valid instance id");

    // Bridge the cooperative shutdown to a real kill so the reset completes fast
    // instead of waiting out the force-kill deadline; the kill lands strictly
    // after the teardown's `mark_stopping` claim.
    let _kill_on_shutdown =
        install_kill_on_shutdown_listener(&started, TARGET_NODE_NAME, &instance_id, pid).await;

    poll_core_node_with_timeout(&started, &StackResetRequest::new(), reset_timeout(&started)).await;

    assert_eq!(
        started.node_stack.len(),
        1,
        "only the root should remain after reset"
    );
    wait_until_process_exits(pid, WAIT, "node process should be gone after reset").await;

    // The instance is removed from EVERY state, not left as a terminal record.
    assert!(
        started
            .node_stack
            .instance_state(instance_id.as_str())
            .is_none(),
        "the reset instance must be fully removed, not lingering as a terminal state"
    );

    // The teardown claim made the watcher leave the kill alone, so no crash was
    // recorded for this instance. A regression that dropped the claim from
    // `collect_doomed_instances` would let the watcher relabel the force-kill as
    // `failed` in the stack log.
    let log_content = common::stack_log(&started);
    assert!(
        !log_content
            .lines()
            .any(|line| line.contains(TARGET_INSTANCE_ID) && line.contains("failed")),
        "a reset teardown must never be recorded as a crash, got:
{log_content}"
    );
}

/// The environment variable that makes this test binary the node of
/// [`setup_budget_test_node`], with the role it plays. The daemon passes it
/// to the instance it starts; a plain run of the suite leaves it unset.
const TEST_NODE_ROLE_VAR: &str = "SETUP_BUDGET_TEST_NODE_ROLE";
/// The file the test node's shutdown hook writes.
const TEST_NODE_MARKER_VAR: &str = "SETUP_BUDGET_TEST_NODE_MARKER";
/// The role of a node whose setup registers a shutdown hook, then waits
/// until the node is stopped.
const SETUP_WAITS_UNTIL_STOPPED: &str = "setup_waits_until_stopped";
/// What the shutdown hook of the test node writes.
const SHUTDOWN_HOOK_MARK: &str = "the shutdown hook ran";

/// A real peppylib node: this test binary, which the daemon starts again with
/// [`TEST_NODE_ROLE_VAR`] set and this test alone selected (see
/// [`test_node_run_cmd`]). Its setup registers a shutdown hook that writes
/// the marker, then waits until the node is stopped. Without the variable,
/// as in every plain run of the suite, it does nothing.
#[test]
fn setup_budget_test_node() {
    let Ok(role) = std::env::var(TEST_NODE_ROLE_VAR) else {
        return;
    };
    assert_eq!(role, SETUP_WAITS_UNTIL_STOPPED);
    let marker = PathBuf::from(std::env::var(TEST_NODE_MARKER_VAR).expect("the marker path"));
    let manifest = config::node::NodeConfigParser::from_content(
        r#"{
            peppy_schema: "node/v1",
            manifest: { name: "setup_waits", tag: "v1", description: ["A test node."] },
            execution: { language: "rust", run_cmd: ["setup_waits"] },
        }"#,
    )
    .expect("the test node's manifest parses");
    peppylib::runtime::NodeBuilder::<serde_json::Value>::new()
        .with_manifest(manifest)
        .run(async move |_parameters, node_runner| {
            node_runner.on_shutdown(async move {
                std::fs::write(&marker, SHUTDOWN_HOOK_MARK).expect("write the marker");
            });
            std::future::pending::<()>().await;
            Ok(())
        })
        .expect("the test node runs until it is stopped");
}

/// The `run_cmd` that starts [`setup_budget_test_node`].
fn test_node_run_cmd() -> Vec<String> {
    let test_binary = std::env::current_exe().expect("the path of this test binary");
    vec![
        test_binary.display().to_string(),
        "setup_budget_test_node".to_owned(),
        "--exact".to_owned(),
        "--nocapture".to_owned(),
        "--test-threads".to_owned(),
        "1".to_owned(),
    ]
}

/// The pid of the one instance of `name:tag`, once the daemon spawned it.
fn starting_pid(node_stack: &NodeStack, name: &str, tag: &str) -> Option<u32> {
    let handle = node_stack.find(name, tag)?;
    handle
        .read()
        .instances()
        .first()
        .and_then(node_stack::TrackedNodeInstance::pid)
}

/// A stack reset that cancels a start after the instance answered ready
/// stops it through its shutdown request, the way `peppy node stop` stops a
/// running instance, and waits for that stop: the node's shutdown hook has
/// run once the reset answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_stopped_by_a_reset_runs_the_node_s_shutdown_hook() {
    const NODE_NAME: &str = "setup_waits_node";
    const NODE_TAG: &str = "v1";
    const INSTANCE_ID: &str = "setup_waits_instance";

    let started = start_core_node_with_real_messenger().await;
    let run_cmd = test_node_run_cmd();
    let run_cmd: Vec<&str> = run_cmd.iter().map(String::as_str).collect();
    let _source = add_and_build_process_node(&started, NODE_NAME, NODE_TAG, &run_cmd).await;

    let marker_dir = tempfile::tempdir().expect("marker dir");
    let marker = marker_dir.path().join("shutdown_hook");
    let (feedback_tx, mut feedback_rx) = tokio::sync::mpsc::unbounded_channel();
    let start = tokio::spawn({
        let caller = started.caller_handle.clone();
        let core_node_name = started.core_node_name.clone();
        let env_vars = vec![
            (
                TEST_NODE_ROLE_VAR.to_owned(),
                SETUP_WAITS_UNTIL_STOPPED.to_owned(),
            ),
            (
                TEST_NODE_MARKER_VAR.to_owned(),
                marker.display().to_string(),
            ),
        ];
        async move {
            send_node_run_and_wait_with_env(
                &caller,
                &core_node_name,
                common::default_instance_plan(INSTANCE_ID),
                NODE_NAME,
                NODE_TAG,
                &TIMEOUTS,
                Some(feedback_tx),
                env_vars,
            )
            .await
        }
    });

    // The daemon reports the ready signal of the instance; from then on the
    // start waits for a setup that waits until it is stopped.
    let ready_line = format!("`{INSTANCE_ID}` is ready");
    tokio::time::timeout(WAIT, async {
        while let Some(feedback) = feedback_rx.recv().await {
            if feedback.line.contains(&ready_line) {
                return;
            }
        }
        panic!("the start ended before the instance answered ready");
    })
    .await
    .expect("the instance should answer ready");
    let pid = starting_pid(&started.node_stack, NODE_NAME, NODE_TAG)
        .expect("the starting instance has a process");
    assert!(
        !marker.exists(),
        "the setup still waits, and the hook has not run"
    );

    poll_core_node_with_timeout(&started, &StackResetRequest::new(), reset_timeout(&started)).await;

    assert_eq!(
        std::fs::read_to_string(&marker).expect("the shutdown hook should have left its marker"),
        SHUTDOWN_HOOK_MARK
    );
    let start = start
        .await
        .expect("the start task should not panic")
        .expect("the start should complete");
    assert_eq!(
        start.end.cancel_reason(),
        "cancelled by a stack reset",
        "the reset cancels the start"
    );
    assert!(
        !is_process_running(pid),
        "the instance's process is gone once the reset answers"
    );
}
