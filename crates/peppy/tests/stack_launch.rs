use config::node::Toolchain;
use peppy::test_support::{
    CACHED_BUILD_REUSE_PREFIX, InstanceLifetime, LogCapture, ServeCommandEmulation,
    override_build_cmd, override_run_cmd, override_run_cmd_silent,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use config::consts::NODE_CONFIG_FILE;
use config::failure_kind::PeppyFailureKind;
use core_node_api::NodeStage;
use daemon_config::launcher::{LaunchVariable, hosted_brain};
use peppy::commands::Command;
use peppy::commands::node::{NodeCommand, NodeCommands};
use peppy::commands::stack::{
    LaunchWords, LauncherArgs, LauncherResolver, StackCommand, StackCommands, StackTimeouts,
    parse_selections, resolve_rendered, write_selection_records,
};
use peppy::context::AppContext;
use peppylib::MessengerHandle;
use peppylib::messaging::CoreNodePresenceMessenger;
use peppylib::services::shutdown::listen_for_shutdown;

use super::common::{
    assert_daemon_failure, build_count, build_logs_for, built_artifacts_for, counting_build_cmd,
    emulate_cooperative_shutdown, emulate_node_services, emulate_pairing_node_services,
    emulate_startup_services, install_node_manifest, launcher_args, node_add_command,
    read_daemon_git_hash, record_of_a_lone_resolve, register_repo_caches, selection_records,
    serve_app_context, stack_graph, test_node_target, timeouts, write_minimal_node_config,
    write_node_config_for_helper,
};

/// The producer that a contract slot is bound to: the instance, at the slot of
/// `implements` that offers the contract.
fn producer_at(
    core_node: &str,
    instance_id: &str,
    implements: &str,
) -> config::runtime::ProducerRef {
    config::runtime::ProducerRef::new(core_node, instance_id)
        .at(implements.parse().expect("an endpoint"))
}

/// The `run_cmd` of an emulated node that snapshots the boot config the
/// daemon handed it (the file `PEPPY_RUNTIME_CONFIG` names) to `dump`, then
/// keeps alive until `instances` drops.
fn runtime_config_dumping_run_cmd(dump: &Path, instances: &InstanceLifetime) -> Vec<String> {
    vec![
        "sh".to_string(),
        "-c".to_string(),
        format!(
            "cp \"$PEPPY_RUNTIME_CONFIG\" \"{}\" && {}",
            dump.display(),
            instances.keep_alive_script(),
        ),
    ]
}

/// Polls the snapshots of [`runtime_config_dumping_run_cmd`] until each of
/// them parses, for at most 5 s. The node's `sh` copies its boot config
/// concurrently with the test, and a plain `cp` can expose a partial file, so
/// a dump that does not parse yet counts as not written. A dump still missing
/// at the deadline stays `None`, so a caller can stop its instances before it
/// fails on it through [`expect_runtime_config`].
async fn read_runtime_config_dumps<const N: usize>(
    dumps: [&Path; N],
) -> [Option<config::runtime::RuntimeConfig>; N] {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut configs: [Option<config::runtime::RuntimeConfig>; N] = std::array::from_fn(|_| None);
    while Instant::now() < deadline {
        for (dump, config) in dumps.iter().zip(configs.iter_mut()) {
            if config.is_none()
                && let Ok(content) = fs::read_to_string(dump)
                && let Ok(parsed) = json5::from_str::<config::runtime::RuntimeConfig>(&content)
            {
                *config = Some(parsed);
            }
        }
        if configs.iter().all(Option::is_some) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    configs
}

/// The boot config [`read_runtime_config_dumps`] read from the dump at `path`,
/// or a panic that names the node by `label` when it never appeared or parsed.
fn expect_runtime_config(
    dump: Option<config::runtime::RuntimeConfig>,
    label: &str,
    path: &Path,
) -> config::runtime::RuntimeConfig {
    dump.unwrap_or_else(|| {
        panic!(
            "{label} runtime config dump never appeared / parsed at {}",
            path.display()
        )
    })
}

/// The per-boot instance id of the daemon that `serve` runs, read from its
/// presence token. A presence read can miss a live token under load, so this
/// reads again until the token is listed, for at most 5 s.
async fn daemon_instance_id(serve: &ServeCommandEmulation) -> String {
    let messenger = MessengerHandle::from_shared(serve.messenger());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let claims = CoreNodePresenceMessenger::list_live(
            &messenger,
            Some(serve.core_node_name()),
            CoreNodePresenceMessenger::LIST_TIMEOUT,
        )
        .await
        .expect("the presence read should succeed");
        if let [claim] = claims.as_slice() {
            return claim.instance_id.clone();
        }
        assert!(
            claims.is_empty() && Instant::now() < deadline,
            "the daemon should hold exactly one presence token, got {claims:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Ends a test's instances once nothing reads them any more. Dropping
/// `instances` first ends every keep-alive, so each Stop finds an
/// already-exited process instead of waiting out the daemon's force-kill
/// grace. A failed Stop is ignored: this is teardown.
fn end_instances(instances: InstanceLifetime, ctx: &Arc<AppContext>, instance_ids: &[&str]) {
    drop(instances);
    for instance_id in instance_ids {
        let _ = NodeCommand {
            command: NodeCommands::Stop {
                instance_id: instance_id.to_string(),
            },
        }
        .execute(ctx);
    }
}

/// Stages a checked-in hub fixture node into a temp nodes directory, ready for
/// [`register_repo_caches`].
///
/// The fixture is parsed into a [`config::node::NodeConfig`], its `execution`
/// block is replaced with the harness conventions, and the config is
/// re-serialized, so the staged manifest carries the fixture's values but not
/// its comments or formatting. `execution` is replaced because a fixture cannot
/// name a run command that outlives the test (the keep-alive path is created
/// per run) and these tests never build a container.
fn stage_hub_fixture_node(
    nodes_directory: &Path,
    fixture_name: &str,
    git_hash: &str,
    run_cmd: &[String],
) -> PathBuf {
    let fixture_path = Path::new("tests/fixtures/hub/nodes")
        .join(fixture_name)
        .join(NODE_CONFIG_FILE);
    let source = fs::read_to_string(&fixture_path).unwrap_or_else(|e| {
        panic!(
            "hub fixture {} should be readable: {e}",
            fixture_path.display()
        )
    });
    let mut node_config: config::node::NodeConfig =
        json5::from_str(&source).expect("hub fixture should parse as a node manifest");
    node_config.execution.build_cmd = None;
    node_config.execution.run_cmd = Some(run_cmd.to_vec());

    install_node_manifest(
        nodes_directory,
        fixture_name,
        git_hash,
        &json5::to_string(&node_config).expect("staged manifest should serialize"),
    )
}

/// Copies checked-in hub pairing and contract documents into a repo directory,
/// so a test can seed exactly the documents its fixtures reference.
fn stage_hub_docs(repo_dir: &Path, pairings: &[&str], contracts: &[&str]) {
    for (kind, names) in [("pairings", pairings), ("contracts", contracts)] {
        for name in names {
            let file = format!("{name}.json5");
            let source = Path::new("tests/fixtures/hub").join(kind).join(&file);
            fs::copy(&source, repo_dir.join(&file))
                .unwrap_or_else(|e| panic!("hub doc {} should copy: {e}", source.display()));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_launch_command_succeeds() {
    let serve = ServeCommandEmulation::with_mock()
        .await
        .expect("failed to create serve emulation");
    let shared_messenger = serve.messenger();
    let core_node_name = serve.core_node_name().to_string();
    assert!(
        !core_node_name.is_empty(),
        "core_node_name should not be empty"
    );

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let node_a_name = "launch_succeed_node_a";
    let node_b_name = "launch_succeed_node_b";
    let node_tag = "v1";
    let git_hash = read_daemon_git_hash(serve.daemon_state_path());
    let node_a_path = write_minimal_node_config(
        nodes_dir.path(),
        node_a_name,
        node_tag,
        &git_hash,
        &["sh", "-c", "exit 0"],
    );

    let ctx = serve_app_context(&serve, nodes_dir.path());

    let log_capture = LogCapture::new();
    let _guard = log_capture.install();

    node_add_command(&node_a_path)
        .execute(&ctx)
        .expect("node add command should succeed");

    NodeCommand {
        command: NodeCommands::Init {
            node_name: peppy::commands::node::NodeName::new(node_b_name).expect("valid node name"),
            description: config::description::Description::new("A test node.").unwrap(),
            to_dir: None,
            toolchain: Toolchain::Cargo,
            with_container: false,
        },
    }
    .execute(&ctx)
    .expect("node init command should succeed");

    let node_b_path = nodes_dir.path().join(node_b_name);
    let node_b_peppy_json5_path = node_b_path.join(NODE_CONFIG_FILE);
    // The launched instance has to survive the post-launch
    // `instance_count() == 1` check and the explicit stop that follows, so tie
    // it to the test instead of a fixed `sleep`.
    let instances = InstanceLifetime::new();
    peppy::test_support::override_run_cmd_while(&node_b_peppy_json5_path, &instances.sentinel());

    let messenger_handle = ctx
        .messenger_handle()
        .expect("messenger handle should be available");

    let graph = stack_graph(messenger_handle, &core_node_name).await;

    assert!(
        graph
            .nodes
            .iter()
            .any(|n| n.label().contains(&format!("{node_a_name}:{node_tag}"))),
        "graph should contain node_a before launch. Got: {:?}",
        graph
            .nodes
            .iter()
            .map(core_node_api::SerializedNode::label)
            .collect::<Vec<_>>()
    );

    let instance_id = "node_b_instance";
    let node_messenger = MessengerHandle::from_shared(Arc::clone(&shared_messenger));
    emulate_startup_services(&node_messenger, &core_node_name, node_b_name, instance_id).await;
    let (_node_shutdown_handle, node_shutdown_rx) = listen_for_shutdown(
        &node_messenger,
        &core_node_name,
        instance_id,
        test_node_target(node_b_name),
    )
    .await
    .expect("node shutdown service should start");

    // Model a node that actually exits when asked: end the keep-alive as soon
    // as the cooperative shutdown request arrives. Without this the process
    // would sit there until the daemon's force-kill grace elapsed, adding the
    // whole grace period to the stop below.
    tokio::spawn(async move {
        let _ = node_shutdown_rx.await;
        drop(instances);
    });

    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = format!(
        r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {{
                    source: {{ name: "{node_b_name}:{node_tag}" }},
                    instances: [{{ instance_id: "{instance_id}" }}]
                }}
            ]
        }}"#
    );
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");
    register_repo_caches(serve.temp_dir(), &[(node_b_name, node_tag, &node_b_path)]);

    StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(3600))),
    }
    .execute(&ctx)
    .expect("launch command should succeed");

    // Nothing in this stack declares an endpoint, so the launch prints no
    // endpoint block.
    let launch_logs = log_capture.logs();
    assert!(
        launch_logs.contains("Launch completed successfully"),
        "{launch_logs}"
    );
    assert!(
        !launch_logs.contains("Web pages:") && !launch_logs.contains("MCP endpoints:"),
        "a stack whose nodes declare no endpoint prints no block:\n{launch_logs}"
    );

    let graph = stack_graph(messenger_handle, &core_node_name).await;

    assert!(
        !graph
            .nodes
            .iter()
            .any(|n| n.label().contains(&format!("{node_a_name}:{node_tag}"))),
        "graph should not contain node_a after launch. Got: {:?}",
        graph
            .nodes
            .iter()
            .map(core_node_api::SerializedNode::label)
            .collect::<Vec<_>>()
    );

    let node_b = graph.find_node(node_b_name, node_tag).unwrap_or_else(|| {
        panic!(
            "graph should contain node_b after launch. Got: {:?}",
            graph
                .nodes
                .iter()
                .map(core_node_api::SerializedNode::label)
                .collect::<Vec<_>>()
        )
    });
    assert_eq!(
        node_b.instance_count(),
        1,
        "graph should contain node_b with 1 instance after launch. Got: {:?}",
        graph
            .nodes
            .iter()
            .map(|n| (n.label(), n.instance_count()))
            .collect::<Vec<_>>()
    );

    NodeCommand {
        command: NodeCommands::Stop {
            instance_id: instance_id.to_string(),
        },
    }
    .execute(&ctx)
    .expect("node stop command should succeed");

    let graph = stack_graph(messenger_handle, &core_node_name).await;

    let node_b = graph.find_node(node_b_name, node_tag).unwrap_or_else(|| {
        panic!(
            "graph should contain node_b after stop. Got: {:?}",
            graph
                .nodes
                .iter()
                .map(core_node_api::SerializedNode::label)
                .collect::<Vec<_>>()
        )
    });
    assert_eq!(
        node_b.instance_count(),
        0,
        "graph should contain node_b with 0 instances after stop. Got: {:?}",
        graph
            .nodes
            .iter()
            .map(|n| (n.label(), n.instance_count()))
            .collect::<Vec<_>>()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_launch_fails_when_a_node_never_becomes_healthy_and_clears_the_stack() {
    let serve = ServeCommandEmulation::with_mock()
        .await
        .expect("failed to create serve emulation");
    let core_node_name = serve.core_node_name().to_string();
    assert!(
        !core_node_name.is_empty(),
        "core_node_name should not be empty"
    );

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let node_a_name = "launch_node_a";
    let node_b_name = "launch_node_b";
    let node_tag = "v1";
    let git_hash = read_daemon_git_hash(serve.daemon_state_path());
    let node_a_path = write_minimal_node_config(
        nodes_dir.path(),
        node_a_name,
        node_tag,
        &git_hash,
        &["sh", "-c", "exit 0"],
    );
    let node_b_path = write_minimal_node_config(
        nodes_dir.path(),
        node_b_name,
        node_tag,
        &git_hash,
        &["sh", "-c", "exit 0"],
    );

    let ctx = serve_app_context(&serve, nodes_dir.path());

    let log_capture = LogCapture::new();
    let _guard = log_capture.install();

    node_add_command(&node_a_path)
        .execute(&ctx)
        .expect("node add command should succeed");

    let messenger_handle = ctx
        .messenger_handle()
        .expect("messenger handle should be available");

    let graph = stack_graph(messenger_handle, &core_node_name).await;

    assert!(
        graph
            .nodes
            .iter()
            .any(|n| n.label().contains(&format!("{node_a_name}:{node_tag}"))),
        "graph should contain node_a before launch. Got: {:?}",
        graph
            .nodes
            .iter()
            .map(core_node_api::SerializedNode::label)
            .collect::<Vec<_>>()
    );

    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = format!(
        r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {{
                    source: {{ name: "{node_b_name}:{node_tag}" }},
                    instances: [{{ instance_id: "node_b_instance" }}]
                }}
            ]
        }}"#
    );
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");
    register_repo_caches(serve.temp_dir(), &[(node_b_name, node_tag, &node_b_path)]);

    let launch_result = StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(3600))),
    }
    .execute(&ctx);

    assert!(
        launch_result.is_err(),
        "launch command should fail because the launched node never becomes healthy"
    );

    let graph = stack_graph(messenger_handle, &core_node_name).await;

    // A launch replaces the whole stack, tearing it down at the clear step,
    // so a failed launch leaves a clean stack with only the root core node.
    // node_a is not rolled back; it is torn down along with the partial new
    // stack. This mirrors the core-node-internal contract test
    // listen_for_launch_configuration_fails_when_one_node_never_becomes_healthy_and_clears_stack.
    assert!(
        !graph
            .nodes
            .iter()
            .any(|n| n.label().contains(&format!("{node_a_name}:{node_tag}"))),
        "node_a should be torn down by the failed launch, not restored. Got: {:?}",
        graph
            .nodes
            .iter()
            .map(core_node_api::SerializedNode::label)
            .collect::<Vec<_>>()
    );

    assert!(
        !graph
            .nodes
            .iter()
            .any(|n| n.label().contains(&format!("{node_b_name}:{node_tag}"))),
        "node_b should not be present after a failed launch. Got: {:?}",
        graph
            .nodes
            .iter()
            .map(core_node_api::SerializedNode::label)
            .collect::<Vec<_>>()
    );

    assert_eq!(
        graph.nodes.len(),
        1,
        "only the root core node should remain after a failed launch. Got: {:?}",
        graph
            .nodes
            .iter()
            .map(core_node_api::SerializedNode::label)
            .collect::<Vec<_>>()
    );
}

/// The daemon, the context and the `node init`-scaffolded `node_b` that the
/// timeout and build-failure tests launch.
struct TimeoutTestHarness {
    ctx: Arc<AppContext>,
    node_b_name: &'static str,
    node_b_path: PathBuf,
    launcher_path: PathBuf,
    node_b_peppy_json5: PathBuf,
    serve: ServeCommandEmulation,
    // Declared last so it drops last: the nodes dir is removed only after `ctx`
    // and the serve emulation have torn down. Held (not `.keep()`-leaked) so the
    // directory does not survive between test runs.
    _nodes_dir: tempfile::TempDir,
}

/// Scaffolds `node_b` with `node init` and writes a launcher that deploys one
/// instance of it, so the caller can `override_*_cmd` before the launch. A
/// failure reaches the caller through the `Result` of `StackCommand::execute`,
/// so the setup installs no `LogCapture`.
async fn setup_timeout_test(node_b_name: &'static str) -> TimeoutTestHarness {
    let serve = ServeCommandEmulation::with_mock()
        .await
        .expect("failed to create serve emulation");
    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    // Keep an owned copy of the path for building the config below; the `TempDir`
    // guard itself is moved into the harness (see `_nodes_dir`) so the directory
    // is reclaimed when the test ends instead of leaking across runs.
    let nodes_dir_path = nodes_dir.path().to_path_buf();

    let ctx = serve_app_context(&serve, &nodes_dir_path);

    NodeCommand {
        command: NodeCommands::Init {
            node_name: peppy::commands::node::NodeName::new(node_b_name).expect("valid node name"),
            description: config::description::Description::new("A test node.").unwrap(),
            to_dir: None,
            toolchain: Toolchain::Cargo,
            with_container: false,
        },
    }
    .execute(&ctx)
    .expect("node init command should succeed");

    let node_b_path = nodes_dir_path.join(node_b_name);
    let node_b_peppy_json5 = node_b_path.join(NODE_CONFIG_FILE);
    let launcher_path = nodes_dir_path.join("peppy_launcher.json5");
    let launcher_json5 = format!(
        r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {{
                    source: {{ name: "{node_b_name}:v1" }},
                    instances: [{{ instance_id: "node_b_instance" }}]
                }}
            ]
        }}"#
    );
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");

    TimeoutTestHarness {
        ctx,
        node_b_name,
        node_b_path,
        launcher_path,
        node_b_peppy_json5,
        serve,
        _nodes_dir: nodes_dir,
    }
}

impl TimeoutTestHarness {
    /// Registers `node_b` in the daemon's node cache. Called by each test
    /// after its `override_*` edit so the recorded fingerprint matches the
    /// bytes the launch materializes.
    fn register_caches(&self) {
        register_repo_caches(
            self.serve.temp_dir(),
            &[(self.node_b_name, "v1", &self.node_b_path)],
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_launch_fails_when_the_build_idle_timeout_is_hit() {
    let harness = setup_timeout_test("build_idle_node_b").await;

    override_build_cmd(
        &harness.node_b_peppy_json5,
        vec!["sh".to_string(), "-c".to_string(), "sleep 30".to_string()],
    );
    harness.register_caches();

    let started = Instant::now();
    let result = StackCommand {
        command: StackCommands::Launch(LauncherArgs {
            timeouts: StackTimeouts {
                node_build_idle_timeout_secs: 1,
                ..timeouts(None)
            },
            ..launcher_args(harness.launcher_path.clone(), None)
        }),
    }
    .execute(&harness.ctx);

    let elapsed = started.elapsed();
    let err_msg = result
        .expect_err("launch should fail when build idle timeout fires")
        .to_string();
    assert!(
        elapsed >= Duration::from_secs(1),
        "build idle timeout (1s) cannot fire earlier than its configured duration; took {elapsed:?}",
    );
    assert!(
        elapsed < Duration::from_secs(20),
        "launch should fail in well under 30s; took {elapsed:?}",
    );
    assert!(
        err_msg.contains("timeout") && err_msg.contains("build"),
        "error message should mention 'timeout' and 'build' on build idle failure. Got: {err_msg}",
    );
    assert_daemon_failure(&err_msg, PeppyFailureKind::Timeout, "build");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_launch_fails_when_the_run_idle_timeout_is_hit() {
    let harness = setup_timeout_test("run_idle_node_b").await;

    // Silent run command that never produces output and never becomes ready.
    override_run_cmd_silent(&harness.node_b_peppy_json5);
    harness.register_caches();

    let started = Instant::now();
    let result = StackCommand {
        command: StackCommands::Launch(LauncherArgs {
            timeouts: StackTimeouts {
                node_run_idle_timeout_secs: 1,
                ..timeouts(None)
            },
            ..launcher_args(harness.launcher_path.clone(), None)
        }),
    }
    .execute(&harness.ctx);

    let elapsed = started.elapsed();
    let err_msg = result
        .expect_err("launch should fail when run idle timeout fires")
        .to_string();
    assert!(
        elapsed >= Duration::from_secs(1),
        "run idle timeout (1s) cannot fire earlier than its configured duration; took {elapsed:?}",
    );
    assert!(
        elapsed < Duration::from_secs(20),
        "launch should fail in well under 30s; took {elapsed:?}",
    );
    assert!(
        err_msg.contains("timeout") && err_msg.contains("run"),
        "error message should mention 'timeout' and 'run' on run idle failure. Got: {err_msg}",
    );
    assert_daemon_failure(&err_msg, PeppyFailureKind::Timeout, "run");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_launch_fails_when_the_max_timeout_is_hit() {
    let harness = setup_timeout_test("max_timeout_node_b").await;

    // Continuous output for ~10s so idle never fires, but `max_timeout_secs=2` does.
    // POSIX-portable shell loop (`seq` is bash-only).
    override_build_cmd(
        &harness.node_b_peppy_json5,
        vec![
            "sh".to_string(),
            "-c".to_string(),
            "i=0; while [ $i -lt 50 ]; do echo step-$i; i=$((i+1)); sleep 0.2; done".to_string(),
        ],
    );
    harness.register_caches();

    let started = Instant::now();
    let result = StackCommand {
        command: StackCommands::Launch(launcher_args(harness.launcher_path.clone(), Some(2))),
    }
    .execute(&harness.ctx);

    let elapsed = started.elapsed();
    let err_msg = result
        .expect_err("launch should fail when max launch timeout fires")
        .to_string();
    assert!(
        elapsed >= Duration::from_secs(2),
        "max timeout (2s) cannot fire earlier than its configured duration; took {elapsed:?}",
    );
    assert!(
        elapsed < Duration::from_secs(20),
        "launch should fail in well under 30s; took {elapsed:?}",
    );
    assert!(
        err_msg.contains("timeout") && err_msg.contains("max"),
        "error message should mention 'timeout' and 'max' on max launch failure. Got: {err_msg}",
    );
    assert_daemon_failure(&err_msg, PeppyFailureKind::Timeout, "max");
}

/// The launcher's `links` entry reaches the consumer's runtime config as a
/// slot binding stamped with the daemon's core node, and the producer carries
/// no slot binding. Both runtime configs name the per-boot instance id of the
/// daemon, which its presence token carries. Each dummy `sh` `run_cmd` copies the
/// file that `PEPPY_RUNTIME_CONFIG` names to a dump the test parses.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stack_launch_binds_the_consumer_slot_from_launcher_links() {
    // Instances must stay in the stack until the assertions below have read
    // them; a fixed `sleep` would make that a race against machine load.
    let instances = InstanceLifetime::new();
    let serve = ServeCommandEmulation::with_honez()
        .await
        .expect("failed to create honez serve emulation");
    let core_node_name = serve.core_node_name().to_string();
    assert!(
        !core_node_name.is_empty(),
        "core_node_name should not be empty"
    );

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let dump_dir = tempfile::tempdir().expect("failed to create temp dump directory");
    let producer_dump = dump_dir.path().join("producer.json5");
    let consumer_dump = dump_dir.path().join("consumer.json5");

    let producer_name = "binding_producer";
    let consumer_name = "binding_consumer";
    let node_tag = "v1";
    let producer_instance_id = "binding_prod_inst";
    let consumer_instance_id = "binding_cons_inst";
    let link_id = "main";
    let git_hash = read_daemon_git_hash(serve.daemon_state_path());

    // Each instance's run_cmd snapshots its own boot config to a test-owned
    // dump location and keeps alive until the test has read it.
    let producer_run_cmd = runtime_config_dumping_run_cmd(&producer_dump, &instances);
    let producer_path = write_node_config_for_helper(
        nodes_dir.path(),
        producer_name,
        node_tag,
        &git_hash,
        &producer_run_cmd,
        None,
        None,
        None,
    );

    let consumer_run_cmd = runtime_config_dumping_run_cmd(&consumer_dump, &instances);
    let consumer_depends_on = format!(
        r#"{{ nodes: [{{ name: "{producer_name}", tag: "{node_tag}", link_id: "{link_id}" }}] }}"#
    );
    let consumer_path = write_node_config_for_helper(
        nodes_dir.path(),
        consumer_name,
        node_tag,
        &git_hash,
        &consumer_run_cmd,
        Some(&consumer_depends_on),
        None,
        None,
    );

    let ctx = serve_app_context(&serve, nodes_dir.path());

    // The dummy `sh` subprocess does not expose `node_ready`/`node_health`/
    // `shutdown`, so impersonate them from the test process for each
    // instance the launcher will spawn.
    let node_messenger = MessengerHandle::from_shared(serve.messenger());
    for (node_name, instance_id) in [
        (producer_name, producer_instance_id),
        (consumer_name, consumer_instance_id),
    ] {
        emulate_node_services(&node_messenger, &core_node_name, node_name, instance_id).await;
    }

    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = format!(
        r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {{
                    source: {{ name: "{producer_name}:{node_tag}" }},
                    instances: [{{ instance_id: "{producer_instance_id}" }}]
                }},
                {{
                    source: {{ name: "{consumer_name}:{node_tag}" }},
                    instances: [{{
                        instance_id: "{consumer_instance_id}",
                        links: {{ {link_id}: "{producer_instance_id}" }}
                    }}]
                }}
            ]
        }}"#
    );
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");
    register_repo_caches(
        serve.temp_dir(),
        &[
            (producer_name, node_tag, &producer_path),
            (consumer_name, node_tag, &consumer_path),
        ],
    );

    StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(120))),
    }
    .execute(&ctx)
    .expect("launch command should succeed");

    // The `sh` wrappers copy the runtime config before keeping alive until
    // the test drops `instances`. Poll BOTH dumps before stopping anything:
    // stopping the consumer before its dump has flushed would race with the
    // negative-case assertion below.
    let [producer_config, consumer_config] =
        read_runtime_config_dumps([&producer_dump, &consumer_dump]).await;

    // The dumps are captured, so nothing below needs these instances.
    end_instances(
        instances,
        &ctx,
        &[consumer_instance_id, producer_instance_id],
    );

    let producer_config = expect_runtime_config(producer_config, "producer", &producer_dump);
    assert_eq!(
        producer_config.node_instance.instance_id.as_str(),
        producer_instance_id,
    );
    assert!(
        producer_config.node_instance.slot_bindings.is_empty(),
        "producers do not declare slot_bindings; the binding lives on the consumer",
    );

    let consumer_config = expect_runtime_config(consumer_config, "consumer", &consumer_dump);
    assert_eq!(
        consumer_config.node_instance.slot_bindings.get(link_id),
        Some(&config::runtime::BoundProducers::from(
            config::runtime::ProducerRef::new(&core_node_name, producer_instance_id),
        )),
        "the launcher's binding `{link_id} -> {producer_instance_id}` should be present on the \
         consumer's runtime config as a Pinned slot binding stamped with the daemon's core_node",
    );

    // The daemon watchdog of each node follows the daemon that its runtime
    // config names.
    let daemon_instance_id = daemon_instance_id(&serve).await;
    for (label, config) in [
        ("producer", &producer_config),
        ("consumer", &consumer_config),
    ] {
        assert_eq!(
            config.bound_core_node_instance_id.as_str(),
            daemon_instance_id,
            "the {label}'s runtime config should name the per-boot instance id of its daemon"
        );
    }
}

/// A `one_or_more` slot bound to two producer instances through the real
/// daemon launch path: the launcher's array binding must reach the
/// consumer's runtime config as the ordered two-member producer set, each
/// member stamped with the daemon's `core_node`. This is the daemon-side
/// twin of the validator unit tests: it proves the array shape survives
/// launcher parse, plan validation, and boot-config serialization.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stack_launch_binds_multi_cardinality_slot_to_ordered_producer_set() {
    // Instances must stay in the stack until the assertions below have read
    // them; a fixed `sleep` would make that a race against machine load.
    let instances = InstanceLifetime::new();
    let serve = ServeCommandEmulation::with_honez()
        .await
        .expect("failed to create honez serve emulation");
    let core_node_name = serve.core_node_name().to_string();

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let dump_dir = tempfile::tempdir().expect("failed to create temp dump directory");
    let consumer_dump = dump_dir.path().join("consumer.json5");

    let producer_name = "multi_binding_producer";
    let consumer_name = "multi_binding_consumer";
    let node_tag = "v1";
    let front_instance_id = "front_camera";
    let rear_instance_id = "rear_camera";
    let consumer_instance_id = "multi_cons_inst";
    let link_id = "cameras";
    let git_hash = read_daemon_git_hash(serve.daemon_state_path());

    let producer_run_cmd = instances.keep_alive_argv();
    let producer_path = write_node_config_for_helper(
        nodes_dir.path(),
        producer_name,
        node_tag,
        &git_hash,
        &producer_run_cmd,
        None,
        None,
        None,
    );

    let consumer_run_cmd = runtime_config_dumping_run_cmd(&consumer_dump, &instances);
    let consumer_depends_on = format!(
        r#"{{ nodes: [{{ name: "{producer_name}", tag: "{node_tag}", link_id: "{link_id}", cardinality: "one_or_more" }}] }}"#
    );
    let consumer_path = write_node_config_for_helper(
        nodes_dir.path(),
        consumer_name,
        node_tag,
        &git_hash,
        &consumer_run_cmd,
        Some(&consumer_depends_on),
        None,
        None,
    );

    let ctx = serve_app_context(&serve, nodes_dir.path());

    // Impersonate the framework services the dummy `sh` subprocesses do
    // not expose, for all three spawned instances.
    let node_messenger = MessengerHandle::from_shared(serve.messenger());
    for (node_name, instance_id) in [
        (producer_name, front_instance_id),
        (producer_name, rear_instance_id),
        (consumer_name, consumer_instance_id),
    ] {
        emulate_node_services(&node_messenger, &core_node_name, node_name, instance_id).await;
    }

    // The binding array deliberately lists `rear` before `front` so the
    // order assertion below cannot pass by accident (BTreeMap iteration or
    // spawn order would both yield `front` first).
    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = format!(
        r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {{
                    source: {{ name: "{producer_name}:{node_tag}" }},
                    instances: [
                        {{ instance_id: "{front_instance_id}" }},
                        {{ instance_id: "{rear_instance_id}" }}
                    ]
                }},
                {{
                    source: {{ name: "{consumer_name}:{node_tag}" }},
                    instances: [{{
                        instance_id: "{consumer_instance_id}",
                        links: {{ {link_id}: ["{rear_instance_id}", "{front_instance_id}"] }}
                    }}]
                }}
            ]
        }}"#
    );
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");
    register_repo_caches(
        serve.temp_dir(),
        &[
            (producer_name, node_tag, &producer_path),
            (consumer_name, node_tag, &consumer_path),
        ],
    );

    StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(120))),
    }
    .execute(&ctx)
    .expect("launch command should succeed");

    let [consumer_config] = read_runtime_config_dumps([&consumer_dump]).await;

    // The dumps are captured, so nothing below needs these instances.
    end_instances(
        instances,
        &ctx,
        &[consumer_instance_id, front_instance_id, rear_instance_id],
    );

    let consumer_config = expect_runtime_config(consumer_config, "consumer", &consumer_dump);
    let expected = config::runtime::BoundProducers::try_from(vec![
        config::runtime::ProducerRef::new(&core_node_name, rear_instance_id),
        config::runtime::ProducerRef::new(&core_node_name, front_instance_id),
    ])
    .expect("distinct producers");
    assert_eq!(
        consumer_config.node_instance.slot_bindings.get(link_id),
        Some(&expected),
        "the launcher's array binding must reach the consumer's boot config as the \
         ordered two-member set, in binding declaration order",
    );
}

/// The value-shape rule at the daemon boundary: an array binding on a
/// default-cardinality (`one`) slot must fail the launch at plan
/// validation, before any node is added, built, or spawned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_launch_rejects_array_binding_on_a_one_slot() {
    let instances = InstanceLifetime::new();
    let serve = ServeCommandEmulation::with_mock()
        .await
        .expect("failed to create serve emulation");
    let core_node_name = serve.core_node_name().to_string();
    assert!(!core_node_name.is_empty());

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let producer_name = "one_slot_producer";
    let consumer_name = "one_slot_consumer";
    let node_tag = "v1";
    let git_hash = read_daemon_git_hash(serve.daemon_state_path());

    let run_cmd = instances.keep_alive_argv();
    let producer_path = write_node_config_for_helper(
        nodes_dir.path(),
        producer_name,
        node_tag,
        &git_hash,
        &run_cmd,
        None,
        None,
        None,
    );
    // No `cardinality` on the slot: the default is `one`.
    let consumer_depends_on = format!(
        r#"{{ nodes: [{{ name: "{producer_name}", tag: "{node_tag}", link_id: "main" }}] }}"#
    );
    let consumer_path = write_node_config_for_helper(
        nodes_dir.path(),
        consumer_name,
        node_tag,
        &git_hash,
        &run_cmd,
        Some(&consumer_depends_on),
        None,
        None,
    );

    let ctx = serve_app_context(&serve, nodes_dir.path());

    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = format!(
        r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {{
                    source: {{ name: "{producer_name}:{node_tag}" }},
                    instances: [{{ instance_id: "solo_prod" }}]
                }},
                {{
                    source: {{ name: "{consumer_name}:{node_tag}" }},
                    instances: [{{
                        instance_id: "solo_cons",
                        links: {{ main: ["solo_prod"] }}
                    }}]
                }}
            ]
        }}"#
    );
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");
    register_repo_caches(
        serve.temp_dir(),
        &[
            (producer_name, node_tag, &producer_path),
            (consumer_name, node_tag, &consumer_path),
        ],
    );

    let err = StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(120))),
    }
    .execute(&ctx)
    .expect_err("an array binding on a `one` slot must fail the launch");
    let msg = err.to_string();
    assert!(
        msg.contains("main") && msg.contains("cardinality") && msg.contains("one"),
        "error should name the slot and the cardinality rule: {msg}"
    );
    assert_daemon_failure(&msg, PeppyFailureKind::Rejected, "cardinality");
}

/// Stack-wide `instance_id` uniqueness (spec rule 7): two instances
/// anywhere in the launcher, even across different `(node_name,
/// node_tag)` pairs, sharing an `instance_id` must fail at the parse
/// stage, before any node is added, built, or spawned. The binding
/// model addresses producers by raw `instance_id` so a duplicate
/// would make `--link KEY@id` ambiguous.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_launch_rejects_stack_wide_duplicate_instance_id() {
    let serve = ServeCommandEmulation::with_mock()
        .await
        .expect("failed to create serve emulation");
    let core_node_name = serve.core_node_name().to_string();

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let camera_name = "stackdup_camera";
    let lidar_name = "stackdup_lidar";
    let node_tag = "v1";
    let git_hash = read_daemon_git_hash(serve.daemon_state_path());

    let camera_path = write_minimal_node_config(
        nodes_dir.path(),
        camera_name,
        node_tag,
        &git_hash,
        &["sh", "-c", "sleep 30"],
    );
    let lidar_path = write_minimal_node_config(
        nodes_dir.path(),
        lidar_name,
        node_tag,
        &git_hash,
        &["sh", "-c", "sleep 30"],
    );

    let ctx = serve_app_context(&serve, nodes_dir.path());

    let log_capture = LogCapture::new();
    let _guard = log_capture.install();

    // Two completely separate node types both claiming `shared_inst` as
    // their instance_id. This is rejected at the launcher level:
    // instance_ids must be unique across the entire stack, not merely
    // within a `(node_name, node_tag)` group.
    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = format!(
        r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {{
                    source: {{ name: "{camera_name}:{node_tag}" }},
                    instances: [{{ instance_id: "shared_inst" }}]
                }},
                {{
                    source: {{ name: "{lidar_name}:{node_tag}" }},
                    instances: [{{ instance_id: "shared_inst" }}]
                }}
            ]
        }}"#
    );
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");
    register_repo_caches(
        serve.temp_dir(),
        &[
            (camera_name, node_tag, &camera_path),
            (lidar_name, node_tag, &lidar_path),
        ],
    );

    let result = StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(3600))),
    }
    .execute(&ctx);

    let err_msg = result
        .expect_err("launch must fail on stack-wide duplicate instance_id")
        .to_string();
    assert!(
        err_msg.contains("shared_inst"),
        "error should name the colliding instance_id. Got:\n{err_msg}"
    );
    assert!(
        err_msg.contains(camera_name) && err_msg.contains(lidar_name),
        "error should name both colliding nodes. Got:\n{err_msg}"
    );
    assert_daemon_failure(&err_msg, PeppyFailureKind::Rejected, "shared_inst");

    // No spawn side-effect: neither node should appear in the stack.
    let messenger_handle = ctx
        .messenger_handle()
        .expect("messenger handle should be available");
    let graph = stack_graph(messenger_handle, &core_node_name).await;
    assert!(
        !graph
            .nodes
            .iter()
            .any(|n| n.name == camera_name || n.name == lidar_name),
        "rejected launcher must not have added or spawned anything. Graph: {:?}",
        graph
            .nodes
            .iter()
            .map(core_node_api::SerializedNode::label)
            .collect::<Vec<_>>()
    );
}

/// Writes a minimal `peppy_schema: "contract/v1"` document at `path` with
/// a single `video_stream` topic. Used by the implementation-binding
/// integration tests to materialize the contract document on disk
/// alongside the producer/consumer node configs that reference it.
fn write_contract_v1_doc(path: &Path, name: &str, tag: &str) {
    write_contract_v1_doc_with_topic(
        path,
        name,
        tag,
        "video_stream",
        r#"{
            width: "u32",
            height: "u32",
            encoding: "string"
        }"#,
    );
}

/// Like [`write_contract_v1_doc`] but parameterized on the single topic
/// name and its `message_format` body. The bidirectional bindings test
/// uses this to materialize two distinct per-direction contracts
/// (`joint_states` and `joint_commands`) rather than the default
/// `video_stream` shape.
fn write_contract_v1_doc_with_topic(
    path: &Path,
    name: &str,
    tag: &str,
    topic_name: &str,
    message_format_json5: &str,
) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("failed to create contract parent dir");
    }
    let body = format!(
        r#"{{
            peppy_schema: "contract/v1",
            manifest: {{ name: "{name}", tag: "{tag}", description: ["A test contract."] }},
            interfaces: {{
                topics: [
                    {{
                        name: "{topic_name}",
                        description: "A test topic.",
                        qos_profile: "sensor_data",
                        message_format: {message_format_json5}
                    }}
                ]
            }}
        }}"#
    );
    fs::write(path, body).expect("failed to write contract/v1 doc");
}

/// End-to-end check that a pinned contract binding resolves against
/// the producer's `manifest.implements` declaration. Exercises a real
/// `peppy_schema: "contract/v1"` document on disk alongside a `node/v1`
/// producer implementing the contract and a `node/v1` consumer declaring
/// the contract dep; pairs the unit-level binding validator tests
/// with the full launch pipeline (cache resolution + daemon node-add).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stack_launch_resolves_implements_binding_with_real_contract_doc() {
    // Instances must stay in the stack until the assertions below have read
    // them; a fixed `sleep` would make that a race against machine load.
    let instances = InstanceLifetime::new();
    let serve = ServeCommandEmulation::with_honez()
        .await
        .expect("failed to create honez serve emulation");
    let core_node_name = serve.core_node_name().to_string();

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let dump_dir = tempfile::tempdir().expect("failed to create temp dump directory");
    let contract_repo_dir = tempfile::tempdir().expect("failed to create temp contract repo");
    let consumer_dump = dump_dir.path().join("consumer.json5");

    let contract_name = "depth_camera_iface";
    let contract_tag = "v1";
    let producer_name = "realsense_d405";
    let consumer_name = "video_reconstruction";
    let node_tag = "v1";
    let producer_instance_id = "depth_cam_inst1";
    let consumer_instance_id = "video_rec_1";
    let link_id = "rear_camera";
    let git_hash = read_daemon_git_hash(serve.daemon_state_path());

    // Materialize the contract document in a repo that `seed_docs_repo`
    // registers and refreshes once the context exists. The launcher binding
    // validator only inspects `implements` claims, but the daemon's
    // node-add path also resolves the contract document from cache
    // for consumers declaring `depends_on.contracts`; without the
    // repo refresh the consumer node-add would fail before
    // `validate_bindings` ever runs.
    write_contract_v1_doc(
        &contract_repo_dir
            .path()
            .join("depth_camera_iface/peppy.json5"),
        contract_name,
        contract_tag,
    );

    let producer_run_cmd = instances.keep_alive_argv();
    let producer_implements =
        format!(r#"[{{ name: "{contract_name}", tag: "{contract_tag}", link_id: "cam" }}]"#);
    let producer_interfaces = r#"{
            topics: { emits: [{ link_id: "cam", name: "video_stream" }] }
        }"#;
    let producer_path = write_node_config_for_helper(
        nodes_dir.path(),
        producer_name,
        node_tag,
        &git_hash,
        &producer_run_cmd,
        None,
        Some(&producer_implements),
        Some(producer_interfaces),
    );

    let consumer_run_cmd = runtime_config_dumping_run_cmd(&consumer_dump, &instances);
    let consumer_depends_on = format!(
        r#"{{
            nodes: [],
            contracts: [{{
                name: "{contract_name}",
                tag: "{contract_tag}",
                link_id: "{link_id}"
            }}]
        }}"#
    );
    let consumer_path = write_node_config_for_helper(
        nodes_dir.path(),
        consumer_name,
        node_tag,
        &git_hash,
        &consumer_run_cmd,
        Some(&consumer_depends_on),
        None,
        None,
    );

    let ctx = serve_app_context(&serve, nodes_dir.path());

    super::common::seed_docs_repo(&serve, &ctx, contract_repo_dir.path());

    let node_messenger = MessengerHandle::from_shared(serve.messenger());
    for (node_name, instance_id) in [
        (producer_name, producer_instance_id),
        (consumer_name, consumer_instance_id),
    ] {
        emulate_node_services(&node_messenger, &core_node_name, node_name, instance_id).await;
    }

    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = format!(
        r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {{
                    source: {{ name: "{producer_name}:{node_tag}" }},
                    instances: [{{ instance_id: "{producer_instance_id}" }}]
                }},
                {{
                    source: {{ name: "{consumer_name}:{node_tag}" }},
                    instances: [{{
                        instance_id: "{consumer_instance_id}",
                        links: {{ {link_id}: "{producer_instance_id}" }}
                    }}]
                }}
            ]
        }}"#
    );
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");
    // After any refresh in this test: refresh rewrites nodes.json5, so
    // registration must come later to survive.
    register_repo_caches(
        serve.temp_dir(),
        &[
            (producer_name, node_tag, &producer_path),
            (consumer_name, node_tag, &consumer_path),
        ],
    );

    StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(120))),
    }
    .execute(&ctx)
    .expect("launch should succeed with implementing producer");

    let [consumer_config] = read_runtime_config_dumps([&consumer_dump]).await;

    // The dumps are captured, so nothing below needs these instances.
    end_instances(
        instances,
        &ctx,
        &[consumer_instance_id, producer_instance_id],
    );

    let consumer_config = expect_runtime_config(consumer_config, "consumer", &consumer_dump);
    assert_eq!(
        consumer_config.node_instance.slot_bindings.get(link_id),
        Some(&config::runtime::BoundProducers::from(producer_at(
            &core_node_name,
            producer_instance_id,
            "cam"
        ),)),
        "contract dep `{link_id}` should resolve to the implementing producer's instance \
         stamped with the daemon's core_node",
    );
}

/// Contract satisfaction is determined solely by `manifest.implements`,
/// never by node identity: a producer whose node name coincidentally
/// matches a consumer's contract dep name+tag but who declares no
/// `implements` must be rejected at binding validation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_launch_rejects_binding_when_producer_omits_implements() {
    let serve = ServeCommandEmulation::with_mock()
        .await
        .expect("failed to create serve emulation");

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");

    // Contract name and producer node name intentionally collide on
    // `depth_camera:v1` to confirm the validator ignores node-identity
    // coincidence and requires an explicit `implements` declaration.
    let contract_name = "depth_camera";
    let contract_tag = "v1";
    let producer_name = "depth_camera"; // intentional coincidence
    let consumer_name = "video_reconstruction";
    let node_tag = "v1";
    let producer_instance_id = "depth_cam_inst1";
    let consumer_instance_id = "video_rec_1";
    let link_id = "rear_camera";
    let git_hash = read_daemon_git_hash(serve.daemon_state_path());

    let contract_doc_path = nodes_dir.path().join("interfaces/depth_camera.peppy.json5");
    write_contract_v1_doc(&contract_doc_path, contract_name, contract_tag);

    let run_cmd = vec!["sh".to_string(), "-c".to_string(), "sleep 30".to_string()];
    // Producer omits `manifest.implements` entirely.
    let producer_path = write_node_config_for_helper(
        nodes_dir.path(),
        producer_name,
        node_tag,
        &git_hash,
        &run_cmd,
        None,
        None,
        None,
    );

    let consumer_depends_on = format!(
        r#"{{
            nodes: [],
            contracts: [{{
                name: "{contract_name}",
                tag: "{contract_tag}",
                link_id: "{link_id}"
            }}]
        }}"#
    );
    let consumer_path = write_node_config_for_helper(
        nodes_dir.path(),
        consumer_name,
        node_tag,
        &git_hash,
        &run_cmd,
        Some(&consumer_depends_on),
        None,
        None,
    );

    let ctx = serve_app_context(&serve, nodes_dir.path());

    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = format!(
        r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {{
                    source: {{ name: "{producer_name}:{node_tag}" }},
                    instances: [{{ instance_id: "{producer_instance_id}" }}]
                }},
                {{
                    source: {{ name: "{consumer_name}:{node_tag}" }},
                    instances: [{{
                        instance_id: "{consumer_instance_id}",
                        links: {{ {link_id}: "{producer_instance_id}" }}
                    }}]
                }}
            ]
        }}"#
    );
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");
    register_repo_caches(
        serve.temp_dir(),
        &[
            (producer_name, node_tag, &producer_path),
            (consumer_name, node_tag, &consumer_path),
        ],
    );

    let result = StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(120))),
    }
    .execute(&ctx);

    let err_msg = result
        .expect_err("launch must fail when producer omits implements")
        .to_string();
    assert!(
        err_msg.contains("manifest.implements"),
        "error should mention manifest.implements. Got:\n{err_msg}"
    );
    assert!(
        err_msg.contains(link_id),
        "error should name the consumer's slot `{link_id}`. Got:\n{err_msg}"
    );
    assert_daemon_failure(&err_msg, PeppyFailureKind::Rejected, "manifest.implements");
    assert!(
        err_msg.contains(producer_instance_id),
        "error should name the target producer instance. Got:\n{err_msg}"
    );
}

/// `implements` matching is strict on `(name, tag)`: a producer
/// implementing the right contract name but a different tag must be
/// rejected at binding validation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_launch_rejects_binding_with_wrong_tag_in_implements() {
    let serve = ServeCommandEmulation::with_mock()
        .await
        .expect("failed to create serve emulation");

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");

    let contract_name = "depth_camera";
    let consumer_wants_tag = "v1";
    let producer_claims_tag = "v2"; // mismatch
    let producer_name = "realsense_d405";
    let consumer_name = "video_reconstruction";
    let node_tag = "v1";
    let producer_instance_id = "depth_cam_inst1";
    let consumer_instance_id = "video_rec_1";
    let link_id = "rear_camera";
    let git_hash = read_daemon_git_hash(serve.daemon_state_path());

    // Both contract tags exist on disk so the test isn't ambiguous
    // about whether the doc is missing vs. the wrong one. Only the v1
    // contract is what the consumer asks for.
    write_contract_v1_doc(
        &nodes_dir
            .path()
            .join("interfaces/depth_camera_v1.peppy.json5"),
        contract_name,
        consumer_wants_tag,
    );
    write_contract_v1_doc(
        &nodes_dir
            .path()
            .join("interfaces/depth_camera_v2.peppy.json5"),
        contract_name,
        producer_claims_tag,
    );

    let run_cmd = vec!["sh".to_string(), "-c".to_string(), "sleep 30".to_string()];
    let producer_implements =
        format!(r#"[{{ name: "{contract_name}", tag: "{producer_claims_tag}", link_id: "cam" }}]"#);
    let producer_interfaces = r#"{
            topics: { emits: [{ link_id: "cam", name: "video_stream" }] }
        }"#;
    let producer_path = write_node_config_for_helper(
        nodes_dir.path(),
        producer_name,
        node_tag,
        &git_hash,
        &run_cmd,
        None,
        Some(&producer_implements),
        Some(producer_interfaces),
    );

    let consumer_depends_on = format!(
        r#"{{
            nodes: [],
            contracts: [{{
                name: "{contract_name}",
                tag: "{consumer_wants_tag}",
                link_id: "{link_id}"
            }}]
        }}"#
    );
    let consumer_path = write_node_config_for_helper(
        nodes_dir.path(),
        consumer_name,
        node_tag,
        &git_hash,
        &run_cmd,
        Some(&consumer_depends_on),
        None,
        None,
    );

    let ctx = serve_app_context(&serve, nodes_dir.path());

    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = format!(
        r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {{
                    source: {{ name: "{producer_name}:{node_tag}" }},
                    instances: [{{ instance_id: "{producer_instance_id}" }}]
                }},
                {{
                    source: {{ name: "{consumer_name}:{node_tag}" }},
                    instances: [{{
                        instance_id: "{consumer_instance_id}",
                        links: {{ {link_id}: "{producer_instance_id}" }}
                    }}]
                }}
            ]
        }}"#
    );
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");
    register_repo_caches(
        serve.temp_dir(),
        &[
            (producer_name, node_tag, &producer_path),
            (consumer_name, node_tag, &consumer_path),
        ],
    );

    let result = StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(120))),
    }
    .execute(&ctx);

    let err_msg = result
        .expect_err("launch must fail when producer's implements tag mismatches")
        .to_string();
    assert!(
        err_msg.contains("manifest.implements"),
        "error should mention manifest.implements. Got:\n{err_msg}"
    );
    assert!(
        err_msg.contains(&format!("{contract_name}:{consumer_wants_tag}")),
        "error should name the requested contract `{contract_name}:{consumer_wants_tag}`. Got:\n{err_msg}"
    );
    assert_daemon_failure(&err_msg, PeppyFailureKind::Rejected, "manifest.implements");
}

/// Bidirectional contract communication under explicit links: two
/// nodes each emit one contract (`manifest.implements`) and consume the other
/// through a contract dep, each slot bound to the other instance in the
/// launcher (implements-matched, not node-identity-matched). The
/// launcher must materialize both slots with the producer's full wire
/// address, and the stack must come up regardless of deployment order.
/// This is the end-to-end counterpart to the unit-level binding
/// validator tests and the wire-level flow test in
/// `peppy-shared/peppylib-rs/tests/topics.rs`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stack_launch_binds_contract_slots_in_both_directions() {
    // Instances must stay in the stack until the assertions below have read
    // them; a fixed `sleep` would make that a race against machine load.
    let instances = InstanceLifetime::new();
    let serve = ServeCommandEmulation::with_honez()
        .await
        .expect("failed to create honez serve emulation");
    let core_node_name = serve.core_node_name().to_string();

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let dump_dir = tempfile::tempdir().expect("failed to create temp dump directory");
    let contract_repo_dir = tempfile::tempdir().expect("failed to create temp contract repo");
    let controller_dump = dump_dir.path().join("arm_controller.json5");
    let arm_dump = dump_dir.path().join("robot_arm.json5");

    let state_contract = "joint_state_source";
    let command_contract = "joint_command_source";
    let contract_tag = "v1";
    let controller_name = "arm_controller";
    let arm_name = "robot_arm";
    let node_tag = "v1";
    let controller_instance_id = "ctrl_1";
    let arm_instance_id = "arm_1";
    // The consumed-contract slot link_id on each side (the direction it reads).
    let controller_link_id = "arm"; // arm_controller consumes joint_states from the arm
    let arm_link_id = "controller"; // robot_arm consumes joint_commands from the controller
    let git_hash = read_daemon_git_hash(serve.daemon_state_path());

    // Two contract documents, one per direction, both registered in the
    // same fs repo so the consumer node-add can resolve each `(name, tag)`
    // from cache even though nothing is bound.
    write_contract_v1_doc_with_topic(
        &contract_repo_dir
            .path()
            .join("joint_state_source/peppy.json5"),
        state_contract,
        contract_tag,
        "joint_states",
        r#"{
            positions: { $type: "array", $items: "f64", $length: 3 },
            velocities: { $type: "array", $items: "f64", $length: 3 },
            timestamp: "time"
        }"#,
    );
    write_contract_v1_doc_with_topic(
        &contract_repo_dir
            .path()
            .join("joint_command_source/peppy.json5"),
        command_contract,
        contract_tag,
        "joint_commands",
        r#"{
            target_positions: { $type: "array", $items: "f64", $length: 3 },
            max_velocity: "f64"
        }"#,
    );

    // arm_controller: emits joint_commands (implements joint_command_source),
    // consumes joint_states through its `arm` slot (bound in the launcher).
    let controller_run_cmd = runtime_config_dumping_run_cmd(&controller_dump, &instances);
    let controller_depends_on = format!(
        r#"{{
            nodes: [],
            contracts: [{{
                name: "{state_contract}",
                tag: "{contract_tag}",
                link_id: "{controller_link_id}"
            }}]
        }}"#
    );
    let controller_implements =
        format!(r#"[{{ name: "{command_contract}", tag: "{contract_tag}", link_id: "cmd_out" }}]"#);
    let controller_interfaces = r#"{
            topics: { emits: [{ link_id: "cmd_out", name: "joint_commands" }] }
        }"#;
    let controller_path = write_node_config_for_helper(
        nodes_dir.path(),
        controller_name,
        node_tag,
        &git_hash,
        &controller_run_cmd,
        Some(&controller_depends_on),
        Some(&controller_implements),
        Some(controller_interfaces),
    );

    // robot_arm: emits joint_states (implements joint_state_source),
    // consumes joint_commands through its `controller` slot, bound back
    // to the controller in the launcher (every declared slot must be
    // bound).
    let arm_run_cmd = runtime_config_dumping_run_cmd(&arm_dump, &instances);
    let arm_depends_on = format!(
        r#"{{
            nodes: [],
            contracts: [{{
                name: "{command_contract}",
                tag: "{contract_tag}",
                link_id: "{arm_link_id}"
            }}]
        }}"#
    );
    let arm_implements =
        format!(r#"[{{ name: "{state_contract}", tag: "{contract_tag}", link_id: "state_out" }}]"#);
    let arm_interfaces = r#"{
            topics: { emits: [{ link_id: "state_out", name: "joint_states" }] }
        }"#;
    let arm_path = write_node_config_for_helper(
        nodes_dir.path(),
        arm_name,
        node_tag,
        &git_hash,
        &arm_run_cmd,
        Some(&arm_depends_on),
        Some(&arm_implements),
        Some(arm_interfaces),
    );

    let ctx = serve_app_context(&serve, nodes_dir.path());

    super::common::seed_docs_repo(&serve, &ctx, contract_repo_dir.path());

    // The dummy `sh` subprocesses don't expose ready/health/shutdown, so
    // impersonate them from the test process for both instances (the
    // daemon's launch waits for each instance to report ready).
    let node_messenger = MessengerHandle::from_shared(serve.messenger());
    for (node_name, instance_id) in [
        (controller_name, controller_instance_id),
        (arm_name, arm_instance_id),
    ] {
        emulate_node_services(&node_messenger, &core_node_name, node_name, instance_id).await;
    }

    // Bind both directions: the controller's slot to the arm and the
    // arm's slot to the controller. An unbound slot would be rejected
    // at the validation step.
    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = format!(
        r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {{
                    source: {{ name: "{controller_name}:{node_tag}" }},
                    instances: [{{
                        instance_id: "{controller_instance_id}",
                        links: {{ {controller_link_id}: "{arm_instance_id}" }}
                    }}]
                }},
                {{
                    source: {{ name: "{arm_name}:{node_tag}" }},
                    instances: [{{
                        instance_id: "{arm_instance_id}",
                        links: {{ {arm_link_id}: "{controller_instance_id}" }}
                    }}]
                }}
            ]
        }}"#
    );
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");
    // After the refresh above: refresh rewrites nodes.json5, so these
    // registrations must come later to survive.
    register_repo_caches(
        serve.temp_dir(),
        &[
            (controller_name, node_tag, &controller_path),
            (arm_name, node_tag, &arm_path),
        ],
    );

    StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(120))),
    }
    .execute(&ctx)
    .expect("launch should succeed with both contract slots bound");

    // Both `sh` wrappers snapshot their runtime config before keeping alive.
    let [controller_config, arm_config] =
        read_runtime_config_dumps([&controller_dump, &arm_dump]).await;

    // The dumps are captured, so nothing below needs these instances.
    end_instances(instances, &ctx, &[controller_instance_id, arm_instance_id]);

    let controller_config =
        expect_runtime_config(controller_config, "arm_controller", &controller_dump);
    assert_eq!(
        controller_config
            .node_instance
            .slot_bindings
            .get(controller_link_id),
        Some(&config::runtime::BoundProducers::from(producer_at(
            &core_node_name,
            arm_instance_id,
            "state_out"
        ),)),
        "arm_controller's `{controller_link_id}` interface slot should materialize with \
         the bound producer's full wire address",
    );

    let arm_config = expect_runtime_config(arm_config, "robot_arm", &arm_dump);
    assert_eq!(
        arm_config.node_instance.slot_bindings.get(arm_link_id),
        Some(&config::runtime::BoundProducers::from(producer_at(
            &core_node_name,
            controller_instance_id,
            "cmd_out"
        ),)),
        "robot_arm's `{arm_link_id}` interface slot should materialize with the bound \
         producer's full wire address",
    );
}

/// A `zero_or_one` producer slot through both of its states in one launch: two
/// instances of one consumer whose `depends_on.contracts` slot is declared
/// `cardinality: "zero_or_one"`, one linked to the implementing producer and
/// one declared `{ vacant: "<why>" }`. Both reach Running, and each instance's
/// own boot config says which state it is in: the bound instance carries the
/// one-member set, the vacant one an explicit empty set. The vacancy reason is
/// a launcher artifact and rides nowhere near the goal, which is exactly why
/// the empty set has to be in `slot_bindings` rather than absent from it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stack_launch_binds_one_zero_or_one_instance_and_vacates_another() {
    // Instances must stay in the stack until the assertions below have read
    // their dumps; a fixed `sleep` would make that a race against machine load.
    let instances = InstanceLifetime::new();
    let serve = ServeCommandEmulation::with_honez()
        .await
        .expect("failed to create honez serve emulation");
    let core_node_name = serve.core_node_name().to_string();

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let ctx = serve_app_context(&serve, nodes_dir.path());
    let dump_dir = tempfile::tempdir().expect("failed to create temp dump directory");
    let contract_repo_dir = tempfile::tempdir().expect("failed to create temp contract repo");
    let bound_dump = dump_dir.path().join("bound.json5");
    let vacant_dump = dump_dir.path().join("vacant.json5");

    let contract_name = "depth_camera";
    let contract_tag = "v1";
    let producer_name = "depth_camera_driver";
    let consumer_name = "wrist_consumer";
    let node_tag = "v1";
    let producer_instance_id = "wrist_cam_1";
    let bound_instance_id = "cons_with_camera";
    let vacant_instance_id = "cons_without_camera";
    let link_id = "wrist_camera";
    let git_hash = read_daemon_git_hash(serve.daemon_state_path());

    write_contract_v1_doc(
        &contract_repo_dir.path().join("depth_camera/peppy.json5"),
        contract_name,
        contract_tag,
    );
    super::common::seed_docs_repo(&serve, &ctx, contract_repo_dir.path());

    let producer_run_cmd = instances.keep_alive_argv();
    let producer_implements =
        format!(r#"[{{ name: "{contract_name}", tag: "{contract_tag}", link_id: "cam_out" }}]"#);
    let producer_interfaces = r#"{
            topics: { emits: [{ link_id: "cam_out", name: "video_stream" }] }
        }"#;
    let producer_path = write_node_config_for_helper(
        nodes_dir.path(),
        producer_name,
        node_tag,
        &git_hash,
        &producer_run_cmd,
        None,
        Some(&producer_implements),
        Some(producer_interfaces),
    );

    // One consumer node, spawned twice. Each instance dumps the boot config it
    // was handed to the path its own `env_vars` names, so the two runtime views
    // are read from the instances themselves rather than from the planner.
    let consumer_run_cmd = vec![
        "sh".to_string(),
        "-c".to_string(),
        format!(
            "cp \"$PEPPY_RUNTIME_CONFIG\" \"$NODE_DUMP_PATH\" && {}",
            instances.keep_alive_script(),
        ),
    ];
    let consumer_depends_on = format!(
        r#"{{
            contracts: [{{
                name: "{contract_name}",
                tag: "{contract_tag}",
                link_id: "{link_id}",
                cardinality: "zero_or_one"
            }}]
        }}"#
    );
    let consumer_path = write_node_config_for_helper(
        nodes_dir.path(),
        consumer_name,
        node_tag,
        &git_hash,
        &consumer_run_cmd,
        Some(&consumer_depends_on),
        None,
        None,
    );

    // The dummy `sh` subprocesses expose none of the framework services, so
    // impersonate them for all three instances.
    let node_messenger = MessengerHandle::from_shared(serve.messenger());
    for (node_name, instance_id) in [
        (producer_name, producer_instance_id),
        (consumer_name, bound_instance_id),
        (consumer_name, vacant_instance_id),
    ] {
        emulate_node_services(&node_messenger, &core_node_name, node_name, instance_id).await;
    }

    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = format!(
        r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {{
                    source: {{ name: "{producer_name}:{node_tag}" }},
                    instances: [{{ instance_id: "{producer_instance_id}" }}]
                }},
                {{
                    source: {{ name: "{consumer_name}:{node_tag}" }},
                    instances: [
                        {{
                            instance_id: "{bound_instance_id}",
                            env_vars: {{ NODE_DUMP_PATH: "{bound_dump_path}" }},
                            links: {{ {link_id}: "{producer_instance_id}" }}
                        }},
                        {{
                            instance_id: "{vacant_instance_id}",
                            env_vars: {{ NODE_DUMP_PATH: "{vacant_dump_path}" }},
                            links: {{ {link_id}: {{ vacant: "this rig ships without a wrist camera" }} }}
                        }}
                    ]
                }}
            ]
        }}"#,
        bound_dump_path = bound_dump.display(),
        vacant_dump_path = vacant_dump.display(),
    );
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");
    // After the refresh above: refresh rewrites nodes.json5, so these
    // registrations must come later to survive.
    register_repo_caches(
        serve.temp_dir(),
        &[
            (producer_name, node_tag, &producer_path),
            (consumer_name, node_tag, &consumer_path),
        ],
    );

    StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(120))),
    }
    .execute(&ctx)
    .expect("a launch mixing a bound and a vacant zero_or_one slot should succeed");

    let [bound_config, vacant_config] =
        read_runtime_config_dumps([&bound_dump, &vacant_dump]).await;

    end_instances(
        instances,
        &ctx,
        &[bound_instance_id, vacant_instance_id, producer_instance_id],
    );

    let bound_config = expect_runtime_config(bound_config, "bound instance", &bound_dump);
    assert_eq!(
        bound_config.node_instance.slot_bindings.get(link_id),
        Some(&config::runtime::BoundProducers::from(producer_at(
            &core_node_name,
            producer_instance_id,
            "cam_out"
        ),)),
        "the linked instance's `{link_id}` slot must carry the implementing producer's full \
         wire address",
    );

    let vacant_config = expect_runtime_config(vacant_config, "vacant instance", &vacant_dump);
    assert_eq!(
        vacant_config.node_instance.slot_bindings.get(link_id),
        Some(&config::runtime::BoundProducers::default()),
        "the vacant instance's `{link_id}` slot must carry an EXPLICIT empty set: an absent \
         entry is what node startup rejects, and it is what would make a forgotten slot \
         indistinguishable from an emptied one",
    );
}

/// Every declared `depends_on` slot must be bound: a launcher that omits a
/// binding entry for a declared slot is rejected at the validation step
/// (before anything is added or spawned) with an error naming the instance
/// and the unfulfilled slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_launch_rejects_unbound_slot() {
    let serve = ServeCommandEmulation::with_mock()
        .await
        .expect("failed to create serve emulation");
    let core_node_name = serve.core_node_name().to_string();

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let producer_name = "unbound_camera";
    let consumer_name = "unbound_consumer";
    let node_tag = "v1";
    let link_id = "main_cam";
    let git_hash = read_daemon_git_hash(serve.daemon_state_path());

    let producer_path = write_minimal_node_config(
        nodes_dir.path(),
        producer_name,
        node_tag,
        &git_hash,
        &["sh", "-c", "sleep 30"],
    );
    let consumer_run_cmd = vec!["sh".to_string(), "-c".to_string(), "sleep 30".to_string()];
    let consumer_depends_on = format!(
        r#"{{
            nodes: [{{ name: "{producer_name}", tag: "{node_tag}", link_id: "{link_id}" }}]
        }}"#
    );
    let consumer_path = write_node_config_for_helper(
        nodes_dir.path(),
        consumer_name,
        node_tag,
        &git_hash,
        &consumer_run_cmd,
        Some(&consumer_depends_on),
        None,
        None,
    );

    let ctx = serve_app_context(&serve, nodes_dir.path());

    // The consumer instance carries no `links:` map at all, so its
    // declared `main_cam` slot is unfulfilled.
    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = format!(
        r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {{
                    source: {{ name: "{producer_name}:{node_tag}" }},
                    instances: [{{ instance_id: "cam_1" }}]
                }},
                {{
                    source: {{ name: "{consumer_name}:{node_tag}" }},
                    instances: [{{ instance_id: "cons_1" }}]
                }}
            ]
        }}"#
    );
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");
    register_repo_caches(
        serve.temp_dir(),
        &[
            (producer_name, node_tag, &producer_path),
            (consumer_name, node_tag, &consumer_path),
        ],
    );

    let result = StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(3600))),
    }
    .execute(&ctx);

    let err_msg = result
        .expect_err("launch must fail on an unfulfilled declared slot")
        .to_string();
    assert!(
        err_msg.contains("cons_1")
            && err_msg.contains("leaves slot `main_cam`")
            && err_msg.contains("unfulfilled"),
        "error should name the owning instance and the unfulfilled slot. Got:\n{err_msg}"
    );
    assert_daemon_failure(
        &err_msg,
        PeppyFailureKind::Rejected,
        "leaves slot `main_cam`",
    );
    assert!(
        err_msg.contains("--link main_cam@"),
        "error should show the exact bind syntax that fixes it. Got:\n{err_msg}"
    );

    // No spawn side-effect: neither node should appear in the stack.
    let messenger_handle = ctx
        .messenger_handle()
        .expect("messenger handle should be available");
    let graph = stack_graph(messenger_handle, &core_node_name).await;
    assert!(
        !graph
            .nodes
            .iter()
            .any(|n| n.name == producer_name || n.name == consumer_name),
        "rejected launcher must not have added or spawned anything. Graph: {:?}",
        graph
            .nodes
            .iter()
            .map(core_node_api::SerializedNode::label)
            .collect::<Vec<_>>()
    );
}

/// A launcher `links:` entry on a pairing slot establishes the pair at launch:
/// the earlier-started endpoint boots with its slot covered, the later one
/// carries the request, and both running instances receive their
/// `peer_update` pins live. The dummy `sh` nodes expose
/// `ready/health/shutdown/peer_update` from the test process.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stack_launch_establishes_launcher_pairings() {
    let serve = ServeCommandEmulation::with_honez()
        .await
        .expect("failed to create honez serve emulation");
    let core_node_name = serve.core_node_name().to_string();

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let ctx = serve_app_context(&serve, nodes_dir.path());

    // The arm_link pairing doc must be in the daemon's pairing cache for
    // the launch-time `node add` codegen to resolve `depends_on.pairings`.
    let repo_dir = tempfile::tempdir().expect("temp repo dir");
    super::common::seed_pairing_repo(&serve, &ctx, repo_dir.path());

    let git_hash = read_daemon_git_hash(serve.daemon_state_path());
    // Keep-alive rather than `sleep 30`: both instances must be live for the
    // pin assertions, and the teardown below ends them explicitly instead of
    // leaving the daemon to wait out its force-kill deadline once per instance.
    let instances = InstanceLifetime::new();
    let run_cmd = instances.keep_alive_argv();
    let arm_path = write_node_config_for_helper(
        nodes_dir.path(),
        "robot_arm",
        "v1",
        &git_hash,
        &run_cmd,
        Some(
            r#"{ pairings: [{ name: "arm_link", tag: "v1", role: "arm", link_id: "controller" }] }"#,
        ),
        None,
        Some(
            r#"{ topics: {
                emits: [{ link_id: "controller", name: "joint_states" }],
                consumes: [{ link_id: "controller", name: "joint_commands" }]
            } }"#,
        ),
    );
    let ctrl_path = write_node_config_for_helper(
        nodes_dir.path(),
        "arm_controller",
        "v1",
        &git_hash,
        &run_cmd,
        Some(
            r#"{ pairings: [{ name: "arm_link", tag: "v1", role: "controller", link_id: "arm" }] }"#,
        ),
        None,
        Some(
            r#"{ topics: {
                emits: [{ link_id: "arm", name: "joint_commands" }],
                consumes: [{ link_id: "arm", name: "joint_states" }]
            } }"#,
        ),
    );

    // In-process node services for both instances, including the
    // `peer_update` endpoints whose watches observe the delivered pins.
    let node_messenger = MessengerHandle::from_shared(serve.messenger());
    let mut watches = Vec::new();
    for (node_name, instance_id, link_id) in [
        ("robot_arm", "arm_1", "controller"),
        ("arm_controller", "ctrl_1", "arm"),
    ] {
        watches.push(
            emulate_pairing_node_services(
                &node_messenger,
                &core_node_name,
                node_name,
                instance_id,
                link_id,
                config::node::Cardinality::One,
            )
            .await,
        );
    }

    // The pair is declared once, on the controller instance; the launcher
    // works out the establishment order.
    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = r#"{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {
                    source: { name: "robot_arm:v1" },
                    instances: [{ instance_id: "arm_1" }]
                },
                {
                    source: { name: "arm_controller:v1" },
                    instances: [{
                        instance_id: "ctrl_1",
                        links: { arm: "arm_1" }
                    }]
                }
            ]
        }"#;
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");
    // After `seed_pairing_repo`'s refresh: refresh rewrites the node and
    // launcher caches, so these registrations must come later to survive.
    register_repo_caches(
        serve.temp_dir(),
        &[
            ("robot_arm", "v1", &arm_path),
            ("arm_controller", "v1", &ctrl_path),
        ],
    );

    StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(120))),
    }
    .execute(&ctx)
    .expect("launch with pairings should succeed");

    // Both endpoints are pinned to each other by the time launch returns.
    let arm_pin = watches[0].borrow().clone();
    let pin = arm_pin
        .peers()
        .next()
        .expect("arm_1's slot should be pinned");
    assert_eq!(pin.producer.instance_id, "ctrl_1");
    assert_eq!(pin.peer_link_id, "arm");
    let ctrl_pin = watches[1].borrow().clone();
    let pin = ctrl_pin
        .peers()
        .next()
        .expect("ctrl_1's slot should be pinned");
    assert_eq!(pin.producer.instance_id, "arm_1");
    assert_eq!(pin.peer_link_id, "controller");

    end_instances(instances, &ctx, &["ctrl_1", "arm_1"]);
}

/// Vacancy is per instance, which is the whole reason it lives in the
/// launcher rather than the manifest: one node with one `zero_or_one` slot,
/// two instances of it in one deployment, one paired and one vacant. Both boot,
/// and only the paired one ends up with a pin, so a slot's manifest optionality
/// is a permission rather than a fate the node carries into every deployment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stack_launch_pairs_one_instance_and_vacates_another_of_the_same_node() {
    let serve = ServeCommandEmulation::with_honez()
        .await
        .expect("failed to create honez serve emulation");
    let core_node_name = serve.core_node_name().to_string();

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let ctx = serve_app_context(&serve, nodes_dir.path());

    let repo_dir = tempfile::tempdir().expect("temp repo dir");
    super::common::seed_pairing_repo(&serve, &ctx, repo_dir.path());

    let git_hash = read_daemon_git_hash(serve.daemon_state_path());
    let instances = InstanceLifetime::new();
    let run_cmd = instances.keep_alive_argv();
    // One arm manifest, whose `controller` slot the node itself declares
    // optional: some rigs drive the arm, some only watch it.
    let arm_path = write_node_config_for_helper(
        nodes_dir.path(),
        "robot_arm",
        "v1",
        &git_hash,
        &run_cmd,
        Some(
            r#"{ pairings: [{ name: "arm_link", tag: "v1", role: "arm", link_id: "controller", cardinality: "zero_or_one" }] }"#,
        ),
        None,
        Some(
            r#"{ topics: {
                emits: [{ link_id: "controller", name: "joint_states" }],
                consumes: [{ link_id: "controller", name: "joint_commands" }]
            } }"#,
        ),
    );
    let ctrl_path = write_node_config_for_helper(
        nodes_dir.path(),
        "arm_controller",
        "v1",
        &git_hash,
        &run_cmd,
        Some(
            r#"{ pairings: [{ name: "arm_link", tag: "v1", role: "controller", link_id: "arm" }] }"#,
        ),
        None,
        Some(
            r#"{ topics: {
                emits: [{ link_id: "arm", name: "joint_commands" }],
                consumes: [{ link_id: "arm", name: "joint_states" }]
            } }"#,
        ),
    );

    let node_messenger = MessengerHandle::from_shared(serve.messenger());
    let mut watches = Vec::new();
    for (node_name, instance_id, link_id) in [
        ("robot_arm", "arm_governed", "controller"),
        ("robot_arm", "arm_watched", "controller"),
        ("arm_controller", "ctrl_1", "arm"),
    ] {
        watches.push(
            emulate_pairing_node_services(
                &node_messenger,
                &core_node_name,
                node_name,
                instance_id,
                link_id,
                config::node::Cardinality::One,
            )
            .await,
        );
    }

    // Two instances of one node choosing different fates for the same slot:
    // `arm_governed` is claimed reciprocally by the controller's link, and
    // `arm_watched` says in its own words that nothing drives it.
    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = r#"{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {
                    source: { name: "robot_arm:v1" },
                    instances: [
                        { instance_id: "arm_governed" },
                        {
                            instance_id: "arm_watched",
                            links: { controller: { vacant: "monitor rig: nothing commands this arm" } }
                        }
                    ]
                },
                {
                    source: { name: "arm_controller:v1" },
                    instances: [{
                        instance_id: "ctrl_1",
                        links: { arm: "arm_governed" }
                    }]
                }
            ]
        }"#;
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");
    register_repo_caches(
        serve.temp_dir(),
        &[
            ("robot_arm", "v1", &arm_path),
            ("arm_controller", "v1", &ctrl_path),
        ],
    );

    StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(120))),
    }
    .execute(&ctx)
    .expect("one instance paired and one vacant is a valid launch");

    let governed = watches[0].borrow().clone();
    let pin = governed
        .peers()
        .next()
        .expect("the governed instance's slot should be pinned");
    assert_eq!(pin.producer.instance_id, "ctrl_1");
    assert_eq!(pin.peer_link_id, "arm");

    let watched = watches[1].borrow().clone();
    assert!(
        watched.members.is_empty(),
        "the vacant instance's slot must stay unpaired: {:?}",
        watched.members
    );

    let controller = watches[2].borrow().clone();
    let pin = controller
        .peers()
        .next()
        .expect("the controller's slot should be pinned");
    assert_eq!(
        pin.producer.instance_id, "arm_governed",
        "the controller pairs the instance it named, not its vacant sibling"
    );

    end_instances(instances, &ctx, &["ctrl_1", "arm_watched", "arm_governed"]);
}

/// An observer slot the deployment wrote gets its member set twice over: once
/// in the boot config the daemon hands the process at spawn, and again live
/// after the instance reaches Running. A recorder observing the `arm` role of
/// `arm_link/v1` declares three slots: a `one` slot linked to `arm_1`, a
/// `one_or_more` slot linked to `["arm_2", "arm_1"]`, and a `zero_or_more` slot
/// the launcher omits entirely: the one slot with nothing to seed and nothing
/// to deliver, asserted empty on both boundaries rather than populated. The
/// sources are `robot_arm` instances whose own participant slots are declared
/// vacant, so they boot unpaired but still publish their role's topics.
///
/// One launch shows both boundaries, because they are independent: the recorder
/// snapshots its own `PEPPY_RUNTIME_CONFIG` before settling into the keep-alive
/// (the spawn seed, which the live delivery would mask), and its
/// `observation_update` service records what the coordinator pushed afterwards
/// (the live set, in launcher order at live generations). This is the observer
/// analogue of `stack_launch_establishes_launcher_pairings`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stack_launch_delivers_observer_member_sets() {
    let serve = ServeCommandEmulation::with_honez()
        .await
        .expect("failed to create honez serve emulation");
    let core_node_name = serve.core_node_name().to_string();

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let dump_dir = tempfile::tempdir().expect("failed to create temp dump directory");
    let recorder_dump = dump_dir.path().join("recorder.json5");
    let ctx = serve_app_context(&serve, nodes_dir.path());

    let repo_dir = tempfile::tempdir().expect("temp repo dir");
    super::common::seed_pairing_repo(&serve, &ctx, repo_dir.path());

    let git_hash = read_daemon_git_hash(serve.daemon_state_path());
    // Keep-alive rather than `sleep 30`: every instance must be live for the
    // member-set assertions, and the teardown below ends them explicitly
    // instead of leaving the daemon to wait out its force-kill deadline once
    // per instance.
    let instances = InstanceLifetime::new();
    let run_cmd = instances.keep_alive_argv();
    // The recorder copies the boot config the daemon wrote before keeping alive,
    // so the spawn seed survives the live delivery that replaces it in memory.
    let recorder_run_cmd = runtime_config_dumping_run_cmd(&recorder_dump, &instances);
    // The source plays the `arm` role through its participant slot `controller`,
    // declared optional so a watched-only deployment may write it vacant.
    let arm_path = write_node_config_for_helper(
        nodes_dir.path(),
        "robot_arm",
        "v1",
        &git_hash,
        &run_cmd,
        Some(
            r#"{ pairings: [{ name: "arm_link", tag: "v1", role: "arm", link_id: "controller", cardinality: "zero_or_one" }] }"#,
        ),
        None,
        Some(
            r#"{ topics: {
                emits: [{ link_id: "controller", name: "joint_states" }],
                consumes: [{ link_id: "controller", name: "joint_commands" }]
            } }"#,
        ),
    );
    // The recorder observes the `arm` role through observer slot `watch`,
    // consuming the topic that role emits (`joint_states`).
    let recorder_path = write_node_config_for_helper(
        nodes_dir.path(),
        "recorder",
        "v1",
        &git_hash,
        &recorder_run_cmd,
        Some(
            r#"{ pairing_observers: [
                { name: "arm_link", tag: "v1", role: "arm", link_id: "watch" },
                { name: "arm_link", tag: "v1", role: "arm", link_id: "watched", cardinality: "one_or_more" },
                { name: "arm_link", tag: "v1", role: "arm", link_id: "spare", cardinality: "zero_or_more" }
            ] }"#,
        ),
        None,
        Some(
            r#"{ topics: { consumes: [
                { link_id: "watch", name: "joint_states" },
                { link_id: "watched", name: "joint_states" },
                { link_id: "spare", name: "joint_states" }
            ] } }"#,
        ),
    );

    let node_messenger = MessengerHandle::from_shared(serve.messenger());
    // Every instance answers ready/health/shutdown. The sources serve no
    // peer_update: their slot is vacant, so they are never paired.
    for (node_name, instance_id) in [
        ("robot_arm", "arm_1"),
        ("robot_arm", "arm_2"),
        ("recorder", "rec_1"),
    ] {
        emulate_node_services(&node_messenger, &core_node_name, node_name, instance_id).await;
    }
    // The recorder's `observation_update` endpoint, whose watches observe the
    // delivered source pins: one watch channel per declared observer slot,
    // exactly as a real node's processor seeds them.
    let (obs_slots, obs_receivers) =
        super::common::observer_slot_channels(&["watch", "watched", "spare"]);
    peppylib::services::observation_update::listen_for_observation_update(
        &node_messenger,
        &core_node_name,
        "rec_1",
        test_node_target("recorder"),
        obs_slots,
    )
    .await
    .expect("observation_update service should start");

    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = r#"{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {
                    source: { name: "robot_arm:v1" },
                    instances: [
                        {
                            instance_id: "arm_1",
                            links: { controller: { vacant: "watched only: nothing drives this arm" } }
                        },
                        {
                            instance_id: "arm_2",
                            links: { controller: { vacant: "watched only: nothing drives this arm" } }
                        }
                    ]
                },
                {
                    source: { name: "recorder:v1" },
                    instances: [{
                        instance_id: "rec_1",
                        links: { watch: "arm_1", watched: ["arm_2", "arm_1"] }
                    }]
                }
            ]
        }"#;
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");
    register_repo_caches(
        serve.temp_dir(),
        &[
            ("robot_arm", "v1", &arm_path),
            ("recorder", "v1", &recorder_path),
        ],
    );

    StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(120))),
    }
    .execute(&ctx)
    .expect("launch with an observer should succeed");

    // By the time launch returns, every observer slot holds its complete member
    // set, each member pinned to its source's producer-side `controller` slot at
    // a live generation.
    let slot_members = |link_id: &str| -> Vec<peppylib::messaging::ObservedMemberState> {
        obs_receivers[link_id].borrow().members.clone()
    };

    let watch = slot_members("watch");
    assert_eq!(watch.len(), 1, "a `one` slot holds exactly its one member");
    assert_eq!(watch[0].source.producer.instance_id, "arm_1");
    assert_eq!(watch[0].source.source_link_id, "controller");
    assert!(watch[0].source_live, "the source is Running, so it is live");
    assert!(
        watch[0].source_generation >= 1,
        "a live source carries a bumped incarnation generation, got {}",
        watch[0].source_generation
    );

    let watched = slot_members("watched");
    assert_eq!(
        watched
            .iter()
            .map(|member| member.source.producer.instance_id.as_str())
            .collect::<Vec<_>>(),
        ["arm_2", "arm_1"],
        "a multi slot holds its members in launcher order, not sorted"
    );
    assert!(
        watched.iter().all(|member| member.source_live
            && member.source.source_link_id == "controller"
            && member.source_generation >= 1),
        "every member is pinned to its source's participant slot at a live generation: {watched:?}"
    );

    assert!(
        slot_members("spare").is_empty(),
        "a `zero_or_more` slot the launcher omits boots with an empty member set"
    );

    // The other boundary: the boot config the recorder's process actually
    // received. A floored slot rejects an empty seed at node construction, so a
    // real observer could not even start unseeded; this asserts what the daemon
    // wrote, which the live delivery above would otherwise mask.
    let [boot] = read_runtime_config_dumps([&recorder_dump]).await;
    let boot = expect_runtime_config(boot, "recorder", &recorder_dump);
    let seeds = &boot.node_instance.observation_seeds;

    let watch_seed = seeds
        .get("watch")
        .expect("a `one` slot must be seeded, or the node cannot construct");
    let [seeded] = watch_seed.as_slice() else {
        panic!(
            "a `one` slot seeds exactly one member, got {}",
            watch_seed.len()
        );
    };
    assert_eq!(seeded.source.instance_id, "arm_1");
    assert_eq!(seeded.source.core_node, core_node_name);
    assert_eq!(seeded.source_link_id, "controller");

    assert_eq!(
        seeds
            .get("watched")
            .expect("a `one_or_more` slot must be seeded too")
            .iter()
            .map(|member| member.source.instance_id.as_str())
            .collect::<Vec<_>>(),
        ["arm_2", "arm_1"],
        "a multi slot seeds its members in launcher order, not sorted"
    );

    assert!(
        !seeds.contains_key("spare"),
        "a `zero_or_more` slot the launcher omits has nothing to seed: {seeds:?}"
    );

    end_instances(instances, &ctx, &["rec_1", "arm_1", "arm_2"]);
}

/// A required pairing slot with neither a `links:` entry (on either
/// side) nor a `{ vacant: "<why>" }` opt-out fails the launch at validation,
/// before anything is added or spawned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_launch_rejects_uncovered_pairing_slot() {
    let serve = ServeCommandEmulation::with_mock()
        .await
        .expect("failed to create serve emulation");

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let ctx = serve_app_context(&serve, nodes_dir.path());

    let git_hash = read_daemon_git_hash(serve.daemon_state_path());
    let run_cmd = vec!["sleep".to_string(), "5".to_string()];
    let arm_path = write_node_config_for_helper(
        nodes_dir.path(),
        "robot_arm",
        "v1",
        &git_hash,
        &run_cmd,
        Some(
            r#"{ pairings: [{ name: "arm_link", tag: "v1", role: "arm", link_id: "controller" }] }"#,
        ),
        None,
        Some(
            r#"{ topics: {
                emits: [{ link_id: "controller", name: "joint_states" }],
                consumes: [{ link_id: "controller", name: "joint_commands" }]
            } }"#,
        ),
    );

    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = r#"{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {
                    source: { name: "robot_arm:v1" },
                    instances: [{ instance_id: "arm_1" }]
                }
            ]
        }"#;
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");
    register_repo_caches(serve.temp_dir(), &[("robot_arm", "v1", &arm_path)]);

    let err = StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(60))),
    }
    .execute(&ctx)
    .expect_err("an uncovered required pairing slot must fail the launch");
    let msg = err.to_string();
    assert!(
        msg.contains("controller")
            && msg.contains("--link")
            && msg.contains(r#"`cardinality: "zero_or_one"`"#),
        "the failure should name the uncovered slot, the pairing key and the manifest key: {msg}"
    );
    assert_daemon_failure(&msg, PeppyFailureKind::Rejected, "controller");
    assert!(
        msg.contains("if it is meant to run empty, declare"),
        "the vacancy must be offered only behind the manifest change, never as a standalone \
         fix: {msg}"
    );
}

/// A launcher file may only reference nodes by `name:tag`: a path-shaped
/// `local:` source fails the launch with an error naming the offending key.
/// Local nodes become resolvable by registering their directory with
/// `peppy repo add <path>` instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_launch_rejects_a_path_shaped_deployment_source() {
    let serve = ServeCommandEmulation::with_mock()
        .await
        .expect("failed to create serve emulation");

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let ctx = serve_app_context(&serve, nodes_dir.path());

    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        deployments: [
            {
                source: { local: "./uvc_camera" },
                instances: [{ instance_id: "camera_front" }]
            }
        ]
    }"#;
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");

    let err = StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(60))),
    }
    .execute(&ctx)
    .expect_err("a path-shaped deployment source must fail the launch");
    let msg = err.to_string();
    assert!(
        msg.contains("local"),
        "the error should name the offending key: {msg}"
    );
}

/// The first real consumer of observer cardinality, end to end over the
/// checked-in hub fixtures: a teleoperation panel whose four observer slots are
/// all `zero_or_more`, so one launch exercises every shape the feature has.
///
/// The stack is a backbone, two paired arm limbs and one paired gripper limb.
/// The commander links `observed_joints` to both followers (an ordered
/// two-member set), `commanded_joints` to one leader (a one-member set),
/// `observed_grippers` to the explicit empty set, and omits `commanded_grippers`
/// entirely. Its `recorder` producer slot is `zero_or_more` and left unbound, so
/// the same launch also covers the producer-side empty set the panel hides its
/// recording controls behind.
///
/// What it proves that the narrower observer tests do not: the plan's order
/// survives all the way to the node (member N is the deployment's Nth entry, so
/// the panel can pair a readout card with its own Nth command slot), the two
/// ways of writing "observes nothing" both arrive as an empty set, and one
/// member going down moves only its own member.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stack_launch_serves_a_commander_panels_observer_slots() {
    let instances = InstanceLifetime::new();
    let serve = ServeCommandEmulation::with_honez()
        .await
        .expect("failed to create honez serve emulation");
    let core_node_name = serve.core_node_name().to_string();

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let ctx = serve_app_context(&serve, nodes_dir.path());

    // The pairing and contract documents the fixtures reference.
    let repo_dir = tempfile::tempdir().expect("temp repo dir");
    stage_hub_docs(
        repo_dir.path(),
        &["joint_link", "gripper_link"],
        &["openarm_governor_control"],
    );
    super::common::seed_docs_repo(&serve, &ctx, repo_dir.path());

    let git_hash = read_daemon_git_hash(serve.daemon_state_path());
    let run_cmd = instances.keep_alive_argv();
    // The commander snapshots its own boot config so the producer-side empty
    // set can be read back from what the daemon actually assembled.
    let dump_dir = tempfile::tempdir().expect("temp dump dir");
    let commander_dump = dump_dir.path().join("commander.json5");
    let commander_run_cmd = runtime_config_dumping_run_cmd(&commander_dump, &instances);

    // `lerobot_recorder` is staged but never instantiated: the commander's
    // `recorder` slot is `zero_or_more`, so the deployment binds nothing to it,
    // and the manifest still has to resolve.
    let fixtures = [
        "openarm_backbone",
        "lerobot_recorder",
        "openarm_joint_leader",
        "openarm_joint_follower",
        "openarm_gripper_leader",
        "openarm_gripper_follower",
    ];
    let mut staged: Vec<(&str, &str, PathBuf)> = fixtures
        .iter()
        .map(|name| {
            (
                *name,
                "v1",
                stage_hub_fixture_node(nodes_dir.path(), name, &git_hash, &run_cmd),
            )
        })
        .collect();
    staged.push((
        "openarm_web_commander",
        "v1",
        stage_hub_fixture_node(
            nodes_dir.path(),
            "openarm_web_commander",
            &git_hash,
            &commander_run_cmd,
        ),
    ));
    register_repo_caches(
        serve.temp_dir(),
        &staged
            .iter()
            .map(|(name, tag, dir)| (*name, *tag, dir.as_path()))
            .collect::<Vec<_>>(),
    );

    // Every instance's framework services, impersonated from the test process:
    // the fixtures' run_cmd is a keep-alive shell, not a peppylib node.
    let node_messenger = MessengerHandle::from_shared(serve.messenger());
    for (node_name, instance_id) in [
        ("openarm_backbone", "backbone_inst"),
        ("lerobot_recorder", "recorder_inst"),
        ("openarm_web_commander", "commander_inst"),
    ] {
        emulate_node_services(&node_messenger, &core_node_name, node_name, instance_id).await;
    }
    // The limbs pair with each other, so each also carries a `peer_update`
    // endpoint.
    for (node_name, instance_id) in [
        ("openarm_joint_leader", "leader_1"),
        ("openarm_joint_leader", "leader_2"),
        ("openarm_joint_follower", "follower_1"),
        ("openarm_joint_follower", "follower_2"),
        ("openarm_gripper_leader", "grip_leader_1"),
        ("openarm_gripper_follower", "grip_follower_1"),
    ] {
        emulate_pairing_node_services(
            &node_messenger,
            &core_node_name,
            node_name,
            instance_id,
            "limb",
            config::node::Cardinality::ZeroOrOne,
        )
        .await;
    }
    // One observation watch per declared observer slot, as a real node's
    // processor seeds them.
    let (obs_senders, obs_receivers) = super::common::observer_slot_channels(&[
        "observed_joints",
        "commanded_joints",
        "observed_grippers",
        "commanded_grippers",
    ]);
    let _obs_handle = peppylib::services::observation_update::listen_for_observation_update(
        &node_messenger,
        &core_node_name,
        "commander_inst",
        test_node_target("openarm_web_commander"),
        obs_senders,
    )
    .await
    .expect("observation_update service should start");

    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = r#"{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {
                    source: { name: "openarm_backbone:v1" },
                    instances: [{ instance_id: "backbone_inst" }]
                },
                {
                    // Present in the stack but bound to nothing: the
                    // commander's `recorder` slot is `zero_or_more`, and
                    // omitting it must mean the empty set rather than
                    // "bind whatever happens to be running".
                    source: { name: "lerobot_recorder:v1" },
                    instances: [{ instance_id: "recorder_inst" }]
                },
                {
                    source: { name: "openarm_joint_leader:v1" },
                    instances: [
                        { instance_id: "leader_1", links: { limb: "follower_1" } },
                        { instance_id: "leader_2", links: { limb: "follower_2" } }
                    ]
                },
                {
                    source: { name: "openarm_joint_follower:v1" },
                    instances: [
                        { instance_id: "follower_1" },
                        { instance_id: "follower_2" }
                    ]
                },
                {
                    source: { name: "openarm_gripper_leader:v1" },
                    instances: [{ instance_id: "grip_leader_1", links: { limb: "grip_follower_1" } }]
                },
                {
                    source: { name: "openarm_gripper_follower:v1" },
                    instances: [{ instance_id: "grip_follower_1" }]
                },
                {
                    source: { name: "openarm_web_commander:v1" },
                    instances: [{
                        instance_id: "commander_inst",
                        links: {
                            backbone: "backbone_inst",
                            // Two followers, in the order the panel reads them
                            // back and pairs with its own command slots.
                            observed_joints: ["follower_1", "follower_2"],
                            commanded_joints: ["leader_1"],
                            // The explicit empty set, next to the omitted
                            // `commanded_grippers` and the omitted `recorder`.
                            observed_grippers: []
                        }
                    }]
                }
            ]
        }"#;
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");

    StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(180))),
    }
    .execute(&ctx)
    .expect("launching the commander panel stack should succeed");

    // The unbound `zero_or_more` producer slot reaches the node as an explicit
    // empty set, so the panel's "is there a recorder?" branch is a set size and
    // never a missing key.
    let [commander_config] = read_runtime_config_dumps([&commander_dump]).await;
    let runtime_config = expect_runtime_config(commander_config, "commander", &commander_dump);
    let recorder = runtime_config
        .node_instance
        .slot_bindings
        .get("recorder")
        .expect("an unbound zero_or_more slot still materializes");
    assert!(
        recorder.is_empty(),
        "the recorder slot binds nothing in this deployment: {recorder:?}"
    );
    assert_eq!(
        runtime_config.node_instance.slot_bindings["backbone"]
            .producers()
            .map(|producer| producer.instance_id.as_str())
            .collect::<Vec<_>>(),
        ["backbone_inst"]
    );

    let slot_members = |link_id: &str| -> Vec<peppylib::messaging::ObservedMemberState> {
        obs_receivers[link_id].borrow().members.clone()
    };
    let observed_instances = |link_id: &str| -> Vec<String> {
        slot_members(link_id)
            .iter()
            .map(|member| member.source.producer.instance_id.clone())
            .collect()
    };

    assert_eq!(
        observed_instances("observed_joints"),
        ["follower_1", "follower_2"],
        "the panel reads its followers in the order the launcher wrote them"
    );
    assert_eq!(observed_instances("commanded_joints"), ["leader_1"]);
    assert!(
        slot_members("observed_joints")
            .iter()
            .chain(slot_members("commanded_joints").iter())
            .all(|member| member.source_live && member.source.source_link_id == "limb"),
        "every observed member is pinned to its source's participant slot and live"
    );
    for empty_slot in ["observed_grippers", "commanded_grippers"] {
        assert!(
            slot_members(empty_slot).is_empty(),
            "`{empty_slot}` observes nothing, whether written as [] or omitted"
        );
    }

    // One followed limb going down moves only its own member: the panel greys
    // that readout card and keeps the rest live.
    NodeCommand {
        command: NodeCommands::Stop {
            instance_id: "follower_2".to_string(),
        },
    }
    .execute(&ctx)
    .expect("stopping one observed follower should succeed");

    let members = slot_members("observed_joints");
    assert_eq!(
        members
            .iter()
            .map(|member| member.source.producer.instance_id.as_str())
            .collect::<Vec<_>>(),
        ["follower_1", "follower_2"],
        "a stopped source keeps its position in the set"
    );
    assert!(
        members[0].source_live,
        "the untouched member stays live: {:?}",
        members[0]
    );
    assert!(
        !members[1].source_live,
        "the stopped member reports source_live=false: {:?}",
        members[1]
    );

    end_instances(
        instances,
        &ctx,
        &[
            "commander_inst",
            "recorder_inst",
            "grip_follower_1",
            "grip_leader_1",
            "follower_1",
            "leader_2",
            "leader_1",
            "backbone_inst",
        ],
    );
}

/// A `zero_or_more` node dependency whose node the launcher does not deploy
/// at all: the launch must treat the absent dependency as the slot's admitted
/// empty set, not a missing node. The dependency stays resolvable through the
/// repository cache (add-time codegen still needs its exposed interfaces for
/// the consumer's consumed-service module), but no instance of it exists
/// anywhere in the stack, and the consumer must come up with the slot empty.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_launch_allows_absent_node_dependency_on_an_empty_admitting_slot() {
    // Instances must stay in the stack until the assertions below have read
    // them; a fixed `sleep` would make that a race against machine load.
    let instances = InstanceLifetime::new();
    let serve = ServeCommandEmulation::with_mock()
        .await
        .expect("failed to create serve emulation");
    let core_node_name = serve.core_node_name().to_string();

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let dump_dir = tempfile::tempdir().expect("failed to create temp dump directory");
    let consumer_dump = dump_dir.path().join("consumer.json5");

    let recorder_name = "optdep_recorder";
    let consumer_name = "optdep_consumer";
    let node_tag = "v1";
    let consumer_instance_id = "optdep_cons_inst";
    let link_id = "recorder";
    let git_hash = read_daemon_git_hash(serve.daemon_state_path());

    // The optional dependency exposes a service the consumer consumes, so the
    // consumer's codegen cannot skip resolving it: absence from the stack must
    // fall through to the repository cache.
    let recorder_run_cmd = instances.keep_alive_argv();
    let recorder_interfaces = r#"{
        services: {
            exposes: [{
                name: "finish_session",
                description: "A test service.",
                response_message_format: { episodes_recorded: "u32" }
            }]
        }
    }"#;
    let recorder_path = write_node_config_for_helper(
        nodes_dir.path(),
        recorder_name,
        node_tag,
        &git_hash,
        &recorder_run_cmd,
        None,
        None,
        Some(recorder_interfaces),
    );

    let consumer_run_cmd = runtime_config_dumping_run_cmd(&consumer_dump, &instances);
    let consumer_depends_on = format!(
        r#"{{ nodes: [{{ name: "{recorder_name}", tag: "{node_tag}", link_id: "{link_id}", cardinality: "zero_or_more" }}] }}"#
    );
    let consumer_interfaces = format!(
        r#"{{ services: {{ consumes: [{{ link_id: "{link_id}", name: "finish_session" }}] }} }}"#
    );
    let consumer_path = write_node_config_for_helper(
        nodes_dir.path(),
        consumer_name,
        node_tag,
        &git_hash,
        &consumer_run_cmd,
        Some(&consumer_depends_on),
        None,
        Some(&consumer_interfaces),
    );

    let ctx = serve_app_context(&serve, nodes_dir.path());

    // The dummy `sh` consumer does not expose the framework services, so
    // impersonate them from the test process.
    let node_messenger = MessengerHandle::from_shared(serve.messenger());
    emulate_node_services(
        &node_messenger,
        &core_node_name,
        consumer_name,
        consumer_instance_id,
    )
    .await;

    // The launcher deploys only the consumer. The recorder is registered in
    // the repository cache but appears in no deployment and no binding.
    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = format!(
        r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {{
                    source: {{ name: "{consumer_name}:{node_tag}" }},
                    instances: [{{ instance_id: "{consumer_instance_id}" }}]
                }}
            ]
        }}"#
    );
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");
    register_repo_caches(
        serve.temp_dir(),
        &[
            (recorder_name, node_tag, &recorder_path),
            (consumer_name, node_tag, &consumer_path),
        ],
    );

    StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(120))),
    }
    .execute(&ctx)
    .expect("a launch omitting a zero_or_more node dependency should succeed");

    // The consumer boots with the slot as an explicit empty set, mirroring the
    // in-stack-but-unbound case the commander panel test pins.
    let [consumer_config] = read_runtime_config_dumps([&consumer_dump]).await;

    end_instances(instances, &ctx, &[consumer_instance_id]);

    let consumer_config = expect_runtime_config(consumer_config, "consumer", &consumer_dump);
    let recorder_slot = consumer_config
        .node_instance
        .slot_bindings
        .get(link_id)
        .expect("an unbound zero_or_more slot still materializes as the empty set");
    assert!(
        recorder_slot.is_empty(),
        "no recorder exists anywhere in this stack: {recorder_slot:?}"
    );

    let messenger_handle = ctx
        .messenger_handle()
        .expect("messenger handle should be available");
    let graph = stack_graph(messenger_handle, &core_node_name).await;
    assert!(
        graph.find_node(consumer_name, node_tag).is_some(),
        "the consumer should be in the stack. Got: {:?}",
        graph
            .nodes
            .iter()
            .map(core_node_api::SerializedNode::label)
            .collect::<Vec<_>>()
    );
    // The dependency's config still joins the stack: the deployment's pinned
    // closure carries every dependency, and the batch add materializes the
    // ones the stack does not hold, exactly as `peppy node add <name>:<tag>`
    // does. What the empty slot guarantees is that no instance of it runs.
    let recorder_node = graph.find_node(recorder_name, node_tag).unwrap_or_else(|| {
        panic!(
            "the dependency's config arrives with the deployment's pinned closure. Got: {:?}",
            graph
                .nodes
                .iter()
                .map(core_node_api::SerializedNode::label)
                .collect::<Vec<_>>()
        )
    });
    assert_eq!(
        recorder_node.instance_count(),
        0,
        "no instance of the absent dependency may run"
    );
}

/// The admitted absence never reaches past the binding layer for a
/// `zero_or_one` slot: its node may be missing from the deployment, but the
/// slot must still be linked or written vacant, so a launcher that omits both
/// is refused at binding validation rather than passed through or misreported
/// as a missing node.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_launch_still_requires_vacancy_for_an_absent_zero_or_one_dependency() {
    let serve = ServeCommandEmulation::with_mock()
        .await
        .expect("failed to create serve emulation");

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let recorder_name = "optdep_zoo_recorder";
    let consumer_name = "optdep_zoo_consumer";
    let node_tag = "v1";
    let link_id = "recorder";
    let git_hash = read_daemon_git_hash(serve.daemon_state_path());

    let recorder_path = write_minimal_node_config(
        nodes_dir.path(),
        recorder_name,
        node_tag,
        &git_hash,
        &["sh", "-c", "exit 0"],
    );
    let consumer_run_cmd = vec!["sh".to_string(), "-c".to_string(), "exit 0".to_string()];
    let consumer_depends_on = format!(
        r#"{{ nodes: [{{ name: "{recorder_name}", tag: "{node_tag}", link_id: "{link_id}", cardinality: "zero_or_one" }}] }}"#
    );
    let consumer_path = write_node_config_for_helper(
        nodes_dir.path(),
        consumer_name,
        node_tag,
        &git_hash,
        &consumer_run_cmd,
        Some(&consumer_depends_on),
        None,
        None,
    );

    let ctx = serve_app_context(&serve, nodes_dir.path());

    // Neither a link nor a `{ vacant: ... }` entry for the slot.
    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    let launcher_json5 = format!(
        r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {{
                    source: {{ name: "{consumer_name}:{node_tag}" }},
                    instances: [{{ instance_id: "optdep_zoo_inst" }}]
                }}
            ]
        }}"#
    );
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");
    register_repo_caches(
        serve.temp_dir(),
        &[
            (recorder_name, node_tag, &recorder_path),
            (consumer_name, node_tag, &consumer_path),
        ],
    );

    let err = StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(120))),
    }
    .execute(&ctx)
    .expect_err("an uncovered zero_or_one slot must fail the launch");
    let msg = err.to_string();
    assert!(
        msg.contains(link_id) && msg.contains("zero_or_one"),
        "the refusal should name the uncovered slot, not a missing node: {msg}"
    );
    assert!(
        !msg.contains("does not exist in the stack"),
        "the absent node itself is admitted; only the slot coverage is refused: {msg}"
    );
    assert_daemon_failure(&msg, PeppyFailureKind::Rejected, link_id);
}

/// A composed launch, end to end: the launcher declares a `backend` axis
/// whose two options deploy the same registered node under different
/// instance ids, and an optional `extras` axis whose option's adjustments
/// touch both candidates (one of which is absent in any given selection, so
/// the launch also exercises the skip). `--with` picks beta and the extras;
/// what runs is the flattened single deployment, and the coordinator echoes
/// the full resolution before anything starts. The launcher also declares a
/// constraint this selection satisfies, so a satisfied constraint is shown
/// not to stand in a real launch's way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stack_launch_flattens_a_composed_launcher() {
    let serve = ServeCommandEmulation::with_mock()
        .await
        .expect("failed to create serve emulation");
    let shared_messenger = serve.messenger();
    let core_node_name = serve.core_node_name().to_string();

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let node_name = "compose_flip_node";
    let node_tag = "v1";
    let instance_id = "beta_inst";
    let git_hash = read_daemon_git_hash(serve.daemon_state_path());
    let node_path = write_minimal_node_config(
        nodes_dir.path(),
        node_name,
        node_tag,
        &git_hash,
        &["sh", "-c", "exit 0"],
    );
    // The launched instance must outlive the post-launch stack-list check,
    // so tie it to the test instead of a fixed sleep.
    let instances = InstanceLifetime::new();
    peppy::test_support::override_run_cmd_while(
        &node_path.join(NODE_CONFIG_FILE),
        &instances.sentinel(),
    );
    // Model a node that releases its keep-alive when asked to shut down, so
    // the teardown at the end of the test does not wait out a grace period.
    let node_messenger = MessengerHandle::from_shared(Arc::clone(&shared_messenger));
    let (_shutdown_handle, shutdown_rx) = listen_for_shutdown(
        &node_messenger,
        &core_node_name,
        instance_id,
        test_node_target(node_name),
    )
    .await
    .expect("node shutdown service should start");
    tokio::spawn(async move {
        let _ = shutdown_rx.await;
        drop(instances);
    });

    let ctx = serve_app_context(&serve, nodes_dir.path());

    let log_capture = LogCapture::new();
    let _guard = log_capture.install();

    register_repo_caches(serve.temp_dir(), &[(node_name, node_tag, &node_path)]);

    emulate_startup_services(&node_messenger, &core_node_name, node_name, instance_id).await;

    let launcher_path = nodes_dir.path().join("composed_launcher.json5");
    let deployment = |instance_id: &str| {
        format!(
            r#"{{
                source: {{ name: "{node_name}:{node_tag}" }},
                instances: [{{ instance_id: "{instance_id}", core_node: "worker" }}]
            }}"#
        )
    };
    let launcher_json5 = format!(
        r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            core_nodes: [{{ optional: "worker" }}],
            components: [
                {{
                    name: "backend",
                    options: {{
                        alpha: {{ deployments: [{}] }},
                        beta: {{ deployments: [{}] }},
                    }},
                }},
                {{
                    name: "extras",
                    cardinality: "zero_or_one",
                    options: {{
                        on: {{ adjustments: [
                            {{ target: "alpha_inst", set_arguments: {{ tuned: true }} }},
                            {{ target: "beta_inst", set_arguments: {{ tuned: true }} }},
                        ] }},
                    }},
                }},
            ],
            constraints: [
                {{ when: {{ extras: "on" }}, requires: [{{ backend: "beta" }}],
                   reason: "the extras tune only the beta backend" }},
            ],
            deployments: [{{ backend: "alpha" }}],
        }}"#,
        deployment("alpha_inst"),
        deployment("beta_inst"),
    );
    fs::write(&launcher_path, launcher_json5).expect("launcher config should be writable");

    StackCommand {
        command: StackCommands::Launch(LauncherArgs {
            with: LaunchWords {
                words: vec!["beta".parse().unwrap(), "extras=on".parse().unwrap()],
            },
            ..launcher_args(launcher_path, Some(120))
        }),
    }
    .execute(&ctx)
    .expect("composed launch should succeed");

    let logs = log_capture.logs();
    assert!(
        logs.contains("components: backend=beta  extras=on"),
        "the coordinator's echo of the full resolution should reach the CLI: {logs}"
    );

    assert!(
        logs.contains(&format!(
            "Optional core node link `worker` defaults to coordinator `{core_node_name}`"
        )),
        "{logs}"
    );

    let graph = stack_graph(
        ctx.messenger_handle()
            .expect("messenger handle should be available"),
        &core_node_name,
    )
    .await;
    let running: Vec<String> = graph
        .nodes
        .iter()
        .flat_map(|node| node.running_instance_ids())
        .map(str::to_owned)
        .collect();
    assert!(
        running.iter().any(|id| id == "beta_inst"),
        "the selected option's instance should be running. Got: {running:?}"
    );
    assert!(
        running.iter().all(|id| id != "alpha_inst"),
        "the unselected option's instance must not exist. Got: {running:?}"
    );
}

/// The words a `--with` sends are refused fast, caller-side, when the
/// launcher on disk can already say they are wrong: a flat launcher has
/// nothing to select, an unknown word names no option, and two options on
/// one axis are two answers to one question. Each refusal happens before
/// the daemon round-trip, naming what the operator should have typed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_launch_refuses_broken_selections_before_the_daemon_round_trip() {
    let serve = ServeCommandEmulation::with_mock()
        .await
        .expect("failed to create serve emulation");

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let ctx = serve_app_context(&serve, nodes_dir.path());

    let flat_launcher = nodes_dir.path().join("flat.json5");
    fs::write(
        &flat_launcher,
        r#"{ peppy_schema: "launcher/v1", description: ["A test launcher."], deployments: [] }"#,
    )
    .expect("flat launcher should be writable");
    let err = StackCommand {
        command: StackCommands::Launch(LauncherArgs {
            with: LaunchWords {
                words: vec!["mujoco".parse().unwrap()],
            },
            ..launcher_args(flat_launcher, Some(60))
        }),
    }
    .execute(&ctx)
    .expect_err("--with on a flat launcher must be refused");
    let msg = err.to_string();
    assert!(
        msg.contains("declares no `components`"),
        "the refusal should say what is missing: {msg}"
    );

    let composed_launcher = nodes_dir.path().join("composed.json5");
    fs::write(
        &composed_launcher,
        r#"{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            components: [
                { name: "robot",
                  options: { real: { deployments: [] }, mujoco: { deployments: [] } } },
                { name: "recorder", cardinality: "zero_or_one",
                  options: { on: { deployments: [] } } },
            ],
            deployments: [{ robot: "real" }],
        }"#,
    )
    .expect("composed launcher should be writable");

    let launch_with = |words: Vec<String>, path: PathBuf| {
        let words = words.iter().map(|word| word.parse().unwrap()).collect();
        StackCommand {
            command: StackCommands::Launch(LauncherArgs {
                with: LaunchWords { words },
                ..launcher_args(path, Some(60))
            }),
        }
        .execute(&ctx)
    };

    let msg = launch_with(vec!["isaac".to_owned()], composed_launcher.clone())
        .expect_err("an unknown word must be refused")
        .to_string();
    assert!(
        msg.contains("isaac") && msg.contains("`mujoco`, `real`") && msg.contains("`on`"),
        "the refusal should list every axis with its options: {msg}"
    );

    let msg = launch_with(
        vec!["mujoco".to_owned(), "robot=real".to_owned()],
        composed_launcher,
    )
    .expect_err("two options on one axis must be refused")
    .to_string();
    assert!(
        msg.contains("axis `robot`") && msg.contains("(`mujoco`, `robot=real`)"),
        "the refusal should name the axis and both words as they are written: {msg}"
    );

    // A selection the launcher's `constraints` refuse is caught by the same
    // caller-side preflight: the message opens with the choice that brought
    // the rule in, marks the axes the operator never named, and quotes the
    // author's reason. Here the violating axis is a DEFAULT: the operator
    // only typed `on`.
    let requires_launcher = nodes_dir.path().join("requires.json5");
    fs::write(
        &requires_launcher,
        r#"{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            components: [
                { name: "robot",
                  options: { real: { deployments: [] }, mujoco: { deployments: [] } } },
                { name: "recorder", cardinality: "zero_or_one",
                  options: { on: { deployments: [] } } },
            ],
            constraints: [
                { when: { recorder: "on" }, requires: [{ robot: "mujoco" }],
                  reason: "this recorder observes only the simulated arm" },
            ],
            deployments: [{ robot: "real" }],
        }"#,
    )
    .expect("constrained launcher should be writable");
    let msg = launch_with(vec!["on".to_owned()], requires_launcher)
        .expect_err("a constraint-violating selection must be refused")
        .to_string();
    assert!(
        msg.contains("selecting recorder=on") && msg.contains("`robot=mujoco`"),
        "the refusal should name the guard and the requirement: {msg}"
    );
    assert!(
        msg.contains("robot=real (from file)"),
        "the echo should mark the defaulted axis the operator never typed: {msg}"
    );
    assert!(
        msg.contains("observes only the simulated arm"),
        "the author's reason should reach the operator: {msg}"
    );

    // The `forbids` form refuses a combination directly.
    let forbids_launcher = nodes_dir.path().join("forbids.json5");
    fs::write(
        &forbids_launcher,
        r#"{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            components: [
                { name: "robot",
                  options: { real: { deployments: [] }, mujoco: { deployments: [] } } },
                { name: "recorder", cardinality: "zero_or_one",
                  options: { on: { deployments: [] } } },
            ],
            constraints: [
                { when: { robot: "mujoco" }, forbids: [{ recorder: "on" }],
                  reason: "the recorder films only the physical rig" },
            ],
            deployments: [{ robot: "real" }],
        }"#,
    )
    .expect("constrained launcher should be writable");
    let msg = launch_with(vec!["mujoco".to_owned(), "on".to_owned()], forbids_launcher)
        .expect_err("a forbidden combination must be refused")
        .to_string();
    assert!(
        msg.contains("selecting robot=mujoco")
            && msg.contains("forbids `recorder=on`")
            && msg.contains("films only the physical rig"),
        "the refusal should name the guard, the matched entry, and the reason: {msg}"
    );
}

/// `peppy stack resolve` needs no daemon: for a filesystem launcher it reads
/// the file where it stands, flattens the selection, and hands back the
/// plain `launcher/v1` document plus the audit report. The document is what
/// a launch would run; the report shows applied and skipped adjustments,
/// each with its origin.
#[test]
fn stack_resolve_prints_the_flat_launcher_and_report() {
    let dir = tempfile::tempdir().expect("temp dir");
    fs::create_dir_all(dir.path().join("fragments")).expect("fragments dir");
    fs::write(
        dir.path().join("fragments/recorder.json5"),
        r#"{
            peppy_schema: "launcher_fragment/v1",
            core_nodes: [{ optional: "recorder_host" }],
            deployments: [
                { source: { name: "recorder", tag: "v1" },
                  instances: [{ instance_id: "recorder_inst", core_node: "recorder_host" }] },
            ],
        }"#,
    )
    .expect("fragment");
    let launcher = dir.path().join("panel.json5");
    fs::write(
        &launcher,
        r#"{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            components: [
                { name: "robot",
                  options: {
                      real: { deployments: [] },
                      mujoco: { deployments: [
                          { source: { name: "sim", tag: "v1" },
                            instances: [{ instance_id: "sim_inst" }] } ] },
                  } },
                { name: "recorder", cardinality: "zero_or_one",
                  provides: ["recorder_inst"],
                  options: { on: {
                      fragments: ["fragments/recorder.json5"],
                      adjustments: [
                          { target: "panel_inst", add_links: { recorder: ["recorder_inst"] } },
                      ],
                  } } },
            ],
            adjustments: [
                { target: "sim_inst", set_arguments: { model: "openarm_v2" } },
            ],
            deployments: [
                { source: { name: "panel", tag: "v1" },
                  instances: [{ instance_id: "panel_inst",
                                links: { recorder: [] } }] },
                { robot: "real" },
            ],
        }"#,
    )
    .expect("launcher");

    let (dirs, _root) = empty_peppy_root();
    let (document, report) =
        resolve_rendered(&dirs, launcher, &["recorder=on".parse().unwrap()], &[])
            .expect("resolves");

    assert!(
        document.contains("recorder_inst") && document.contains("panel_inst"),
        "the flat document carries the launcher's own deployments and the selected fragment: {document}"
    );
    assert!(
        !document.contains("components"),
        "the flat document is an ordinary launcher with no composition keys: {document}"
    );
    assert!(
        document.contains("\"launcher/v1\""),
        "the document still declares the launcher schema: {document}"
    );

    let flat: serde_json::Value = json5::from_str(&document).unwrap();
    assert_eq!(
        flat["core_nodes"],
        serde_json::json!([{"optional": "recorder_host"}])
    );

    let report_text = report.join("\n");
    assert!(
        report_text.contains("components: robot=real (from file)  recorder=on"),
        "the report leads with the resolution: {report_text}"
    );
    assert!(
        report_text.contains("panel_inst.links.recorder")
            && report_text.contains("panel.json5, option `recorder.on`"),
        "the applied attach is listed with its origin: {report_text}"
    );
    assert!(
        report_text.contains("sim_inst") && report_text.contains("not in this selection"),
        "the launcher's top-level entry is listed as skipped: {report_text}"
    );
}

/// `peppy stack resolve` prints the `env_from_launch` of each instance after
/// the adjustments, names only, so the flat file launches the same: here
/// the declaration a launcher gives the brain of a shared fragment with the
/// adjustment that sets its models. A name the launch environment cannot
/// give is refused with the file, the instance and the variable.
#[test]
fn stack_resolve_prints_the_launch_variables_after_the_adjustments() {
    let dir = tempfile::tempdir().expect("temp dir");
    fs::create_dir_all(dir.path().join("fragments")).expect("fragments dir");
    fs::write(
        dir.path().join("fragments/brain.json5"),
        r#"{
            peppy_schema: "launcher_fragment/v1",
            deployments: [
                { source: { name: "vlm_router_brain", tag: "v1" },
                  instances: [{ instance_id: "brain_inst" }] },
            ],
        }"#,
    )
    .expect("fragment");
    let launcher = dir.path().join("arm.json5");
    fs::write(
        &launcher,
        r#"{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            components: [
                { name: "brain", options: { vlm_router_brain: "fragments/brain.json5" } },
            ],
            adjustments: [
                { target: "brain_inst", when: { brain: "vlm_router_brain" },
                  set_arguments: { perception_model: "gemini-robotics-er-2-preview",
                                   manipulation_model: "gemini-robotics-er-2-preview" },
                  set_env_from_launch: { required: ["GEMINI_API_KEY"] } },
            ],
            deployments: [{ brain: "vlm_router_brain" }],
        }"#,
    )
    .expect("launcher");

    let (dirs, _root) = empty_peppy_root();
    let (document, report) = resolve_rendered(&dirs, launcher.clone(), &[], &[]).expect("resolves");
    let flat = daemon_config::launcher::PeppyLauncherParser::from_content(&document)
        .expect("the flat document parses");
    let brain = &flat.deployments[0].instances[0];
    assert_eq!(
        brain
            .env_from_launch
            .required()
            .map(LaunchVariable::as_str)
            .collect::<Vec<_>>(),
        ["GEMINI_API_KEY"],
        "{document}"
    );
    let report_text = report.join("\n");
    assert!(
        report_text
            .contains(r#"brain_inst.env_from_launch: {} -> {"required":["GEMINI_API_KEY"]}"#),
        "{report_text}"
    );

    fs::write(
        &launcher,
        fs::read_to_string(&launcher)
            .unwrap()
            .replace(r#"["GEMINI_API_KEY"]"#, r#"["PYTHONPATH"]"#),
    )
    .unwrap();
    let refusal = resolve_rendered(&dirs, launcher, &[], &[])
        .expect_err("a name the CLI never forwards")
        .to_string();
    assert!(
        refusal.contains("arm.json5")
            && refusal.contains("adjustments[0].set_env_from_launch")
            && refusal.contains("`PYTHONPATH` is never forwarded by the CLI"),
        "{refusal}"
    );
}

/// `peppy stack resolve` writes both lists of a declaration back in the flat
/// file, and gives one report line for each name: a name that the launch
/// needs, and a name that the launch takes when the shell that launches
/// holds it, each with the instance that takes it. The command reads no
/// environment, so it resolves a launcher whose required name no shell
/// holds, and the flat file that it prints reports the same lines.
#[test]
fn stack_resolve_reports_the_required_and_the_optional_names_with_their_instances() {
    let dir = tempfile::tempdir().expect("temp dir");
    let launcher = dir.path().join("arm.json5");
    fs::write(
        &launcher,
        format!(
            r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {{ source: {{ name: "vlm_router_brain", tag: "v1" }}, instances: [
                    {{ instance_id: "brain_inst", env_from_launch: {} }},
                ] }},
                {{ source: {{ name: "camera", tag: "v1" }}, instances: [
                    {{ instance_id: "camera_inst",
                       env_from_launch: {{ required: ["CAMERA_SERIAL"], optional: ["GEMINI_API_KEY"] }} }},
                ] }},
            ],
        }}"#,
            hosted_brain::DECLARATION
        ),
    )
    .expect("launcher");

    let (dirs, _root) = empty_peppy_root();
    let (document, report) = resolve_rendered(&dirs, launcher, &[], &[]).expect("resolves");
    let flat = daemon_config::launcher::PeppyLauncherParser::from_content(&document)
        .expect("the flat document parses");
    let brain = &flat.deployments[0].instances[0];
    assert_eq!(brain.env_from_launch.required().count(), 0, "{document}");
    assert_eq!(
        brain
            .env_from_launch
            .optional()
            .map(LaunchVariable::as_str)
            .collect::<Vec<_>>(),
        [
            "GEMINI_API_KEY",
            "OPENAI_COMPATIBLE_API_BASE",
            "OPENAI_COMPATIBLE_API_KEY"
        ],
        "{document}"
    );
    let variable_lines = |report: &[String]| -> Vec<String> {
        report
            .iter()
            .filter(|line| line.starts_with("launch variables: "))
            .cloned()
            .collect()
    };
    let expected = [
        "launch variables: the launch needs `CAMERA_SERIAL` from the shell that launches: \
         `camera_inst` requires it, and the launch starts it",
        "launch variables: the launch takes `GEMINI_API_KEY` from the shell that launches when \
         that shell holds it: `brain_inst` takes it when the launch holds it, and the launch \
         starts it; `camera_inst` takes it when the launch holds it, and the launch starts it",
        "launch variables: the launch takes `OPENAI_COMPATIBLE_API_BASE` from the shell that \
         launches when that shell holds it: `brain_inst` takes it when the launch holds it, and \
         the launch starts it",
        "launch variables: the launch takes `OPENAI_COMPATIBLE_API_KEY` from the shell that \
         launches when that shell holds it: `brain_inst` takes it when the launch holds it, and \
         the launch starts it",
    ];
    assert_eq!(variable_lines(&report), expected);

    let flat_launcher = dir.path().join("flat.json5");
    fs::write(&flat_launcher, &document).expect("flat launcher");
    let (flat_document, flat_report) =
        resolve_rendered(&dirs, flat_launcher, &[], &[]).expect("the flat launcher resolves");
    assert_eq!(flat_document, document);
    assert_eq!(variable_lines(&flat_report), expected);
}

/// A constraint refusal reaches `stack resolve` through the same `compose`
/// a launch runs, with no daemon involved; a legal sibling still flattens,
/// and the flat document carries no composition keys.
#[test]
fn stack_resolve_refuses_a_selection_the_constraints_exclude() {
    let dir = tempfile::tempdir().expect("temp dir");
    let launcher = dir.path().join("family.json5");
    fs::write(
        &launcher,
        r#"{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            components: [
                { name: "robot",
                  options: {
                      real: { deployments: [
                          { source: { name: "arm", tag: "v1" },
                            instances: [{ instance_id: "arm_inst" }] } ] },
                      mujoco: { deployments: [
                          { source: { name: "sim", tag: "v1" },
                            instances: [{ instance_id: "arm_inst" }] } ] },
                  } },
                { name: "cameras", cardinality: "zero_or_one",
                  options: { cameras: { deployments: [
                      { source: { name: "cam", tag: "v1" },
                        instances: [{ instance_id: "cam_inst" }] } ] } } },
            ],
            constraints: [
                { when: { cameras: "cameras" }, requires: [{ robot: "real" }],
                  reason: "the cameras film the physical rig" },
            ],
            deployments: [{ robot: "real" }],
        }"#,
    )
    .expect("launcher");

    let (dirs, _root) = empty_peppy_root();
    let err = resolve_rendered(
        &dirs,
        launcher.clone(),
        &["mujoco".parse().unwrap(), "cameras".parse().unwrap()],
        &[],
    )
    .expect_err("the refused member must not resolve");
    let msg = err.to_string();
    assert!(
        msg.contains("selecting cameras=cameras")
            && msg.contains("`robot=real`")
            && msg.contains("film the physical rig"),
        "the refusal names the guard, the requirement, and the reason: {msg}"
    );

    let (document, _report) = resolve_rendered(&dirs, launcher, &["cameras".parse().unwrap()], &[])
        .expect("the legal sibling resolves");
    assert!(
        document.contains("cam_inst") && document.contains("arm_inst"),
        "the flat document carries the selected options: {document}"
    );
    assert!(
        !document.contains("constraints"),
        "the flat document is an ordinary launcher with no composition keys: {document}"
    );
}

/// A peppy root whose nodes cache holds nothing, for resolve tests that are
/// about composition rather than the link rules: the check reports itself
/// skipped instead of reading whatever this machine's real caches hold.
/// Returns the dirs and the root, which is removed when the caller drops it.
fn empty_peppy_root() -> (daemon_config::consts::PeppyDirs, tempfile::TempDir) {
    let root = tempfile::tempdir().expect("temp peppy root");
    let dirs = daemon_config::consts::PeppyDirs::new(root.path());
    (dirs, root)
}

/// The node every pairing root publishes: one manifest declaring a single
/// optional pairing slot, which is what the pairing rules are judged on.
const VIEWER_PAIRING_MANIFEST: &str = r#"{
    peppy_schema: "node/v1",
    manifest: {
        name: "viewer",
        tag: "v1",
        description: ["A test node."],
        depends_on: {
            pairings: [
                { name: "camera_link", tag: "v1", role: "viewer",
                  link_id: "camera", cardinality: "zero_or_one" },
            ],
        },
    },
    execution: { language: "rust", run_cmd: ["./bin/viewer"] },
}"#;

/// A launcher deploying the viewer with its pairing slot neither paired nor
/// vacant, so whether the link rules ran is exactly whether it resolves.
const UNCOVERED_VIEWER_LAUNCHER: &str = r#"{
    peppy_schema: "launcher/v1",
    description: ["A test launcher."],
    deployments: [
        { source: { name: "viewer", tag: "v1" },
          instances: [{ instance_id: "viewer_inst" }] },
    ],
}"#;

/// The repository the git-backed root publishes the viewer from. Never
/// reached: the manifest is read from the checkout cache, and a test that
/// empties it asserts the skip rather than a fetch.
const VIEWER_REPO_URL: &str = "https://github.com/peppy-test/nodes-hub.git";

/// Where the git-backed root files the viewer inside that repository.
const VIEWER_REPO_MANIFEST_PATH: &str = "nodes/viewer/peppy.json5";

/// Writes the nodes cache of a root publishing [`VIEWER_PAIRING_MANIFEST`]
/// from `origin`, in the shape `repo refresh` writes.
fn write_viewer_nodes_cache(cache_dir: &Path, origin: &str) {
    fs::create_dir_all(cache_dir).expect("cache dir");
    // The links and the descriptions are serialized from the types `repo
    // refresh` writes, so a change to their shape reaches this fixture.
    let links = serde_json::to_string(&core_node::DeclaredLinks::default()).expect("links");
    let manifest = config::node::NodeConfigParser::from_content(VIEWER_PAIRING_MANIFEST)
        .expect("the viewer manifest parses")
        .manifest;
    let descriptions = serde_json::to_string(&core_node::CachedDescriptions::of_document(
        &manifest.description,
    ))
    .expect("descriptions");
    fs::write(
        cache_dir.join("nodes.json5"),
        format!(
            r#"[{{ node_name: "viewer", node_tag: "v1",
                  sha256: "{}",
                  origin: {origin},
                  links: {links},
                  descriptions: {descriptions} }}]"#,
            "0".repeat(64),
        ),
    )
    .expect("nodes cache");
}

/// A peppy root, a node manifest declaring one optional pairing slot, and a
/// nodes cache pointing at it, so `stack resolve` can hold a launcher to the
/// pairing rules without a daemon. Returns the dirs and the launcher dir;
/// the caller writes the launcher it wants judged.
fn peppy_root_with_pairing_node() -> (daemon_config::consts::PeppyDirs, tempfile::TempDir) {
    let root = tempfile::tempdir().expect("temp peppy root");
    let node_dir = root.path().join("nodes/viewer");
    fs::create_dir_all(&node_dir).expect("node dir");
    fs::write(node_dir.join("peppy.json5"), VIEWER_PAIRING_MANIFEST).expect("node manifest");
    write_viewer_nodes_cache(
        &root.path().join("cache"),
        &format!(
            r#"{{ source_type: "fs", path: "{}" }}"#,
            node_dir.join("peppy.json5").display()
        ),
    );
    let dirs = daemon_config::consts::PeppyDirs::new(root.path());
    (dirs, root)
}

/// Commits everything under `dir` as a fresh git repository and answers the
/// commit it recorded.
///
/// The identity and the timestamp are fixed here rather than read from the
/// host's git configuration, so a machine with no `user.email` configured, or
/// with commit signing turned on, produces the same repository as any other.
fn commit_worktree(dir: &Path) -> daemon_config::repository::GitCommit {
    let repository = git2::Repository::init(dir)
        .unwrap_or_else(|error| panic!("git init in {}: {error}", dir.display()));
    let mut index = repository.index().expect("the repository index");
    index
        .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
        .expect("staging the worktree");
    index.write().expect("writing the index");
    let tree_id = index.write_tree().expect("writing the tree");
    let tree = repository
        .find_tree(tree_id)
        .expect("reading back the tree");
    let author = git2::Signature::new(
        "peppy resolve fixture",
        "fixture@peppy.invalid",
        &git2::Time::new(0, 0),
    )
    .expect("the fixture commit signature should be valid");
    let commit = repository
        .commit(
            Some("HEAD"),
            &author,
            &author,
            "Fixture repository",
            &tree,
            &[],
        )
        .expect("committing the fixture repository");
    daemon_config::repository::GitCommit::parse(&commit.to_string())
        .expect("a git2 commit id is a full hash")
}

/// The same viewer published by a git repository: a checkout of one commit
/// under the checkout cache and a nodes cache entry naming that commit, which
/// is what a machine holds once `repo refresh` has read a hub. Returns the
/// dirs, the launcher dir, and the checkout the manifest is read from.
fn peppy_root_with_git_pairing_node()
-> (daemon_config::consts::PeppyDirs, tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().expect("temp peppy root");
    let clone = root.path().join("clone");
    let node_dir = clone.join("nodes/viewer");
    fs::create_dir_all(&node_dir).expect("node dir");
    fs::write(node_dir.join("peppy.json5"), VIEWER_PAIRING_MANIFEST).expect("node manifest");
    let commit = commit_worktree(&clone);

    let dirs = daemon_config::consts::PeppyDirs::new(root.path());
    let checkout = core_node::checkout_dir_for(&dirs, VIEWER_REPO_URL, &commit);
    fs::create_dir_all(dirs.git_checkouts_dir()).expect("checkout cache");
    fs::rename(&clone, &checkout).expect("adopting the clone as the cached checkout");
    write_viewer_nodes_cache(
        &root.path().join("cache"),
        &format!(
            r#"{{ source_type: "git", repo_url: "{VIEWER_REPO_URL}", repo_ref: "main",
                  commit: "{commit}", path: "{VIEWER_REPO_MANIFEST_PATH}" }}"#
        ),
    );
    (dirs, root, checkout)
}

/// A launcher that leaves a `zero_or_one` pairing slot neither paired nor
/// vacant fails `stack resolve` with the launch's own error, before any
/// image is built.
#[test]
fn stack_resolve_fails_a_zero_or_one_pairing_slot_left_uncovered() {
    let (dirs, root) = peppy_root_with_pairing_node();
    let launcher = root.path().join("solo.json5");
    fs::write(&launcher, UNCOVERED_VIEWER_LAUNCHER).expect("launcher");

    let err = resolve_rendered(&dirs, launcher, &[], &[])
        .expect_err("an uncovered zero_or_one pairing slot must not resolve");
    let msg = err.to_string();
    assert!(
        msg.contains("pairing slot `camera`")
            && msg.contains("cardinality `zero_or_one`")
            && msg.contains("with no pair"),
        "the refusal names the slot, its cardinality and the rule: {msg}"
    );
    assert!(
        msg.contains("vacant"),
        "the refusal offers the vacancy escape hatch: {msg}"
    );
}

/// The same launcher with the slot declared vacant resolves, and the report
/// says the link rules were actually checked rather than skipped.
#[test]
fn stack_resolve_accepts_a_vacant_pairing_slot_and_says_it_checked() {
    let (dirs, root) = peppy_root_with_pairing_node();
    let launcher = root.path().join("solo.json5");
    fs::write(
        &launcher,
        r#"{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                { source: { name: "viewer", tag: "v1" },
                  instances: [{ instance_id: "viewer_inst",
                                links: { camera: { vacant: "no camera in this test" } } }] },
            ],
        }"#,
    )
    .expect("launcher");

    let (_document, report) =
        resolve_rendered(&dirs, launcher, &[], &[]).expect("a vacant slot is covered");
    let report_text = report.join("\n");
    assert!(
        report_text.contains("link rules hold"),
        "the report confirms the rules ran: {report_text}"
    );
}

/// A deployment whose manifest is not in the nodes cache turns the check
/// into a named skip, never a silent pass and never a false error: the
/// pairing rules judge links by both endpoints' declarations, so a partial
/// item list must not be validated.
#[test]
fn stack_resolve_reports_the_check_skipped_when_a_manifest_is_missing() {
    let (dirs, root) = peppy_root_with_pairing_node();
    let launcher = root.path().join("solo.json5");
    fs::write(
        &launcher,
        r#"{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                { source: { name: "viewer", tag: "v1" },
                  instances: [{ instance_id: "viewer_inst" }] },
                { source: { name: "stranger", tag: "v1" },
                  instances: [{ instance_id: "stranger_inst" }] },
            ],
        }"#,
    )
    .expect("launcher");

    let (_document, report) =
        resolve_rendered(&dirs, launcher, &[], &[]).expect("a cache miss skips the link check");
    let report_text = report.join("\n");
    assert!(
        report_text.contains("link rules not checked")
            && report_text.contains("stranger:v1")
            && report_text.contains("not in the nodes cache"),
        "the skip names the missing manifest: {report_text}"
    );
    assert!(
        !report_text.contains("link rules hold"),
        "a skipped check must not also claim to have run: {report_text}"
    );
}

/// A cache entry whose path now holds a different node's manifest turns the
/// check into a named skip: the plan must never be judged against slot
/// declarations the deployed identity does not own.
#[test]
fn stack_resolve_reports_the_check_skipped_on_a_mislabeled_manifest() {
    let (dirs, root) = peppy_root_with_pairing_node();
    // The cached path stays the same; the file at it now declares another
    // node, as a stale cache after a rename does.
    let manifest = root.path().join("nodes/viewer/peppy.json5");
    fs::write(
        &manifest,
        r#"{
            peppy_schema: "node/v1",
            manifest: { name: "renamed_viewer", tag: "v1", description: ["A test node."] },
            execution: { language: "rust", run_cmd: ["./bin/renamed_viewer"] },
        }"#,
    )
    .expect("replacement manifest");
    let launcher = root.path().join("solo.json5");
    fs::write(&launcher, UNCOVERED_VIEWER_LAUNCHER).expect("launcher");

    let (_document, report) = resolve_rendered(&dirs, launcher, &[], &[])
        .expect("a mislabeled manifest skips the link check");
    let report_text = report.join("\n");
    assert!(
        report_text.contains("link rules not checked")
            && report_text.contains("declares `renamed_viewer:v1`"),
        "the skip names the identity the file actually declares: {report_text}"
    );
    assert!(
        !report_text.contains("link rules hold"),
        "a skipped check must not also claim to have run: {report_text}"
    );
}

/// An empty nodes cache (a machine that never ran `peppy repo refresh`)
/// keeps resolve usable and says the check was skipped.
#[test]
fn stack_resolve_reports_the_check_skipped_on_an_empty_cache() {
    let dir = tempfile::tempdir().expect("temp dir");
    let launcher = dir.path().join("solo.json5");
    fs::write(&launcher, UNCOVERED_VIEWER_LAUNCHER).expect("launcher");

    let (dirs, _root) = empty_peppy_root();
    let (_document, report) =
        resolve_rendered(&dirs, launcher, &[], &[]).expect("an empty cache skips the link check");
    let report_text = report.join("\n");
    assert!(
        report_text.contains("link rules not checked") && report_text.contains("repo refresh"),
        "the skip tells the user how to enable the check: {report_text}"
    );
}

/// A node a git repository publishes is judged like any other: its manifest
/// is read out of the checkout the caches already hold, so a launcher that
/// leaves a `zero_or_one` pairing slot uncovered fails here. This is the
/// shape every hub has, and a check that skipped it would pass every plan a
/// machine resolves against published nodes.
#[test]
fn stack_resolve_checks_link_rules_against_a_cached_git_checkout() {
    let (dirs, root, _checkout) = peppy_root_with_git_pairing_node();
    let launcher = root.path().join("solo.json5");
    fs::write(&launcher, UNCOVERED_VIEWER_LAUNCHER).expect("launcher");

    let err = resolve_rendered(&dirs, launcher, &[], &[])
        .expect_err("an uncovered zero_or_one pairing slot must not resolve");
    let msg = err.to_string();
    assert!(
        msg.contains("pairing slot `camera`")
            && msg.contains("cardinality `zero_or_one`")
            && msg.contains("with no pair"),
        "the refusal names the slot, its cardinality and the rule: {msg}"
    );
}

/// A git entry whose commit nothing on this machine has materialized turns
/// the check into a named skip: the command never fetches, so it says which
/// commit it could not read and what brings it down.
#[test]
fn stack_resolve_reports_the_check_skipped_when_a_git_checkout_is_missing() {
    let (dirs, root, checkout) = peppy_root_with_git_pairing_node();
    fs::remove_dir_all(&checkout).expect("emptying the checkout cache");
    let launcher = root.path().join("solo.json5");
    fs::write(&launcher, UNCOVERED_VIEWER_LAUNCHER).expect("launcher");

    let (_document, report) = resolve_rendered(&dirs, launcher, &[], &[])
        .expect("a commit no checkout holds skips the link check");
    let report_text = report.join("\n");
    assert!(
        report_text.contains("link rules not checked")
            && report_text.contains("viewer:v1")
            && report_text.contains("repo refresh"),
        "the skip names the node and how to materialize it: {report_text}"
    );
    assert!(
        !report_text.contains("link rules hold"),
        "a skipped check must not also claim to have run: {report_text}"
    );
}

/// A launcher over the pairing root: the cached viewer, a recorder that a
/// word turns on, and a robot that runs as copies. No cache holds the
/// recorder or the arm.
const VIEWER_FLEET_LAUNCHER: &str = r#"{
    peppy_schema: "launcher/v1",
    description: ["A test launcher."],
    components: [
        { name: "recorder", cardinality: "zero_or_one", options: { on: {
            deployments: [
                { source: { name: "recorder", tag: "v1" },
                  instances: [{ instance_id: "recorder_inst" }] },
            ],
        } } },
        { name: "robot", cardinality: "zero_or_more", options: { real: {
            deployments: [
                { source: { name: "arm", tag: "v1" },
                  instances: [{ instance_id: "arm_inst" }] },
            ],
        } } },
    ],
    deployments: [
        { source: { name: "viewer", tag: "v1" },
          instances: [{ instance_id: "viewer_inst",
                        links: { camera: { vacant: "no camera in this test" } } }] },
    ],
}"#;

/// A peppy root with the pairing node of [`peppy_root_with_pairing_node`]
/// and [`VIEWER_FLEET_LAUNCHER`] written in it. Returns the dirs, the root
/// and the path of the launcher.
fn fleet_root() -> (daemon_config::consts::PeppyDirs, tempfile::TempDir, PathBuf) {
    let (dirs, root) = peppy_root_with_pairing_node();
    let launcher = root.path().join("fleet.json5");
    fs::write(&launcher, VIEWER_FLEET_LAUNCHER).expect("launcher");
    (dirs, root, launcher)
}

/// The command `peppy stack resolve LAUNCHER --selections SELECTIONS` of the
/// built binary, with the peppy home at `root`.
fn resolve_selections_command(
    launcher: &Path,
    selections: &Path,
    root: &Path,
) -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_peppy"));
    command
        .args(["stack", "resolve"])
        .arg(launcher)
        .arg("--selections")
        .arg(selections)
        .env(config::consts::PEPPY_HOME_ENV, root);
    command
}

/// Each record of `stack resolve --selections` is the verdict `stack
/// resolve` gives for that selection alone, in the order of the input: the
/// flat launcher and the report, or the failure. A selection that fails
/// fails its own record, and the selections after it still resolve.
#[test]
fn stack_resolve_selections_answers_each_selection_as_a_lone_resolve_does() {
    let (dirs, _root, launcher) = fleet_root();
    let selections = parse_selections(
        r#"{}
{"with": ["recorder=on"]}
{"with": ["real"]}
{"with": ["on"], "join": ["real:alpha"]}
{"join": ["real:alpha", "real:bravo"], "with": ["bravo.missing=option"]}
{"join": ["real:alpha", "real:bravo"]}
"#,
    )
    .expect("the selections parse");

    let records = selection_records(&dirs, &launcher, &selections);

    let expected: Vec<serde_json::Value> = selections
        .iter()
        .map(|selection| record_of_a_lone_resolve(&dirs, &launcher, selection))
        .collect();
    assert_eq!(records, expected);
    let failed: Vec<bool> = records
        .iter()
        .map(|record| record.get("error").is_some())
        .collect();
    assert_eq!(
        failed,
        [false, false, true, false, true, false],
        "the two selections the launcher refuses fail alone: {records:#?}"
    );
    assert_eq!(
        records[5]["launcher"]["core_nodes"],
        serde_json::json!(["alpha", "bravo"]),
        "a record carries the flat launcher of its own selection"
    );
}

/// The launcher, the nodes cache and each node manifest are read one time
/// for all the selections of a resolver: a selection resolved after the
/// files are gone is still held to the link rules, which a resolve that
/// starts then cannot check.
#[test]
fn a_launcher_resolver_reads_the_launcher_and_the_caches_one_time() {
    let (dirs, root, launcher) = fleet_root();
    let resolver = LauncherResolver::load(&dirs, launcher.clone()).expect("the launcher loads");
    let checked = "checked over 1 node manifest(s)";
    let unchecked = "link rules not checked";

    // The recorder and the arm are in no cache, so only a plan of the viewer
    // alone is held to the link rules.
    let first = resolver
        .resolve(&[], &[])
        .expect("the bare launch resolves");
    assert!(
        first.report.iter().any(|line| line.contains(checked)),
        "{:?}",
        first.report
    );

    fs::remove_file(&launcher).expect("removing the launcher");
    fs::remove_dir_all(root.path().join("nodes")).expect("removing the node manifest");
    fs::remove_dir_all(root.path().join("cache")).expect("removing the nodes cache");

    let again = resolver
        .resolve(&[], &[])
        .expect("the bare launch resolves");
    assert_eq!(again.report, first.report);
    let with_recorder = resolver
        .resolve(&["recorder=on".parse().unwrap()], &[])
        .expect("the recorder selection resolves");
    assert!(
        with_recorder.report.iter().any(|line| {
            line.contains(unchecked) && line.contains("recorder:v1 (not in the nodes cache)")
        }) && !with_recorder
            .report
            .iter()
            .any(|line| line.contains("viewer:v1")),
        "the viewer's manifest is the one read before; the recorder's was never cached: {:?}",
        with_recorder.report
    );

    // A resolve that starts now reads the emptied root.
    fs::write(&launcher, VIEWER_FLEET_LAUNCHER).expect("launcher");
    let (_document, report) = resolve_rendered(&dirs, launcher, &[], &[]).expect("resolves");
    assert!(
        report.iter().any(|line| line.contains(unchecked)),
        "{report:?}"
    );
}

/// A line of the `--selections` input that is not a selection fails the whole
/// input, named by its number and by what is wrong with it.
#[test]
fn parse_selections_names_the_line_that_is_not_a_selection() {
    let cases = [
        ("{\"with\": [\"on\"]}\nnot json", "selections line 2: "),
        (
            "{\"words\": [\"on\"]}",
            "selections line 1: unknown field `words`",
        ),
        (
            "{}\n\n{}",
            "selections line 2: the line is empty; write `{}` for the launch with no word",
        ),
        (
            "{}\n{\"with\": [\"on\", \"\"]}",
            "selections line 2: `with` word ``: ",
        ),
        (
            "{\"join\": [\"real\"]}",
            "selections line 1: `join` copy `real`: ",
        ),
        (
            "{\"with\": \"on\"}",
            "selections line 1: invalid type: string \"on\", expected a sequence",
        ),
    ];
    for (input, expected) in cases {
        let message = parse_selections(input)
            .expect_err("the input is refused")
            .to_string();
        assert!(message.starts_with(expected), "{input:?} gives {message:?}");
    }
}

/// One line is one selection: a word is one string of `with`, a copy one
/// string of `join`, and each member is optional.
#[test]
fn parse_selections_reads_the_words_and_the_copies_of_each_line() {
    let selections = parse_selections(
        "{}\n{\"with\": [\"recorder=on\", \"alpha.model=v2@cn-gpu-box\"], \"join\": [\"real:alpha@cn-desk\"]}\n",
    )
    .expect("the selections parse");

    let written: Vec<(Vec<String>, Vec<String>)> = selections
        .iter()
        .map(|selection| {
            (
                selection.words.iter().map(ToString::to_string).collect(),
                selection.joins.iter().map(ToString::to_string).collect(),
            )
        })
        .collect();
    assert_eq!(
        written,
        [
            (vec![], vec![]),
            (
                vec![
                    "recorder=on".to_owned(),
                    "alpha.model=v2@cn-gpu-box".to_owned()
                ],
                vec!["real:alpha@cn-desk".to_owned()]
            ),
        ]
    );
    assert!(
        parse_selections("")
            .expect("an empty input lists no selection")
            .is_empty()
    );
}

/// A launcher that does not load fails the command with the failure of a
/// lone resolve, and writes no record.
#[test]
fn stack_resolve_selections_writes_no_record_for_a_launcher_that_does_not_load() {
    let (dirs, root) = empty_peppy_root();
    let launcher = root.path().join("broken.json5");
    fs::write(&launcher, r#"{ peppy_schema: "mcp_exposure/v1" }"#).expect("launcher");
    let selections = parse_selections("{}\n{}\n").expect("selections");

    let mut written = Vec::new();
    let error = write_selection_records(&dirs, launcher.clone(), &selections, &mut written)
        .expect_err("an exposure is not a launcher")
        .to_string();

    let lone = resolve_rendered(&dirs, launcher, &[], &[])
        .expect_err("an exposure is not a launcher")
        .to_string();
    assert_eq!(error, lone);
    assert!(written.is_empty(), "{}", String::from_utf8_lossy(&written));
}

/// The command itself: the selections arrive on stdin with `--selections -`,
/// each record is one line of stdout, and nothing else is printed there.
/// Drives the binary because stdin and stdout are per process.
#[test]
fn stack_resolve_selections_reads_stdin_and_prints_one_record_on_each_line() {
    use std::io::Write as _;

    let (dirs, root, launcher) = fleet_root();
    let input = "{}\n{\"with\": [\"real\"]}\n{\"with\": [\"on\"], \"join\": [\"real:alpha\"]}\n";
    let selections = parse_selections(input).expect("selections");

    let mut child = resolve_selections_command(&launcher, Path::new("-"), root.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("failed to run peppy");
    child
        .stdin
        .take()
        .expect("a piped stdin")
        .write_all(input.as_bytes())
        .expect("writing the selections");
    let output = child.wait_with_output().expect("peppy ends");

    let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let records: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("each line of stdout is one JSON record"))
        .collect();
    let expected: Vec<serde_json::Value> = selections
        .iter()
        .map(|selection| record_of_a_lone_resolve(&dirs, &launcher, selection))
        .collect();
    assert_eq!(records, expected);
}

/// A selections file that is not there, or a line of it that is not a
/// selection, fails the command before it prints a record.
#[test]
fn stack_resolve_selections_fails_on_a_selections_file_it_cannot_take() {
    let (_dirs, root, launcher) = fleet_root();
    let unparsable = root.path().join("selections.jsonl");
    fs::write(&unparsable, "{}\n{\"with\": [\"\"]}\n").expect("selections");
    let cases = [
        (
            root.path().join("absent.jsonl"),
            "cannot read the selections file",
        ),
        (unparsable, "selections line 2: `with` word ``"),
    ];

    for (selections, expected) in cases {
        let output = resolve_selections_command(&launcher, &selections, root.path())
            .output()
            .expect("failed to run peppy");

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{stderr}");
        assert!(stderr.contains(expected), "{stderr}");
        assert!(
            output.stdout.is_empty(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

/// A bare name is a repository launcher whatever the current directory
/// holds: `peppy stack resolve openarm_v2` run next to a valid
/// `openarm_v2.json5` still goes to the repository cache, and is refused
/// there because this root has none. Drives the binary because the current
/// directory is per process.
#[test]
fn stack_resolve_never_reads_a_bare_name_from_the_current_directory() {
    let cwd = tempfile::tempdir().expect("temp cwd");
    fs::write(
        cwd.path().join("openarm_v2.json5"),
        r#"{ peppy_schema: "launcher/v1", description: ["A test launcher."], deployments: [] }"#,
    )
    .expect("same-named launcher file");
    let home = tempfile::tempdir().expect("temp home");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_peppy"))
        .args(["stack", "resolve", "openarm_v2"])
        .current_dir(cwd.path())
        .env(config::consts::PEPPY_HOME_ENV, home.path())
        .output()
        .expect("failed to run peppy");

    let printed = format!(
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        !output.status.success(),
        "the same-named file was resolved instead of the repository:\n{printed}"
    );
    assert!(
        printed.contains("launcher `openarm_v2` not found"),
        "the refusal comes from the repository lookup:\n{printed}"
    );
    assert!(
        output.stdout.is_empty(),
        "stdout holds the flat launcher alone, so the log lines and the refusal go to \
         stderr:\n{printed}"
    );
}

// ===========================================================================
// Build artifact cache: a relaunch reuses the nodes the previous launch built
// ===========================================================================

const CACHED_NODE_NAME: &str = "cached_launch_node";
const CACHED_INSTANCE_ID: &str = "cached_launch_inst";

/// Whether a [`CountedLaunch`] launch or build may reuse the artifact a
/// previous build of identical sources stored.
#[derive(Clone, Copy)]
enum BuildCache {
    /// Reuses a cached artifact when one fits.
    Reuse,
    /// Builds again despite a cached artifact, as `--rebuild` does.
    Rebuild,
}

/// One Cargo-scaffolded node named by a launcher, whose `build_cmd` counts
/// its runs and whose instance is a keep-alive the test can end at once.
/// Every launch goes through the same daemon and the same repo cache entry,
/// so only the build artifact cache decides whether `build_cmd` runs.
struct CountedLaunch {
    serve: ServeCommandEmulation,
    ctx: Arc<AppContext>,
    node_messenger: MessengerHandle,
    core_node_name: String,
    launcher_path: PathBuf,
    counter: PathBuf,
    pidfile: PathBuf,
    _nodes_dir: tempfile::TempDir,
    _control: tempfile::TempDir,
    _instances: InstanceLifetime,
}

impl CountedLaunch {
    async fn start() -> Self {
        let serve = ServeCommandEmulation::with_mock()
            .await
            .expect("failed to create serve emulation");
        let shared_messenger = serve.messenger();
        let core_node_name = serve.core_node_name().to_string();
        let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
        let control = tempfile::tempdir().expect("failed to create control directory");
        let counter = control.path().join("builds");
        let pidfile = control.path().join("instance.pid");

        let ctx = serve_app_context(&serve, nodes_dir.path());

        NodeCommand {
            command: NodeCommands::Init {
                node_name: peppy::commands::node::NodeName::new(CACHED_NODE_NAME)
                    .expect("valid node name"),
                description: config::description::Description::new("A test node.").unwrap(),
                to_dir: None,
                toolchain: Toolchain::Cargo,
                with_container: false,
            },
        }
        .execute(&ctx)
        .expect("node init command should succeed");

        let node_path = nodes_dir.path().join(CACHED_NODE_NAME);
        let peppy_json5_path = node_path.join(NODE_CONFIG_FILE);
        let instances = InstanceLifetime::new();
        // Records the daemon-tracked pid before waiting, so the cooperative
        // shutdown [`Self::launch`] installs ends this exact process when a
        // relaunch tears the stack down.
        override_run_cmd(
            &peppy_json5_path,
            vec![
                "sh".to_string(),
                "-c".to_string(),
                format!(
                    "echo $$ > '{}'; {}",
                    pidfile.display(),
                    instances.keep_alive_script()
                ),
            ],
        );
        override_build_cmd(&peppy_json5_path, counting_build_cmd(&counter));

        let node_messenger = MessengerHandle::from_shared(Arc::clone(&shared_messenger));
        emulate_startup_services(
            &node_messenger,
            &core_node_name,
            CACHED_NODE_NAME,
            CACHED_INSTANCE_ID,
        )
        .await;

        let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
        fs::write(
            &launcher_path,
            format!(
                r#"{{
                    peppy_schema: "launcher/v1",
                    description: ["A test launcher."],
                    deployments: [
                        {{
                            source: {{ name: "{CACHED_NODE_NAME}:v1" }},
                            instances: [{{ instance_id: "{CACHED_INSTANCE_ID}" }}]
                        }}
                    ]
                }}"#
            ),
        )
        .expect("launcher config should be writable");
        register_repo_caches(serve.temp_dir(), &[(CACHED_NODE_NAME, "v1", &node_path)]);

        Self {
            serve,
            ctx,
            node_messenger,
            core_node_name,
            launcher_path,
            counter,
            pidfile,
            _nodes_dir: nodes_dir,
            _control: control,
            _instances: instances,
        }
    }

    /// What every `stack launch` and `stack build` of this launcher takes.
    fn launcher_args(&self, build_cache: BuildCache) -> LauncherArgs {
        LauncherArgs {
            rebuild: match build_cache {
                BuildCache::Reuse => false,
                BuildCache::Rebuild => true,
            },
            ..launcher_args(self.launcher_path.clone(), Some(3600))
        }
    }

    /// Launches the stack, then installs the shutdown listener for the
    /// instance this launch started. A listener answers one shutdown request
    /// and goes away with it, so each launch installs its own: the next
    /// launch's teardown then ends the instance at once instead of waiting
    /// out the force-kill deadline.
    async fn launch(&self, build_cache: BuildCache) {
        StackCommand {
            command: StackCommands::Launch(self.launcher_args(build_cache)),
        }
        .execute(&self.ctx)
        .expect("launch command should succeed");
        emulate_cooperative_shutdown(
            &self.node_messenger,
            &self.core_node_name,
            CACHED_NODE_NAME,
            CACHED_INSTANCE_ID,
            self.pidfile.clone(),
        )
        .await;
    }

    /// Builds the launcher's node and starts no instance of it.
    fn build(&self, build_cache: BuildCache) {
        self.run_build(self.launcher_args(build_cache));
    }

    /// Builds `launcher`, whichever launcher that is.
    fn build_launcher(&self, launcher: &Path) {
        self.run_build(LauncherArgs {
            launcher_config_path: launcher.to_path_buf(),
            ..self.launcher_args(BuildCache::Reuse)
        });
    }

    fn run_build(&self, args: LauncherArgs) {
        StackCommand {
            command: StackCommands::Build(args.into()),
        }
        .execute(&self.ctx)
        .expect("build command should succeed");
    }

    /// A launcher that deploys nothing, beside this one.
    fn empty_launcher(&self) -> PathBuf {
        let path = self.launcher_path.with_file_name("empty_launcher.json5");
        fs::write(&path, r#"{ peppy_schema: "launcher/v1", description: ["A test launcher."], deployments: [] }"#)
            .expect("launcher config should be writable");
        path
    }

    fn builds(&self) -> usize {
        build_count(&self.counter)
    }

    fn artifacts(&self) -> Vec<PathBuf> {
        built_artifacts_for(self.serve.temp_dir(), CACHED_NODE_NAME, "v1")
    }

    fn build_logs(&self) -> Vec<String> {
        build_logs_for(self.serve.temp_dir(), CACHED_NODE_NAME, "v1")
    }

    async fn instance_count(&self) -> usize {
        stack_graph(
            self.ctx
                .messenger_handle()
                .expect("messenger handle should be available"),
            &self.core_node_name,
        )
        .await
        .find_node(CACHED_NODE_NAME, "v1")
        .map_or(0, core_node_api::SerializedNode::instance_count)
    }

    /// The node's stage in the stack and the ids of every instance of it the
    /// stack tracks, starting or running; `None` when the stack holds no such
    /// node.
    async fn stack_entry(&self) -> Option<(NodeStage, Vec<String>)> {
        stack_graph(
            self.ctx
                .messenger_handle()
                .expect("messenger handle should be available"),
            &self.core_node_name,
        )
        .await
        .find_node(CACHED_NODE_NAME, "v1")
        .map(|node| {
            let instances = node
                .instances
                .iter()
                .map(|instance| instance.instance_id.clone())
                .collect();
            (node.stage, instances)
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_launch_twice_reuses_the_cached_build() {
    let launch = CountedLaunch::start().await;

    launch.launch(BuildCache::Reuse).await;
    assert_eq!(launch.builds(), 1);
    let artifacts = launch.artifacts();
    assert_eq!(artifacts.len(), 1, "got {artifacts:?}");
    let logs = launch.build_logs();
    assert_eq!(logs.len(), 1);
    assert!(
        !logs[0].contains(CACHED_BUILD_REUSE_PREFIX),
        "a first launch has nothing to reuse:\n{}",
        logs[0]
    );
    assert_eq!(launch.instance_count().await, 1);

    launch.launch(BuildCache::Reuse).await;
    assert_eq!(
        launch.builds(),
        1,
        "a relaunch of identical sources must not run build_cmd"
    );
    assert_eq!(launch.artifacts(), artifacts);
    let logs = launch.build_logs();
    assert_eq!(logs.len(), 2);
    assert!(
        logs[1].contains(&format!(
            "{CACHED_BUILD_REUSE_PREFIX} {CACHED_NODE_NAME}:v1"
        )),
        "the relaunch reports the reuse:\n{}",
        logs[1]
    );
    assert_eq!(launch.instance_count().await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_launch_rebuild_flag_builds_again_after_a_hit() {
    let launch = CountedLaunch::start().await;

    launch.launch(BuildCache::Reuse).await;
    launch.launch(BuildCache::Reuse).await;
    assert_eq!(launch.builds(), 1);
    let artifacts = launch.artifacts();

    launch.launch(BuildCache::Rebuild).await;
    assert_eq!(
        launch.builds(),
        2,
        "--rebuild runs build_cmd despite the hit"
    );
    let logs = launch.build_logs();
    assert_eq!(logs.len(), 3);
    assert!(
        !logs[2].contains(CACHED_BUILD_REUSE_PREFIX),
        "a rebuild reports no reuse:\n{}",
        logs[2]
    );
    assert!(
        logs[2].contains(&format!("Rebuilding {CACHED_NODE_NAME}:v1")),
        "the bypass is announced:\n{}",
        logs[2]
    );
    assert_eq!(launch.artifacts(), artifacts);
    assert_eq!(launch.instance_count().await, 1);
}

// ===========================================================================
// stack build: a launch that stops once every node is built
// ===========================================================================

/// `stack build` adds and builds the launcher's node and starts nothing; a
/// launch with the same arguments then starts it from that build without
/// running `build_cmd` again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_build_starts_nothing_and_a_launch_reuses_its_build() {
    let launch = CountedLaunch::start().await;

    launch.build(BuildCache::Reuse);
    assert_eq!(launch.builds(), 1);
    assert_eq!(launch.artifacts().len(), 1);
    assert_eq!(
        launch.stack_entry().await,
        Some((NodeStage::Ready, Vec::new())),
        "a build leaves the node built in the stack with no instance"
    );

    launch.launch(BuildCache::Reuse).await;
    assert_eq!(
        launch.builds(),
        1,
        "a launch after a build of identical sources must not run build_cmd"
    );
    let logs = launch.build_logs();
    assert_eq!(logs.len(), 2);
    assert!(
        logs[1].contains(&format!(
            "{CACHED_BUILD_REUSE_PREFIX} {CACHED_NODE_NAME}:v1"
        )),
        "the launch reports the reuse:\n{}",
        logs[1]
    );
    assert_eq!(launch.instance_count().await, 1);
}

/// A build replaces the running stack as a launch does: the instance the
/// launch started is stopped and the node stays, built.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_build_replaces_the_running_stack() {
    let launch = CountedLaunch::start().await;
    launch.launch(BuildCache::Reuse).await;
    assert_eq!(launch.instance_count().await, 1);

    launch.build(BuildCache::Reuse);

    assert_eq!(
        launch.stack_entry().await,
        Some((NodeStage::Ready, Vec::new())),
        "the launched instance is gone and the node stays built"
    );
    assert_eq!(launch.builds(), 1, "the build reuses the launch's artifact");
    let refusal = join_copy(&launch.ctx)
        .expect_err("the build replaced the launch it found")
        .to_string();
    assert_daemon_failure(
        &refusal,
        PeppyFailureKind::PreconditionFailed,
        "no active launcher",
    );
}

/// `--rebuild` reaches a build's node builds, so a cached artifact is built
/// again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_build_rebuild_flag_builds_again_after_a_hit() {
    let launch = CountedLaunch::start().await;

    launch.build(BuildCache::Reuse);
    launch.build(BuildCache::Reuse);
    assert_eq!(launch.builds(), 1);

    launch.build(BuildCache::Rebuild);
    assert_eq!(
        launch.builds(),
        2,
        "--rebuild runs build_cmd despite the hit"
    );
    let logs = launch.build_logs();
    assert_eq!(logs.len(), 3);
    assert!(
        logs[2].contains(&format!("Rebuilding {CACHED_NODE_NAME}:v1")),
        "the bypass is announced:\n{}",
        logs[2]
    );
}

/// A build records no launcher, so neither verb that acts on one works until
/// `stack launch` starts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_join_and_remove_after_a_build_are_refused() {
    let launch = CountedLaunch::start().await;
    launch.build(BuildCache::Reuse);

    let refusal = join_copy(&launch.ctx)
        .expect_err("a join needs a launched stack")
        .to_string();
    assert_daemon_failure(
        &refusal,
        PeppyFailureKind::PreconditionFailed,
        "no active launcher; run peppy stack launch LAUNCHER",
    );

    let refusal = StackCommand {
        command: StackCommands::Remove {
            name: config::runtime::CopyName::new("alpha").expect("valid copy name"),
        },
    }
    .execute(&launch.ctx)
    .expect_err("a removal needs a launched stack")
    .to_string();
    assert_daemon_failure(
        &refusal,
        PeppyFailureKind::PreconditionFailed,
        "no active launcher",
    );
}

/// `stack join arm:alpha`, under the budgets these tests launch with.
fn join_copy(ctx: &Arc<AppContext>) -> peppy::error::Result<()> {
    StackCommand {
        command: StackCommands::Join {
            copy: "arm:alpha".parse().expect("a copy reference"),
            with: Default::default(),
            arguments: Vec::new(),
            timeouts: timeouts(Some(60)),
        },
    }
    .execute(ctx)
}

/// A failed build fails the command, naming the node, and leaves the stack
/// empty as a failed launch does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_build_failure_clears_the_stack() {
    let harness = setup_timeout_test("failing_build_node").await;
    override_build_cmd(
        &harness.node_b_peppy_json5,
        vec!["sh".to_string(), "-c".to_string(), "exit 3".to_string()],
    );
    harness.register_caches();
    let log_capture = LogCapture::new();
    let _guard = log_capture.install();

    let refusal = StackCommand {
        command: StackCommands::Build(launcher_args(harness.launcher_path.clone(), None).into()),
    }
    .execute(&harness.ctx)
    .expect_err("a build whose build_cmd fails must fail")
    .to_string();

    assert_daemon_failure(&refusal, PeppyFailureKind::AttemptFailed, "Build failed");
    assert!(
        refusal.contains("failed to build node failing_build_node:v1"),
        "the failure names the node: {refusal}"
    );
    let logs = log_capture.logs();
    assert!(
        logs.contains("Build failed: failed to build node failing_build_node:v1"),
        "the daemon's own feedback names the failure: {logs}"
    );
    assert!(
        !logs.contains("Launch failed"),
        "the daemon's own feedback calls it a build, not a launch: {logs}"
    );
    let graph = stack_graph(
        harness
            .ctx
            .messenger_handle()
            .expect("messenger handle should be available"),
        harness.serve.core_node_name(),
    )
    .await;
    assert!(
        graph.find_node("failing_build_node", "v1").is_none(),
        "a failed build clears the stack"
    );
}

/// A build takes the launch's `--with` words and builds what that launch
/// would run: the selected option's node is built and the unselected
/// option's node is never added.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_build_builds_the_nodes_the_selection_runs() {
    let serve = ServeCommandEmulation::with_mock()
        .await
        .expect("failed to create serve emulation");
    let core_node_name = serve.core_node_name().to_string();
    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let git_hash = read_daemon_git_hash(serve.daemon_state_path());
    let run_cmd = ["sh", "-c", "exit 0"];
    let alpha_path =
        write_minimal_node_config(nodes_dir.path(), "alpha_backend", "v1", &git_hash, &run_cmd);
    let beta_path =
        write_minimal_node_config(nodes_dir.path(), "beta_backend", "v1", &git_hash, &run_cmd);
    register_repo_caches(
        serve.temp_dir(),
        &[
            ("alpha_backend", "v1", &alpha_path),
            ("beta_backend", "v1", &beta_path),
        ],
    );
    let launcher_path = nodes_dir.path().join("composed_launcher.json5");
    fs::write(
        &launcher_path,
        r#"{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            components: [
                {
                    name: "backend",
                    options: {
                        alpha: { deployments: [{
                            source: { name: "alpha_backend:v1" },
                            instances: [{ instance_id: "alpha_inst" }],
                        }] },
                        beta: { deployments: [{
                            source: { name: "beta_backend:v1" },
                            instances: [{ instance_id: "beta_inst" }],
                        }] },
                    },
                },
            ],
            deployments: [{ backend: "alpha" }],
        }"#,
    )
    .expect("launcher config should be writable");
    let ctx = serve_app_context(&serve, nodes_dir.path());
    let log_capture = LogCapture::new();
    let _guard = log_capture.install();

    StackCommand {
        command: StackCommands::Build(
            LauncherArgs {
                with: LaunchWords {
                    words: vec!["beta".parse().unwrap()],
                },
                ..launcher_args(launcher_path, Some(120))
            }
            .into(),
        ),
    }
    .execute(&ctx)
    .expect("composed build should succeed");

    let graph = stack_graph(
        ctx.messenger_handle()
            .expect("messenger handle should be available"),
        &core_node_name,
    )
    .await;
    let beta = graph
        .find_node("beta_backend", "v1")
        .expect("the selected option's node is in the stack");
    assert_eq!(beta.stage, NodeStage::Ready);
    assert!(beta.instances.is_empty(), "a build starts no instance");
    assert!(
        graph.find_node("alpha_backend", "v1").is_none(),
        "the unselected option's node is never added"
    );
    let logs = log_capture.logs();
    assert!(
        logs.contains("Building stack..."),
        "the CLI opens with what it is doing: {logs}"
    );
    assert!(
        logs.contains("Build complete; no instance started"),
        "the daemon reports the build complete: {logs}"
    );
    assert!(
        logs.contains("Build completed successfully"),
        "the CLI reports the build complete: {logs}"
    );
    let log_file = logs
        .lines()
        .find_map(|line| line.split_once("Build goal accepted, log file: "))
        .map_or_else(
            || panic!("the build names its log file: {logs}"),
            |(_, path)| PathBuf::from(path.trim()),
        );
    assert!(
        log_file
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("build_")),
        "the build's log file is named for the build: {}",
        log_file.display()
    );
}

/// A launcher that deploys nothing builds nothing, and replaces the stack it
/// finds as any build does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_build_of_a_launcher_that_deploys_nothing_builds_nothing() {
    let launch = CountedLaunch::start().await;
    launch.launch(BuildCache::Reuse).await;
    assert_eq!(launch.instance_count().await, 1);
    let log_capture = LogCapture::new();
    let _guard = log_capture.install();

    launch.build_launcher(&launch.empty_launcher());

    let logs = log_capture.logs();
    assert!(logs.contains("Nothing to build"), "{logs}");
    assert_eq!(
        launch.stack_entry().await,
        None,
        "the launched node is gone with the stack the build replaced"
    );
    let refusal = join_copy(&launch.ctx)
        .expect_err("a build records no launcher")
        .to_string();
    assert_daemon_failure(
        &refusal,
        PeppyFailureKind::PreconditionFailed,
        "no active launcher",
    );
}

/// A launch prints the endpoints of the instances it started after the log
/// files and before the completion line: pages and MCP endpoints under their
/// own headings, each URL expanded by the daemon that hosts the instance.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_launch_prints_the_endpoint_blocks_after_the_log_files() {
    let serve = ServeCommandEmulation::with_mock()
        .await
        .expect("failed to create serve emulation");
    let shared_messenger = serve.messenger();
    let core_node_name = serve.core_node_name().to_string();

    let nodes_dir = tempfile::tempdir().expect("failed to create temp nodes directory");
    let node_tag = "v1";
    let git_hash = read_daemon_git_hash(serve.daemon_state_path());
    let instances = InstanceLifetime::new();
    let keep_alive = instances.keep_alive_argv();

    let page_node = "launch_page_node";
    let page_path = write_minimal_node_config(
        nodes_dir.path(),
        page_node,
        node_tag,
        &git_hash,
        &keep_alive,
    );
    peppy::test_support::declare_endpoints(
        &page_path.join(NODE_CONFIG_FILE),
        &[(
            "panel",
            config::node::EndpointKind::Page,
            "The operator panel.",
        )],
    );
    let mcp_node = "launch_mcp_node";
    let mcp_path =
        write_minimal_node_config(nodes_dir.path(), mcp_node, node_tag, &git_hash, &keep_alive);
    peppy::test_support::declare_endpoints(
        &mcp_path.join(NODE_CONFIG_FILE),
        &[(
            "camera_v1",
            config::node::EndpointKind::Mcp,
            "The camera exposure.",
        )],
    );

    let ctx = serve_app_context(&serve, nodes_dir.path());
    let log_capture = LogCapture::new();
    let _guard = log_capture.install();

    // The emulated nodes: ready, health, and the sockets each bound.
    let node_messenger = MessengerHandle::from_shared(Arc::clone(&shared_messenger));
    let page_instance = "page_inst";
    let mcp_instance = "mcp_inst";
    emulate_startup_services(&node_messenger, &core_node_name, page_node, page_instance).await;
    emulate_startup_services(&node_messenger, &core_node_name, mcp_node, mcp_instance).await;
    let _page_endpoints = peppylib::services::endpoints::listen_for_node_endpoints(
        &node_messenger,
        &core_node_name,
        page_instance,
        test_node_target(page_node),
        vec![peppylib::runtime::AnnouncedEndpoint {
            label: "panel".to_string(),
            binding: peppylib::runtime::EndpointBinding {
                scheme: "http".to_string(),
                address: "0.0.0.0:8765".parse().expect("a socket address"),
                path: String::new(),
            },
        }],
    )
    .await
    .expect("page endpoints service should start");
    let _mcp_endpoints = peppylib::services::endpoints::listen_for_node_endpoints(
        &node_messenger,
        &core_node_name,
        mcp_instance,
        test_node_target(mcp_node),
        vec![peppylib::runtime::AnnouncedEndpoint {
            label: "camera_v1".to_string(),
            binding: peppylib::runtime::EndpointBinding {
                scheme: "http".to_string(),
                address: "127.0.0.1:8900".parse().expect("a socket address"),
                path: "/camera/v1/mcp".to_string(),
            },
        }],
    )
    .await
    .expect("mcp endpoints service should start");

    let launcher_path = nodes_dir.path().join("peppy_launcher.json5");
    fs::write(
        &launcher_path,
        format!(
            r#"{{
                peppy_schema: "launcher/v1",
                description: ["A test launcher."],
                deployments: [
                    {{
                        source: {{ name: "{page_node}:{node_tag}" }},
                        instances: [{{ instance_id: "{page_instance}" }}]
                    }},
                    {{
                        source: {{ name: "{mcp_node}:{node_tag}" }},
                        instances: [{{ instance_id: "{mcp_instance}" }}]
                    }}
                ]
            }}"#
        ),
    )
    .expect("launcher config should be writable");
    register_repo_caches(
        serve.temp_dir(),
        &[
            (page_node, node_tag, &page_path),
            (mcp_node, node_tag, &mcp_path),
        ],
    );

    StackCommand {
        command: StackCommands::Launch(launcher_args(launcher_path, Some(3600))),
    }
    .execute(&ctx)
    .expect("launch command should succeed");

    let logs = log_capture.logs();
    let position = |needle: &str| {
        logs.find(needle)
            .unwrap_or_else(|| panic!("`{needle}` is printed:\n{logs}"))
    };
    let log_files = position("Node log files:");
    let pages = position("Web pages:");
    let mcp = position("MCP endpoints:");
    let completed = position("Launch completed successfully");
    assert!(
        log_files < pages && pages < mcp && mcp < completed,
        "the blocks come after the log files and before the completion line:\n{logs}"
    );
    for line in [
        format!("  {page_instance} ({page_node}:{node_tag}) @{core_node_name}"),
        "    panel  http://127.0.0.1:8765".to_string(),
        "           http://192.168.1.5:8765".to_string(),
        "           http://100.123.58.116:8765".to_string(),
    ] {
        let at = position(&line);
        assert!(
            pages < at && at < mcp,
            "`{line}` sits in the page block:\n{logs}"
        );
    }
    for line in [
        format!("  {mcp_instance} ({mcp_node}:{node_tag}) @{core_node_name}"),
        "    camera_v1  http://127.0.0.1:8900/camera/v1/mcp".to_string(),
    ] {
        let at = position(&line);
        assert!(
            mcp < at && at < completed,
            "`{line}` sits in the MCP block:\n{logs}"
        );
    }
}
