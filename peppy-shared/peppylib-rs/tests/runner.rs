mod common;

use common::test_node_target;
use config::consts::{NODE_CONFIG_FILE, PEPPYGEN_OUTPUT_PATH, RUNTIME_CONFIG_VAR_NAME};
use config::runtime::{Name, NodeInstanceConfig, RuntimeConfig};
use core_node_api::ServiceId;
use core_node_api::encoding::{NodeTopicStatsRequest, NodeTopicStatsResponse};
use peppylib::PeppyError;
use peppylib::encoding::health::{NodeHealthRequest, NodeHealthResponse};
use peppylib::messaging::{
    NODE_HEALTH_SERVICE, NODE_READY_SERVICE, ProducerRef, SHUTDOWN_SERVICE, ServiceTarget,
};
use peppylib::runtime::CancellationToken;
use peppylib::runtime::{NodeBuilder, StandaloneConfig};
use peppylib::testing::DaemonBeats;
use peppylib::types::Payload;
use pmi::HonezAdapter;
use std::assert_matches;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const TEST_CORE_NODE: &str = "test_core";
/// The per-boot instance id of the daemon that the daemon-mode configs name.
/// No daemon runs in these tests, so nothing beats under it.
const TEST_CORE_NODE_INSTANCE_ID: &str = "test-core-boot";
const TEST_NODE_NAME: &str = "test_node";
const TEST_INSTANCE_ID: &str = "test_instance";
const SHUTDOWN_SENDER_INSTANCE_ID: &str = "test_shutdown_sender";
const TEST_FREQUENCY_HZ: f64 = 10.0;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct Parameters {
    frequency_hz: f64,
}

/// The test node's manifest: the one parameter the test `Parameters` type
/// reads, and no endpoints.
const TEST_NODE_PEPPY_CONFIG: &str = r#"{
  peppy_schema: "node/v1",
  manifest: {
    name: "test_node",
    tag: "v1",
    description: ["A test node."],
  },
  execution: {
    language: "rust",
    parameters: {
      frequency_hz: "f64"
    },
    run_cmd: ["./target/debug/test_node"]
  },
}"#;

struct EnvAndDirGuard {
    previous_runtime_config: Option<String>,
    previous_dir: PathBuf,
    _lock: std::sync::MutexGuard<'static, ()>,
}

static ENV_LOCK: Mutex<()> = Mutex::new(());

impl EnvAndDirGuard {
    /// Takes the env lock and records the runtime config variable and the
    /// current dir that `Drop` restores.
    fn lock_and_record() -> Self {
        let lock = ENV_LOCK
            .lock()
            .expect("env lock poisoned by a previous test panic");

        Self {
            previous_runtime_config: std::env::var(RUNTIME_CONFIG_VAR_NAME).ok(),
            previous_dir: std::env::current_dir().expect("current dir should be readable"),
            _lock: lock,
        }
    }

    fn new(temp_dir: &Path, runtime_config_path: &Path) -> Self {
        let guard = Self::lock_and_record();

        // SAFETY: environment mutation is guarded by a global mutex to avoid races.
        unsafe { std::env::set_var(RUNTIME_CONFIG_VAR_NAME, runtime_config_path) };
        std::env::set_current_dir(temp_dir).expect("set_current_dir should succeed");

        guard
    }

    /// Create a guard that ensures the runtime config env var is NOT set.
    /// Used by standalone tests to prevent races with daemon tests.
    fn new_standalone() -> Self {
        let guard = Self::lock_and_record();

        // SAFETY: environment mutation is guarded by a global mutex to avoid races.
        // Remove the env var to ensure standalone mode is used.
        unsafe {
            std::env::remove_var(RUNTIME_CONFIG_VAR_NAME);
        };

        guard
    }
}

impl Drop for EnvAndDirGuard {
    fn drop(&mut self) {
        std::env::set_current_dir(&self.previous_dir).expect("restore current dir");
        // SAFETY: environment mutation is guarded by a global mutex to avoid races.
        unsafe {
            match &self.previous_runtime_config {
                Some(value) => std::env::set_var(RUNTIME_CONFIG_VAR_NAME, value),
                None => std::env::remove_var(RUNTIME_CONFIG_VAR_NAME),
            }
        }
    }
}

/// Calls the test node's `service` as the shutdown sender, pinned to the
/// test instance.
async fn poll_test_node(
    messenger: &peppylib::MessengerHandle,
    service: &str,
    request: Payload,
    timeout: impl Into<Option<Duration>>,
) -> peppylib::PeppyResult<peppylib::Message> {
    peppylib::ServiceMessenger::poll(
        messenger,
        TEST_CORE_NODE,
        SHUTDOWN_SENDER_INSTANCE_ID,
        test_node_target(TEST_NODE_NAME),
        service,
        ServiceTarget::Producer(&ProducerRef::new(TEST_CORE_NODE, TEST_INSTANCE_ID)),
        request,
        timeout,
    )
    .await
}

/// Probes once whether the test instance answers on `service`.
async fn is_test_node_service_reachable(
    messenger: &peppylib::MessengerHandle,
    service: &str,
) -> bool {
    peppylib::ServiceMessenger::is_reachable(
        messenger,
        TEST_CORE_NODE,
        SHUTDOWN_SENDER_INSTANCE_ID,
        test_node_target(TEST_NODE_NAME),
        service,
        ServiceTarget::Producer(&ProducerRef::new(TEST_CORE_NODE, TEST_INSTANCE_ID)),
    )
    .await
    .expect("reachability check should succeed")
}

/// Polls until the test node's `service` is reachable. Panics with the
/// runner's result if the runner exits first, and with `timeout_message`
/// when the service is still unreachable after 10 s.
async fn wait_until_reachable<T: std::fmt::Debug>(
    messenger: &peppylib::MessengerHandle,
    runner_task: &mut tokio::task::JoinHandle<T>,
    service: &str,
    timeout_message: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if runner_task.is_finished() {
            let result = runner_task.await.expect("runner task should not panic");
            panic!("runner exited early: {result:?}");
        }

        if is_test_node_service_reachable(messenger, service).await {
            return;
        }

        assert!(Instant::now() < deadline, "{timeout_message}");

        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Daemon-mode scaffolding: an ephemeral router, a node `peppy.json5` +
/// launch config in a temp dir, and the env guard that points `NodeBuilder`
/// at them. Declaration order matters for drop: the env guard restores cwd
/// before the temp dir it points into is removed.
struct DaemonStack {
    _env_guard: EnvAndDirGuard,
    _temp_dir: tempfile::TempDir,
    router: pmi::HonezdInstance,
}

impl DaemonStack {
    /// Connects a control messenger to the stack's router. The daemon runner
    /// opens its session under the `local` workspace namespace (no workspace
    /// id in the runtime config); this messenger must too, or its
    /// reachability probe never routes to the node's services.
    async fn connect_control_messenger(&self) -> peppylib::MessengerHandle {
        peppylib::MessengerHandle::connect(&self.router.host, self.router.port)
            .await
            .expect("failed to create messenger")
    }
}

/// Stands up the daemon-mode scaffolding for the manifest `peppy_config`,
/// with an optional `lifecycle.shutdown_grace_secs` override in the launch
/// config (mirroring what the daemon ships to spawned nodes).
async fn start_daemon_stack(peppy_config: &str, shutdown_grace_secs: Option<u64>) -> DaemonStack {
    start_daemon_stack_with_lifecycle(peppy_config, |lifecycle| {
        if let Some(grace) = shutdown_grace_secs {
            lifecycle.shutdown_grace_secs = grace;
        }
    })
    .await
}

/// [`start_daemon_stack`] with the `lifecycle` block of the launch config
/// set by `configure`, as the daemon resolves it for a spawned node.
async fn start_daemon_stack_with_lifecycle(
    peppy_config: &str,
    configure: impl FnOnce(&mut config::runtime::LifecycleRuntimeConfig),
) -> DaemonStack {
    let router = HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
        .await
        .expect("failed to start honez router for test");

    let temp_dir = tempfile::tempdir().expect("failed to create temp dir for test runner");
    let peppy_config_path = temp_dir.path().join(NODE_CONFIG_FILE);
    std::fs::write(&peppy_config_path, peppy_config).expect("failed to write peppy config");
    config::fingerprint::create_codegen_fingerprint(
        &peppy_config_path,
        Path::new(PEPPYGEN_OUTPUT_PATH),
    );

    let mut runtime_config = RuntimeConfig::new(
        &router.host,
        router.port,
        NodeInstanceConfig {
            arguments: serde_json5::from_str(&format!("{{ frequency_hz: {TEST_FREQUENCY_HZ} }}"))
                .expect("runtime args should parse"),
            ..NodeInstanceConfig::new(
                Name::new(TEST_INSTANCE_ID).expect("instance id should be valid"),
            )
        },
        TEST_NODE_NAME,
        "v1",
        TEST_CORE_NODE,
        TEST_CORE_NODE_INSTANCE_ID,
    )
    .expect("runtime config should build");
    configure(&mut runtime_config.lifecycle);
    let runtime_config_path = temp_dir.path().join("peppy_runtime.json5");
    runtime_config
        .save_json5_launch_config(&runtime_config_path)
        .expect("failed to write runtime config");

    let env_guard = EnvAndDirGuard::new(temp_dir.path(), &runtime_config_path);

    DaemonStack {
        _env_guard: env_guard,
        _temp_dir: temp_dir,
        router,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_runner_succeed() {
    let stack = start_daemon_stack(TEST_NODE_PEPPY_CONFIG, None).await;

    let (setup_tx, setup_rx) = tokio::sync::oneshot::channel::<f64>();
    let mut runner_task = tokio::task::spawn_blocking(move || {
        NodeBuilder::new().run(async |parameters: Parameters, _node_runner| {
            let _ = setup_tx.send(parameters.frequency_hz);
            Ok(())
        })
    });

    let frequency_hz = tokio::time::timeout(Duration::from_secs(5), setup_rx)
        .await
        .expect("runner setup should complete")
        .expect("runner setup signal should be sent");
    assert_eq!(frequency_hz, TEST_FREQUENCY_HZ);

    let messenger = stack.connect_control_messenger().await;

    wait_until_reachable(
        &messenger,
        &mut runner_task,
        SHUTDOWN_SERVICE,
        "shutdown service did not become reachable",
    )
    .await;

    // The node serves its health and its topic measurements once its setup
    // returned, after the setup signal: each poll waits until its service is
    // reachable, and then for the answer with no bound.
    wait_until_reachable(
        &messenger,
        &mut runner_task,
        NODE_HEALTH_SERVICE,
        "health service did not become reachable",
    )
    .await;
    let health_request = NodeHealthRequest::new()
        .encode()
        .expect("failed to encode health request");
    let health_response = poll_test_node(&messenger, NODE_HEALTH_SERVICE, health_request, None)
        .await
        .expect("health service should respond");
    NodeHealthResponse::decode(&health_response.payload()).expect("health response should decode");

    // A node the builder runs serves what it measured of its topics, beside
    // its health.
    wait_until_reachable(
        &messenger,
        &mut runner_task,
        ServiceId::NodeTopicStats.name(),
        "topic stats service did not become reachable",
    )
    .await;
    let topic_stats_request = NodeTopicStatsRequest {
        delivery_samples: true,
    }
    .encode()
    .expect("failed to encode topic stats request");
    let topic_stats_response = poll_test_node(
        &messenger,
        ServiceId::NodeTopicStats.name(),
        topic_stats_request,
        None,
    )
    .await
    .expect("topic stats service should respond");
    NodeTopicStatsResponse::decode(&topic_stats_response.payload())
        .expect("topic stats response should decode");

    let shutdown_payload = Payload::from_static(b"shutdown");
    let shutdown_response = poll_test_node(
        &messenger,
        SHUTDOWN_SERVICE,
        shutdown_payload.clone(),
        Duration::from_secs(2),
    )
    .await
    .expect("shutdown service should respond");

    assert_eq!(shutdown_response.payload(), &shutdown_payload);
    assert_eq!(shutdown_response.instance_id(), TEST_INSTANCE_ID);

    tokio::time::timeout(Duration::from_secs(10), &mut runner_task)
        .await
        .expect("runner should exit")
        .expect("runner task should not panic")
        .expect("runner should return Ok");
}

/// A manifest declaring `panel` and `viewer` under `execution.endpoints`,
/// with the one parameter the test `Parameters` type reads.
const ENDPOINTS_PEPPY_CONFIG: &str = r#"{
  peppy_schema: "node/v1",
  manifest: {
    name: "test_node",
    tag: "v1",
    description: ["A test node."],
  },
  execution: {
    language: "rust",
    parameters: {
      frequency_hz: "f64"
    },
    run_cmd: ["./target/debug/test_node"],
    endpoints: {
      panel: { kind: "page", description: "The operator panel." },
      viewer: { kind: "page", description: "The viewer page." },
    },
  },
}"#;

fn binding(scheme: &str, address: &str, path: &str) -> peppylib::runtime::EndpointBinding {
    peppylib::runtime::EndpointBinding {
        scheme: scheme.to_string(),
        address: address.parse().expect("a socket address"),
        path: path.to_string(),
    }
}

/// Inside setup, a declared label is announced once; an undeclared label and
/// a second announcement are refused naming the label. Once setup returned
/// the set is sealed, so a late announcement is refused too, and the sealed
/// set is what the runner reports.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_runner_announces_declared_endpoints_during_setup_only() {
    let _env_guard = EnvAndDirGuard::new_standalone();

    let instance = HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
        .await
        .expect("failed to start honez router for test");
    let (router_host, router_port) = (instance.host.clone(), instance.port);

    let temp_dir = tempfile::tempdir().expect("failed to create temp dir for test runner");
    let peppy_config_path = temp_dir.path().join(NODE_CONFIG_FILE);
    std::fs::write(&peppy_config_path, ENDPOINTS_PEPPY_CONFIG)
        .expect("failed to write peppy config");

    let standalone_config = StandaloneConfig::new()
        .with_parameters_json(serde_json::json!({ "frequency_hz": TEST_FREQUENCY_HZ }))
        .with_messaging(&router_host, router_port)
        .with_instance_id(TEST_INSTANCE_ID);

    let (setup_tx, setup_rx) =
        tokio::sync::oneshot::channel::<std::sync::Arc<peppylib::runtime::NodeRunner>>();
    let runner_task = tokio::task::spawn_blocking(move || {
        NodeBuilder::new()
            .with_config_path(&peppy_config_path)
            .standalone(standalone_config)
            .run(async |_parameters: Parameters, node_runner| {
                node_runner
                    .announce_endpoint("panel", binding("http", "0.0.0.0:8765", ""))
                    .expect("a declared label is accepted");
                let undeclared = node_runner
                    .announce_endpoint("admin", binding("http", "127.0.0.1:9000", ""))
                    .expect_err("an undeclared label is refused");
                assert_matches!(&undeclared, PeppyError::UndeclaredEndpoint { label } if label == "admin",
                    "{undeclared}"
                );
                let twice = node_runner
                    .announce_endpoint("panel", binding("http", "0.0.0.0:8766", ""))
                    .expect_err("a second announcement is refused");
                assert_matches!(&twice, PeppyError::EndpointAlreadyAnnounced { label } if label == "panel",
                    "{twice}"
                );
                node_runner
                    .announce_endpoint("viewer", binding("https", "127.0.0.1:8080", "/"))
                    .expect("the second declared label is accepted");
                let _ = setup_tx.send(node_runner);
                Ok(())
            })
    });

    let node_runner = tokio::time::timeout(Duration::from_secs(5), setup_rx)
        .await
        .expect("runner setup should complete")
        .expect("runner setup signal should be sent");

    // Setup has returned by the time the runner handed itself out, but the
    // seal happens right after; wait on the observable consequence rather
    // than on time.
    let deadline = Instant::now() + Duration::from_secs(5);
    let sealed = loop {
        match node_runner.announce_endpoint("panel", binding("http", "0.0.0.0:8765", "")) {
            Err(PeppyError::EndpointsSealed { label }) => break label,
            Err(PeppyError::EndpointAlreadyAnnounced { .. }) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            other => panic!("expected the set to seal after setup, got {other:?}"),
        }
    };
    assert_eq!(sealed, "panel");
    let announced: Vec<(String, String)> = node_runner
        .announced_endpoints()
        .into_iter()
        .map(|endpoint| (endpoint.label, endpoint.binding.address.to_string()))
        .collect();
    assert_eq!(
        announced,
        [
            ("panel".to_string(), "0.0.0.0:8765".to_string()),
            ("viewer".to_string(), "127.0.0.1:8080".to_string()),
        ]
    );

    node_runner.cancellation_token().cancel();
    tokio::time::timeout(Duration::from_secs(10), runner_task)
        .await
        .expect("runner should exit")
        .expect("runner task should not panic")
        .expect("runner should return Ok");
}

/// A setup that returns without announcing a declared label fails the run,
/// naming the label.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_runner_fails_when_a_declared_endpoint_is_not_announced() {
    let _env_guard = EnvAndDirGuard::new_standalone();

    let instance = HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
        .await
        .expect("failed to start honez router for test");
    let (router_host, router_port) = (instance.host.clone(), instance.port);

    let temp_dir = tempfile::tempdir().expect("failed to create temp dir for test runner");
    let peppy_config_path = temp_dir.path().join(NODE_CONFIG_FILE);
    std::fs::write(&peppy_config_path, ENDPOINTS_PEPPY_CONFIG)
        .expect("failed to write peppy config");

    let standalone_config = StandaloneConfig::new()
        .with_parameters_json(serde_json::json!({ "frequency_hz": TEST_FREQUENCY_HZ }))
        .with_messaging(&router_host, router_port)
        .with_instance_id(TEST_INSTANCE_ID);

    let runner_task = tokio::task::spawn_blocking(move || {
        NodeBuilder::new()
            .with_config_path(&peppy_config_path)
            .standalone(standalone_config)
            .run(async |_parameters: Parameters, node_runner| {
                node_runner
                    .announce_endpoint("panel", binding("http", "0.0.0.0:8765", ""))
                    .expect("a declared label is accepted");
                Ok(())
            })
    });

    let error = tokio::time::timeout(Duration::from_secs(10), runner_task)
        .await
        .expect("runner should exit")
        .expect("runner task should not panic")
        .expect_err("a declared label left unannounced fails the run");
    assert_matches!(&error, PeppyError::EndpointNotAnnounced { label } if label == "viewer",
        "{error}"
    );
    assert!(error.to_string().contains("`viewer`"), "{error}");
}

/// Polls `service` on the daemon-mode test node until it answers or the
/// runner exits, returning the reply payload.
async fn poll_test_node_until_answered(
    messenger: &peppylib::MessengerHandle,
    runner_task: &mut tokio::task::JoinHandle<Result<(), PeppyError>>,
    service: &str,
    request: Payload,
) -> Payload {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if runner_task.is_finished() {
            let result = runner_task.await.expect("runner task should not panic");
            panic!("runner exited early: {result:?}");
        }
        match poll_test_node(
            messenger,
            service,
            request.clone(),
            Duration::from_millis(500),
        )
        .await
        {
            Ok(response) => return response.payload(),
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(err) => panic!("`{service}` never answered: {err}"),
        }
    }
}

/// In daemon mode a node whose manifest declares endpoints offers
/// `node_endpoints` once setup returned, answering with the sealed set.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_runner_offers_node_endpoints_for_a_manifest_that_declares_them() {
    use peppylib::encoding::endpoints::{NodeEndpointsRequest, NodeEndpointsResponse};
    use peppylib::messaging::NODE_ENDPOINTS_SERVICE;

    let stack = start_daemon_stack(ENDPOINTS_PEPPY_CONFIG, None).await;

    let mut runner_task = tokio::task::spawn_blocking(move || {
        NodeBuilder::new().run(async |_parameters: Parameters, node_runner| {
            node_runner
                .announce_endpoint("panel", binding("http", "0.0.0.0:8765", ""))
                .expect("declared");
            node_runner
                .announce_endpoint("viewer", binding("https", "[::]:8080", "/"))
                .expect("declared");
            Ok(())
        })
    });

    let messenger = stack.connect_control_messenger().await;
    let request = NodeEndpointsRequest::new()
        .encode()
        .expect("failed to encode endpoints request");
    let reply = poll_test_node_until_answered(
        &messenger,
        &mut runner_task,
        NODE_ENDPOINTS_SERVICE,
        request,
    )
    .await;
    let response = NodeEndpointsResponse::decode(&reply).expect("endpoints response decodes");
    let announced: Vec<(String, String, String, String)> = response
        .endpoints
        .into_iter()
        .map(|endpoint| {
            (
                endpoint.label,
                endpoint.binding.scheme,
                endpoint.binding.address.to_string(),
                endpoint.binding.path,
            )
        })
        .collect();
    assert_eq!(
        announced,
        [
            (
                "panel".to_string(),
                "http".to_string(),
                "0.0.0.0:8765".to_string(),
                String::new()
            ),
            (
                "viewer".to_string(),
                "https".to_string(),
                "[::]:8080".to_string(),
                "/".to_string()
            ),
        ]
    );

    let shutdown_response = poll_test_node(
        &messenger,
        SHUTDOWN_SERVICE,
        Payload::from_static(b"shutdown"),
        Duration::from_secs(2),
    )
    .await
    .expect("shutdown service should respond");
    assert_eq!(shutdown_response.instance_id(), TEST_INSTANCE_ID);
    tokio::time::timeout(Duration::from_secs(10), &mut runner_task)
        .await
        .expect("runner should exit")
        .expect("runner task should not panic")
        .expect("runner should return Ok");
}

/// A node whose manifest declares no endpoint never offers `node_endpoints`:
/// once `node_health` answers (registered in the same post-setup step), the
/// endpoints service is still unreachable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_runner_offers_no_node_endpoints_for_a_manifest_without_them() {
    use peppylib::messaging::NODE_ENDPOINTS_SERVICE;

    let stack = start_daemon_stack(TEST_NODE_PEPPY_CONFIG, None).await;

    let mut runner_task = tokio::task::spawn_blocking(move || {
        NodeBuilder::new().run(async |_parameters: Parameters, _node_runner| Ok(()))
    });

    let messenger = stack.connect_control_messenger().await;
    let health_request = NodeHealthRequest::new()
        .encode()
        .expect("failed to encode health request");
    let reply = poll_test_node_until_answered(
        &messenger,
        &mut runner_task,
        NODE_HEALTH_SERVICE,
        health_request,
    )
    .await;
    NodeHealthResponse::decode(&reply).expect("health response should decode");

    let endpoints_reachable =
        is_test_node_service_reachable(&messenger, NODE_ENDPOINTS_SERVICE).await;
    assert!(
        !endpoints_reachable,
        "a node that declares no endpoint must not offer `node_endpoints`"
    );

    let shutdown_response = poll_test_node(
        &messenger,
        SHUTDOWN_SERVICE,
        Payload::from_static(b"shutdown"),
        Duration::from_secs(2),
    )
    .await
    .expect("shutdown service should respond");
    assert_eq!(shutdown_response.instance_id(), TEST_INSTANCE_ID);
    tokio::time::timeout(Duration::from_secs(10), &mut runner_task)
        .await
        .expect("runner should exit")
        .expect("runner task should not panic")
        .expect("runner should return Ok");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_runner_succeed() {
    // Acquire the env guard to prevent races with daemon tests that set PEPPY_RUNTIME_CONFIG.
    // This ensures we run in standalone mode.
    let _env_guard = EnvAndDirGuard::new_standalone();

    let instance = HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
        .await
        .expect("failed to start honez router for test");
    let (router_host, router_port) = (instance.host.clone(), instance.port);

    let temp_dir = tempfile::tempdir().expect("failed to create temp dir for test runner");
    let peppy_config_path = temp_dir.path().join(NODE_CONFIG_FILE);
    std::fs::write(&peppy_config_path, TEST_NODE_PEPPY_CONFIG)
        .expect("failed to write peppy config");

    let standalone_config = StandaloneConfig::new()
        .with_parameters_json(serde_json::json!({ "frequency_hz": TEST_FREQUENCY_HZ }))
        .with_messaging(&router_host, router_port)
        .with_instance_id(TEST_INSTANCE_ID);

    let (setup_tx, setup_rx) = tokio::sync::oneshot::channel::<CancellationToken>();
    let runner_task = tokio::task::spawn_blocking(move || {
        NodeBuilder::new()
            .with_config_path(&peppy_config_path)
            .standalone(standalone_config)
            .run(async |parameters: Parameters, node_runner| {
                assert_eq!(parameters.frequency_hz, TEST_FREQUENCY_HZ);
                let _ = setup_tx.send(node_runner.cancellation_token().clone());
                Ok(())
            })
    });

    let cancellation_token = tokio::time::timeout(Duration::from_secs(5), setup_rx)
        .await
        .expect("runner setup should complete")
        .expect("runner setup signal should be sent");

    cancellation_token.cancel();

    tokio::time::timeout(Duration::from_secs(10), runner_task)
        .await
        .expect("runner should exit")
        .expect("runner task should not panic")
        .expect("runner should return Ok");
}

/// `init_standalone` must not be hijacked into daemon mode by an inherited
/// `PEPPY_RUNTIME_CONFIG`: with the variable pointing at a nonexistent runtime
/// config (which would make `init()` fail resolving daemon mode), the context
/// still comes up standalone with the provided config.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn init_standalone_ignores_inherited_runtime_config_env() {
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir for test runner");
    let peppy_config_path = temp_dir.path().join(NODE_CONFIG_FILE);
    std::fs::write(&peppy_config_path, TEST_NODE_PEPPY_CONFIG)
        .expect("failed to write peppy config");

    // Point the daemon-mode variable at a config that does not exist; the
    // guard holds the env lock so parallel tests cannot race the variable.
    let bogus_runtime_config = temp_dir.path().join("does_not_exist.json5");
    let _env_guard = EnvAndDirGuard::new(temp_dir.path(), &bogus_runtime_config);

    let standalone_config = StandaloneConfig::new()
        .with_parameters_json(serde_json::json!({ "frequency_hz": TEST_FREQUENCY_HZ }))
        .with_instance_id(TEST_INSTANCE_ID);

    let mut context = NodeBuilder::new()
        .with_config_path(&peppy_config_path)
        .standalone(standalone_config)
        .init_standalone()
        .expect("init_standalone must succeed despite PEPPY_RUNTIME_CONFIG being set");
    assert!(context.is_standalone());
    assert!(!context.is_daemon());
    assert_eq!(context.instance_id(), TEST_INSTANCE_ID);
    let parameters: Parameters = context.take_parameters().expect("parameters should parse");
    assert_eq!(parameters.frequency_hz, TEST_FREQUENCY_HZ);

    // `init()` under the same environment resolves daemon mode and fails on
    // the bogus config: the exact hijack init_standalone exists to avoid.
    let daemon_attempt = NodeBuilder::<Parameters>::new()
        .with_config_path(&peppy_config_path)
        .init();
    assert!(
        daemon_attempt.is_err(),
        "init() should have been hijacked into daemon mode and failed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_ready_but_not_healthy() {
    let stack = start_daemon_stack(TEST_NODE_PEPPY_CONFIG, None).await;

    let (setup_started_tx, setup_started_rx) = tokio::sync::oneshot::channel::<()>();
    let (setup_continue_tx, setup_continue_rx) = tokio::sync::oneshot::channel::<()>();
    let mut runner_task = tokio::task::spawn_blocking(move || {
        NodeBuilder::new().run(async |_parameters: Parameters, _node_runner| {
            let _ = setup_started_tx.send(());
            let _ = setup_continue_rx.await;
            Ok(())
        })
    });

    tokio::time::timeout(Duration::from_secs(5), setup_started_rx)
        .await
        .expect("runner setup should start")
        .expect("setup start signal should be sent");

    let messenger = stack.connect_control_messenger().await;

    wait_until_reachable(
        &messenger,
        &mut runner_task,
        NODE_READY_SERVICE,
        "ready service did not become reachable",
    )
    .await;

    let ready_payload = Payload::from_static(b"ready");
    let ready_response = poll_test_node(
        &messenger,
        NODE_READY_SERVICE,
        ready_payload.clone(),
        Duration::from_secs(2),
    )
    .await
    .expect("ready service should respond while setup is blocked");
    assert_eq!(ready_response.payload(), &ready_payload);
    assert_eq!(ready_response.instance_id(), TEST_INSTANCE_ID);
    wait_until_reachable(
        &messenger,
        &mut runner_task,
        SHUTDOWN_SERVICE,
        "shutdown service should be reachable while setup is blocked",
    )
    .await;

    assert!(
        !is_test_node_service_reachable(&messenger, NODE_HEALTH_SERVICE).await,
        "health service should not be reachable while setup is blocked"
    );

    let health_request = NodeHealthRequest::new()
        .encode()
        .expect("failed to encode health request");
    let health_err = poll_test_node(
        &messenger,
        NODE_HEALTH_SERVICE,
        health_request.clone(),
        Duration::from_millis(200),
    )
    .await
    .expect_err("health service should not respond while setup is blocked");

    match health_err {
        PeppyError::ServiceUnreachable { service_name, .. }
        | PeppyError::ServiceTimeout { service_name, .. } => {
            assert_eq!(service_name, NODE_HEALTH_SERVICE);
        }
        other => panic!("unexpected health error: {other:?}"),
    }

    let _ = setup_continue_tx.send(());

    wait_until_reachable(
        &messenger,
        &mut runner_task,
        NODE_HEALTH_SERVICE,
        "health service did not become reachable",
    )
    .await;

    let health_response = poll_test_node(
        &messenger,
        NODE_HEALTH_SERVICE,
        health_request,
        Duration::from_secs(2),
    )
    .await
    .expect("health service should respond after setup completes");
    NodeHealthResponse::decode(&health_response.payload()).expect("health response should decode");

    let shutdown_payload = Payload::from_static(b"shutdown");
    let shutdown_response = poll_test_node(
        &messenger,
        SHUTDOWN_SERVICE,
        shutdown_payload.clone(),
        Duration::from_secs(2),
    )
    .await
    .expect("shutdown service should respond");

    assert_eq!(shutdown_response.payload(), &shutdown_payload);
    assert_eq!(shutdown_response.instance_id(), TEST_INSTANCE_ID);

    tokio::time::timeout(Duration::from_secs(10), &mut runner_task)
        .await
        .expect("runner should exit")
        .expect("runner task should not panic")
        .expect("runner should return Ok");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_cancellation_token_cancelled_on_shutdown() {
    let stack = start_daemon_stack(TEST_NODE_PEPPY_CONFIG, None).await;

    let (setup_tx, setup_rx) = tokio::sync::oneshot::channel::<CancellationToken>();
    let mut runner_task = tokio::task::spawn_blocking(move || {
        NodeBuilder::new().run(async |_parameters: Parameters, node_runner| {
            let _ = setup_tx.send(node_runner.cancellation_token().clone());
            Ok(())
        })
    });

    let cancellation_token = tokio::time::timeout(Duration::from_secs(5), setup_rx)
        .await
        .expect("runner setup should complete")
        .expect("runner setup signal should be sent");

    assert!(
        !cancellation_token.is_cancelled(),
        "cancellation token should not be cancelled before shutdown request"
    );

    let messenger = stack.connect_control_messenger().await;

    wait_until_reachable(
        &messenger,
        &mut runner_task,
        SHUTDOWN_SERVICE,
        "shutdown service did not become reachable",
    )
    .await;

    let shutdown_payload = Payload::from_static(b"shutdown");
    poll_test_node(
        &messenger,
        SHUTDOWN_SERVICE,
        shutdown_payload,
        Duration::from_secs(2),
    )
    .await
    .expect("shutdown service should respond");

    tokio::time::timeout(Duration::from_secs(10), &mut runner_task)
        .await
        .expect("runner should exit")
        .expect("runner task should not panic")
        .expect("runner should return Ok");

    assert!(
        cancellation_token.is_cancelled(),
        "cancellation token should be cancelled after shutdown request"
    );
}

/// A shutdown that arrives while `setup_fn` is still running must cancel the
/// cancellation token and exit the node without waiting for setup to finish.
/// Exercises the during-setup select arm of `run_with_closure`; the post-setup
/// arm is covered by `daemon_cancellation_token_cancelled_on_shutdown`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_shutdown_during_setup_cancels_token_and_exits() {
    let stack = start_daemon_stack(TEST_NODE_PEPPY_CONFIG, None).await;

    let (setup_tx, setup_rx) = tokio::sync::oneshot::channel::<CancellationToken>();
    let mut runner_task = tokio::task::spawn_blocking(move || {
        NodeBuilder::new().run(async |_parameters: Parameters, node_runner| {
            let _ = setup_tx.send(node_runner.cancellation_token().clone());
            // Block setup forever: the shutdown must interrupt it, not wait
            // for it to complete.
            std::future::pending::<()>().await;
            Ok(())
        })
    });

    // Wait until the node is inside setup_fn and grab the cancellation token
    let cancellation_token = tokio::time::timeout(Duration::from_secs(5), setup_rx)
        .await
        .expect("runner setup should start")
        .expect("runner setup signal should be sent");

    assert!(
        !cancellation_token.is_cancelled(),
        "cancellation token should not be cancelled before shutdown request"
    );

    let messenger = stack.connect_control_messenger().await;

    // The shutdown service is a pre-setup service, so it must be reachable
    // while setup_fn is still blocked
    wait_until_reachable(
        &messenger,
        &mut runner_task,
        SHUTDOWN_SERVICE,
        "shutdown service did not become reachable",
    )
    .await;

    // Send the shutdown request while setup_fn is still blocked
    let shutdown_payload = Payload::from_static(b"shutdown");
    poll_test_node(
        &messenger,
        SHUTDOWN_SERVICE,
        shutdown_payload,
        Duration::from_secs(2),
    )
    .await
    .expect("shutdown service should respond");

    // The runner must exit even though setup_fn never completed
    tokio::time::timeout(Duration::from_secs(10), &mut runner_task)
        .await
        .expect("runner should exit while setup is still blocked")
        .expect("runner task should not panic")
        .expect("runner should return Ok");

    assert!(
        cancellation_token.is_cancelled(),
        "cancellation token should be cancelled by a shutdown received during setup"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_runner_exposes_messenger_and_metadata() {
    let _env_guard = EnvAndDirGuard::new_standalone();

    let instance = HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
        .await
        .expect("failed to start honez router for test");
    let (router_host, router_port) = (instance.host.clone(), instance.port);

    let temp_dir = tempfile::tempdir().expect("failed to create temp dir for test runner");
    let peppy_config_path = temp_dir.path().join(NODE_CONFIG_FILE);
    std::fs::write(&peppy_config_path, TEST_NODE_PEPPY_CONFIG)
        .expect("failed to write peppy config");

    let standalone_config = StandaloneConfig::new()
        .with_parameters_json(serde_json::json!({ "frequency_hz": TEST_FREQUENCY_HZ }))
        .with_messaging(&router_host, router_port)
        .with_instance_id(TEST_INSTANCE_ID)
        .with_node_name(TEST_NODE_NAME);

    struct RunnerMetadata {
        bound_core_node: String,
        bound_instance_id: String,
        node_name: String,
        messaging_port: u16,
        cancellation_token: CancellationToken,
    }

    let (setup_tx, setup_rx) = tokio::sync::oneshot::channel::<RunnerMetadata>();
    let runner_task = tokio::task::spawn_blocking(move || {
        NodeBuilder::new()
            .with_config_path(&peppy_config_path)
            .standalone(standalone_config)
            .run(async |_parameters: Parameters, node_runner| {
                let _ = setup_tx.send(RunnerMetadata {
                    bound_core_node: node_runner.processor().bound_core_node().to_string(),
                    bound_instance_id: node_runner.processor().bound_instance_id().to_string(),
                    node_name: node_runner.processor().node_name().to_string(),
                    messaging_port: node_runner.messenger().messaging_port().await,
                    cancellation_token: node_runner.cancellation_token().clone(),
                });
                Ok(())
            })
    });

    let metadata = tokio::time::timeout(Duration::from_secs(5), setup_rx)
        .await
        .expect("runner setup should complete")
        .expect("runner setup signal should be sent");

    assert_eq!(metadata.bound_core_node, "standalone-core");
    assert_eq!(metadata.bound_instance_id, TEST_INSTANCE_ID);
    assert_eq!(metadata.node_name, TEST_NODE_NAME);
    assert_eq!(metadata.messaging_port, router_port);

    metadata.cancellation_token.cancel();

    tokio::time::timeout(Duration::from_secs(10), runner_task)
        .await
        .expect("runner should exit")
        .expect("runner task should not panic")
        .expect("runner should return Ok");
}

/// Polls until the node's `SHUTDOWN_SERVICE` is reachable (panicking if the
/// runner exits first), then sends the shutdown request: the same in-band ask
/// `peppy node stop` delivers.
async fn send_shutdown_when_reachable<T: std::fmt::Debug>(
    stack: &DaemonStack,
    runner_task: &mut tokio::task::JoinHandle<T>,
) {
    let messenger = stack.connect_control_messenger().await;

    wait_until_reachable(
        &messenger,
        runner_task,
        SHUTDOWN_SERVICE,
        "shutdown service did not become reachable",
    )
    .await;

    poll_test_node(
        &messenger,
        SHUTDOWN_SERVICE,
        Payload::from_static(b"shutdown"),
        Duration::from_secs(2),
    )
    .await
    .expect("shutdown service should respond");
}

/// Cleanup registered via `on_shutdown` runs to completion, in reverse
/// registration order, with the messenger still usable, before `run()`
/// returns on an in-band shutdown (`peppy node stop`). A `run()` that returned
/// as soon as the token was cancelled would drop the runtime under the cleanup
/// (the `ds_lock_probe` leak).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_shutdown_awaits_hooks_lifo_before_exit() {
    let stack = start_daemon_stack(TEST_NODE_PEPPY_CONFIG, None).await;

    let order: std::sync::Arc<Mutex<Vec<String>>> = std::sync::Arc::new(Mutex::new(Vec::new()));
    let order_first = std::sync::Arc::clone(&order);
    let order_second = std::sync::Arc::clone(&order);
    let (setup_tx, setup_rx) = tokio::sync::oneshot::channel::<()>();
    let mut runner_task = tokio::task::spawn_blocking(move || {
        NodeBuilder::new().run(async |_parameters: Parameters, node_runner| {
            node_runner.on_shutdown(async move {
                order_first.lock().expect("order lock").push("first".into());
            });
            let runner_for_hook = std::sync::Arc::clone(&node_runner);
            node_runner.on_shutdown(async move {
                // Prove the hook is awaited (not raced) and that messaging is
                // still alive while hooks run, as `datastore::remove` needs.
                tokio::time::sleep(Duration::from_millis(100)).await;
                let port = runner_for_hook.messenger().messaging_port().await;
                order_second
                    .lock()
                    .expect("order lock")
                    .push(format!("second:port_{}", port != 0));
            });
            let _ = setup_tx.send(());
            Ok(())
        })
    });

    tokio::time::timeout(Duration::from_secs(5), setup_rx)
        .await
        .expect("runner setup should complete")
        .expect("runner setup signal should be sent");

    send_shutdown_when_reachable(&stack, &mut runner_task).await;

    tokio::time::timeout(Duration::from_secs(10), &mut runner_task)
        .await
        .expect("runner should exit")
        .expect("runner task should not panic")
        .expect("runner should return Ok");

    assert_eq!(
        *order.lock().expect("order lock"),
        vec!["second:port_true".to_string(), "first".to_string()],
        "hooks must all have completed before run() returned, last registered first"
    );
}

/// A shutdown that interrupts `setup_fn` must still run the hooks registered
/// up to that point (e.g. an instance lock stored early in setup).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_shutdown_during_setup_runs_registered_hooks() {
    let stack = start_daemon_stack(TEST_NODE_PEPPY_CONFIG, None).await;

    let (hook_tx, hook_rx) = tokio::sync::oneshot::channel::<()>();
    let (setup_tx, setup_rx) = tokio::sync::oneshot::channel::<()>();
    let mut runner_task = tokio::task::spawn_blocking(move || {
        NodeBuilder::new().run(async |_parameters: Parameters, node_runner| {
            node_runner.on_shutdown(async move {
                let _ = hook_tx.send(());
            });
            let _ = setup_tx.send(());
            // Block setup forever: the shutdown must interrupt it and still
            // run the hook above.
            std::future::pending::<()>().await;
            Ok(())
        })
    });

    tokio::time::timeout(Duration::from_secs(5), setup_rx)
        .await
        .expect("runner setup should start")
        .expect("setup start signal should be sent");

    send_shutdown_when_reachable(&stack, &mut runner_task).await;

    tokio::time::timeout(Duration::from_secs(10), &mut runner_task)
        .await
        .expect("runner should exit while setup is still blocked")
        .expect("runner task should not panic")
        .expect("runner should return Ok");

    hook_rx
        .await
        .expect("shutdown hook registered during setup should have run");
}

/// Hooks share one grace window (`lifecycle.shutdown_grace_secs` from the
/// launch config): a hook that hangs is abandoned at the deadline and `run()`
/// still returns, so stuck cleanup can never wedge a stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_shutdown_hooks_are_bounded_by_grace_window() {
    let stack = start_daemon_stack(TEST_NODE_PEPPY_CONFIG, Some(1)).await;

    let order: std::sync::Arc<Mutex<Vec<&'static str>>> =
        std::sync::Arc::new(Mutex::new(Vec::new()));
    let order_never = std::sync::Arc::clone(&order);
    let order_stuck = std::sync::Arc::clone(&order);
    let (setup_tx, setup_rx) = tokio::sync::oneshot::channel::<()>();
    let mut runner_task = tokio::task::spawn_blocking(move || {
        NodeBuilder::new().run(async |_parameters: Parameters, node_runner| {
            // LIFO: registered first, so it only runs after the stuck hook
            // below, which the grace window never lets finish.
            node_runner.on_shutdown(async move {
                order_never.lock().expect("order lock").push("never");
            });
            node_runner.on_shutdown(async move {
                order_stuck.lock().expect("order lock").push("stuck-start");
                tokio::time::sleep(Duration::from_mins(10)).await;
                order_stuck.lock().expect("order lock").push("stuck-end");
            });
            let _ = setup_tx.send(());
            Ok(())
        })
    });

    tokio::time::timeout(Duration::from_secs(5), setup_rx)
        .await
        .expect("runner setup should complete")
        .expect("runner setup signal should be sent");

    send_shutdown_when_reachable(&stack, &mut runner_task).await;

    // Must exit shortly after the 1s grace window, not after the 600s sleep.
    tokio::time::timeout(Duration::from_secs(15), &mut runner_task)
        .await
        .expect("runner should exit once the grace window elapses")
        .expect("runner task should not panic")
        .expect("runner should return Ok");

    assert_eq!(
        *order.lock().expect("order lock"),
        vec!["stuck-start"],
        "the stuck hook must be cut off mid-await and later hooks skipped"
    );
}

/// Set in the environment of the node process that
/// [`node_process_whose_output_loses_its_reader`] runs.
const LOST_OUTPUT_NODE_PROCESS: &str = "PEPPYLIB_TEST_LOST_OUTPUT_NODE";
/// The line that the node process logs in its setup. Its watchdog and its
/// signal bridge run before its setup starts.
const LOST_OUTPUT_NODE_RUNS: &str = "the node whose output loses its reader runs";
/// Set in the environment of the node process that
/// [`node_process_that_signals_itself_during_its_setup`] runs, to the number
/// of the signal that its setup sends to its own process.
const SIGNALLED_NODE_PROCESS: &str = "PEPPYLIB_TEST_SIGNALLED_NODE";
/// Set in the environment of the node process that
/// [`node_process_that_signals_itself_during_its_setup`] runs, to the
/// `host:port` of the router that its node uses when it runs standalone.
const SIGNALLED_STANDALONE_NODE_ROUTER: &str = "PEPPYLIB_TEST_SIGNALLED_STANDALONE_NODE_ROUTER";
/// The line that the shutdown hook of the node process of
/// [`node_process_that_signals_itself_during_its_setup`] logs.
const SIGNALLED_NODE_HOOK_RUNS: &str = "the shutdown hook of the signalled node runs";
/// The per-boot instance id of a new daemon of the test core node.
const NEW_DAEMON_INSTANCE_ID: &str = "test-core-new-boot";
/// Hang guard only: a node process that stops ends the wait long before it.
const NODE_PROCESS_STOP_BOUND: Duration = Duration::from_mins(1);

/// The node process of the tests whose node loses the reader of its output: a
/// node in daemon mode that logs to stdout through `tracing-subscriber`, as
/// the Rust nodes of the hubs do. It runs only in the process that
/// [`NodeProcess::spawn_running`] starts, which inherits the runtime config
/// and the directory of the daemon stack of the test.
#[test]
fn node_process_whose_output_loses_its_reader() {
    if std::env::var_os(LOST_OUTPUT_NODE_PROCESS).is_none() {
        return;
    }
    tracing_subscriber::fmt()
        .with_writer(std::io::stdout)
        .init();
    NodeBuilder::new()
        .run(async |_parameters: Parameters, _node_runner| {
            tracing::info!("{LOST_OUTPUT_NODE_RUNS}");
            Ok(())
        })
        .expect("the node stops cleanly");
}

/// The node process of the tests whose node gets a signal during its setup: a
/// node whose setup registers a shutdown hook, sends the signal that
/// [`SIGNALLED_NODE_PROCESS`] names to its own process with no wait, and then
/// never ends, so that only the signal can stop the node. The node runs in
/// daemon mode with the runtime config of the daemon stack of the test, or
/// standalone on the router that [`SIGNALLED_STANDALONE_NODE_ROUTER`] names.
/// It runs only in the process that
/// [`assert_a_signal_during_setup_runs_the_shutdown_hooks`] starts.
#[cfg(unix)]
#[test]
fn node_process_that_signals_itself_during_its_setup() {
    let Some(signal) = std::env::var_os(SIGNALLED_NODE_PROCESS) else {
        return;
    };
    let signal: libc::c_int = signal
        .to_str()
        .and_then(|signal| signal.parse().ok())
        .expect("the signal is a number");
    let builder = match std::env::var_os(SIGNALLED_STANDALONE_NODE_ROUTER) {
        None => NodeBuilder::new(),
        Some(router) => {
            let (host, port) = router
                .to_str()
                .and_then(|router| router.rsplit_once(':'))
                .expect("the router is host:port");
            let port: u16 = port.parse().expect("the port of the router is a number");
            NodeBuilder::new().standalone(
                StandaloneConfig::new()
                    .with_parameters_json(serde_json::json!({ "frequency_hz": TEST_FREQUENCY_HZ }))
                    .with_messaging(host, port)
                    .with_instance_id(TEST_INSTANCE_ID),
            )
        }
    };
    tracing_subscriber::fmt()
        .with_writer(std::io::stdout)
        .init();
    builder
        .run(async |_parameters: Parameters, node_runner| {
            node_runner.on_shutdown(async {
                tracing::info!("{SIGNALLED_NODE_HOOK_RUNS}");
            });
            // SAFETY: kill(2) of this process, with a signal that the runtime
            // of the node handles.
            unsafe {
                libc::kill(libc::getpid(), signal);
            }
            std::future::pending::<()>().await;
            Ok(())
        })
        .expect("the node stops cleanly");
}

/// A node in a process of its own, whose stdout and stderr go to one pipe that
/// the test reads, as the daemon reads the output of each node it starts.
struct NodeProcess {
    child: std::process::Child,
    output: Option<std::io::BufReader<std::io::PipeReader>>,
}

impl NodeProcess {
    /// The command that runs the node process test `entry` of this test
    /// binary, and no other test. The process inherits the environment and
    /// the directory of the test: add to the command the variable that makes
    /// `entry` run its node.
    fn command(entry: &str) -> std::process::Command {
        let mut command = std::process::Command::new(
            std::env::current_exe().expect("the path of this test binary"),
        );
        command.args(["--exact", entry, "--nocapture"]);
        command
    }

    /// Starts `command` in a process of its own, whose stdout and stderr go to
    /// one pipe that the test reads. Takes the command by value: the command
    /// holds the ends that write the pipe until it is dropped, and the output
    /// ends only when no process holds them.
    fn spawn(mut command: std::process::Command) -> Self {
        let (reader, writer) = std::io::pipe().expect("a pipe for the output of the node");
        let child = command
            .stdin(std::process::Stdio::null())
            .stdout(writer.try_clone().expect("a second end to write the pipe"))
            .stderr(writer)
            .spawn()
            .expect("the node process starts");
        Self {
            child,
            output: Some(std::io::BufReader::new(reader)),
        }
    }

    /// Starts [`node_process_whose_output_loses_its_reader`] in a process of
    /// its own, and reads its output until its setup runs.
    fn spawn_running() -> Self {
        use std::io::BufRead as _;

        let mut command = Self::command("node_process_whose_output_loses_its_reader");
        command.env(LOST_OUTPUT_NODE_PROCESS, "1");
        let mut node = Self::spawn(command);
        let output = node.output.as_mut().expect("the reader is kept");
        let mut read = String::new();
        loop {
            let mut line = String::new();
            let length = output
                .read_line(&mut line)
                .expect("the output of the node reads");
            assert!(
                length > 0,
                "the node process ended before its setup ran:\n{read}"
            );
            read.push_str(&line);
            if line.contains(LOST_OUTPUT_NODE_RUNS) {
                return node;
            }
        }
    }

    /// Reads the output of the node process to its end. Call it after the
    /// process ended: the output ends when the process ends.
    fn read_output_to_end(&mut self) -> String {
        use std::io::Read as _;

        let mut read = String::new();
        self.output
            .as_mut()
            .expect("the reader is kept")
            .read_to_string(&mut read)
            .expect("the output of the node reads");
        read
    }

    /// Drops the reader of the output of the node, as a daemon that stops
    /// with no teardown drops it.
    fn drop_output_reader(&mut self) {
        self.output = None;
    }

    /// Waits until the node process ends, and runs `meanwhile` before each
    /// look. Kills the process and fails if it still runs after
    /// [`NODE_PROCESS_STOP_BOUND`].
    async fn wait_for_exit<F: AsyncFnMut()>(
        &mut self,
        mut meanwhile: F,
    ) -> std::process::ExitStatus {
        let deadline = Instant::now() + NODE_PROCESS_STOP_BOUND;
        loop {
            meanwhile().await;
            if let Some(status) = self
                .child
                .try_wait()
                .expect("the node process can be waited on")
            {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("the node process still runs after {NODE_PROCESS_STOP_BOUND:?}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Kills a node process that a failed test leaves running.
impl Drop for NodeProcess {
    fn drop(&mut self) {
        if self.child.try_wait().is_ok_and(|status| status.is_none()) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// A node whose daemon stopped with no teardown has lost the reader of its
/// output. When a new daemon of its core node beats, its watchdog stops it,
/// and the node exits cleanly: no log line on the way panics.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_whose_output_lost_its_reader_stops_when_a_new_daemon_beats() {
    // A grace that the test never reaches: only the beat of the new daemon
    // can stop the node.
    let stack = start_daemon_stack_with_lifecycle(TEST_NODE_PEPPY_CONFIG, |lifecycle| {
        lifecycle.daemon_grace_secs = 3600;
    })
    .await;
    let new_daemon = stack.connect_control_messenger().await;
    let beats = DaemonBeats::declare(&new_daemon, TEST_CORE_NODE, NEW_DAEMON_INSTANCE_ID)
        .await
        .expect("the beat publisher of the new daemon is declared");

    let mut node = NodeProcess::spawn_running();
    node.drop_output_reader();
    // The new daemon beats until the node stops, as a daemon beats.
    let status = node
        .wait_for_exit(async || {
            beats.beat().await.expect("the beat is published");
        })
        .await;

    assert!(status.success(), "the node exits cleanly, got {status:?}");
}

/// A node whose output lost its reader stops on SIGTERM, and exits cleanly:
/// no log line on the way panics.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_whose_output_lost_its_reader_stops_on_sigterm() {
    let _stack = start_daemon_stack(TEST_NODE_PEPPY_CONFIG, None).await;

    let mut node = NodeProcess::spawn_running();
    node.drop_output_reader();
    let pid = libc::pid_t::try_from(node.child.id()).expect("a pid fits pid_t");
    // SAFETY: kill(2) of the child process that this test started and has not
    // waited on, so its pid names no other process.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let status = node.wait_for_exit(async || {}).await;

    assert!(status.success(), "the node exits cleanly, got {status:?}");
}

/// The mode in which the node of
/// [`node_process_that_signals_itself_during_its_setup`] runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeMode {
    Daemon,
    Standalone,
}

/// Starts [`node_process_that_signals_itself_during_its_setup`] in `mode`
/// with `signal`, and checks that the signal converges on the same path as
/// `peppy node stop`: the hook that the setup registered runs, and the node
/// exits cleanly. The default action of the signal, which the node gets when
/// the signal comes before its handler exists, ends the process with no hook.
#[cfg(unix)]
async fn assert_a_signal_during_setup_runs_the_shutdown_hooks(mode: NodeMode, signal: libc::c_int) {
    // A grace that the test never reaches: only the signal can stop a node in
    // daemon mode.
    let stack = start_daemon_stack_with_lifecycle(TEST_NODE_PEPPY_CONFIG, |lifecycle| {
        lifecycle.daemon_grace_secs = 3600;
    })
    .await;

    let mut command = NodeProcess::command("node_process_that_signals_itself_during_its_setup");
    command.env(SIGNALLED_NODE_PROCESS, signal.to_string());
    if mode == NodeMode::Standalone {
        // With no runtime config, the node runs standalone, on the router of
        // the stack, with the `peppy.json5` of the directory of the stack.
        command.env_remove(RUNTIME_CONFIG_VAR_NAME).env(
            SIGNALLED_STANDALONE_NODE_ROUTER,
            format!("{}:{}", stack.router.host, stack.router.port),
        );
    }
    let mut node = NodeProcess::spawn(command);
    let status = node.wait_for_exit(async || {}).await;
    let output = node.read_output_to_end();

    assert!(
        status.success(),
        "the node exits cleanly, got {status:?}:\n{output}"
    );
    assert!(
        output.contains(SIGNALLED_NODE_HOOK_RUNS),
        "the shutdown hook runs:\n{output}"
    );
}

/// A SIGINT (ctrl+C) that comes during the setup of a node in daemon mode runs
/// its shutdown hooks.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sigint_during_the_setup_of_a_daemon_node_runs_its_shutdown_hooks() {
    assert_a_signal_during_setup_runs_the_shutdown_hooks(NodeMode::Daemon, libc::SIGINT).await;
}

/// A SIGTERM (`kill`, `systemctl stop`) that comes during the setup of a node
/// in daemon mode runs its shutdown hooks.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sigterm_during_the_setup_of_a_daemon_node_runs_its_shutdown_hooks() {
    assert_a_signal_during_setup_runs_the_shutdown_hooks(NodeMode::Daemon, libc::SIGTERM).await;
}

/// A SIGINT (ctrl+C) that comes during the setup of a standalone node runs its
/// shutdown hooks, also when the setup never returns.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sigint_during_the_setup_of_a_standalone_node_runs_its_shutdown_hooks() {
    assert_a_signal_during_setup_runs_the_shutdown_hooks(NodeMode::Standalone, libc::SIGINT).await;
}

/// A SIGTERM that comes during the setup of a standalone node runs its
/// shutdown hooks, also when the setup never returns.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sigterm_during_the_setup_of_a_standalone_node_runs_its_shutdown_hooks() {
    assert_a_signal_during_setup_runs_the_shutdown_hooks(NodeMode::Standalone, libc::SIGTERM).await;
}

/// Standalone mode awaits hooks on cancellation too (it has no daemon, so the
/// grace window is the built-in default).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_cancel_awaits_hooks_before_exit() {
    let _env_guard = EnvAndDirGuard::new_standalone();

    let instance = HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
        .await
        .expect("failed to start honez router for test");
    let (router_host, router_port) = (instance.host.clone(), instance.port);

    let temp_dir = tempfile::tempdir().expect("failed to create temp dir for test runner");
    let peppy_config_path = temp_dir.path().join(NODE_CONFIG_FILE);
    std::fs::write(&peppy_config_path, TEST_NODE_PEPPY_CONFIG)
        .expect("failed to write peppy config");

    let standalone_config = StandaloneConfig::new()
        .with_parameters_json(serde_json::json!({ "frequency_hz": TEST_FREQUENCY_HZ }))
        .with_messaging(&router_host, router_port)
        .with_instance_id(TEST_INSTANCE_ID);

    let (hook_tx, hook_rx) = tokio::sync::oneshot::channel::<()>();
    let (setup_tx, setup_rx) = tokio::sync::oneshot::channel::<CancellationToken>();
    let runner_task = tokio::task::spawn_blocking(move || {
        NodeBuilder::new()
            .with_config_path(&peppy_config_path)
            .standalone(standalone_config)
            .run(async |_parameters: Parameters, node_runner| {
                node_runner.on_shutdown(async move {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    let _ = hook_tx.send(());
                });
                let _ = setup_tx.send(node_runner.cancellation_token().clone());
                Ok(())
            })
    });

    let cancellation_token = tokio::time::timeout(Duration::from_secs(5), setup_rx)
        .await
        .expect("runner setup should complete")
        .expect("runner setup signal should be sent");

    cancellation_token.cancel();

    tokio::time::timeout(Duration::from_secs(10), runner_task)
        .await
        .expect("runner should exit")
        .expect("runner task should not panic")
        .expect("runner should return Ok");

    hook_rx
        .await
        .expect("shutdown hook should have run before standalone exit");
}

// `NodeBuilder::init()` parses parameters eagerly and `take_parameters()` is
// take-once. These cases exercise that behavior through the real builder, so
// they run in standalone mode via `EnvAndDirGuard::new_standalone()`, which
// clears `PEPPY_RUNTIME_CONFIG` and serializes against the daemon tests that
// set it. They live here rather than as in-crate unit tests because forcing
// standalone needs to control the process environment, and env mutation is
// `unsafe` while the library crate is `#![deny(unsafe_code)]`.

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct ValueParam {
    value: i64,
}

/// Write a minimal node manifest with a single parameter `value` of the given
/// type (for example `"i64"`). Returns the manifest path.
fn write_value_param_config(dir: &Path, parameter_type: &str) -> PathBuf {
    let path = dir.join(NODE_CONFIG_FILE);
    let content = format!(
        r#"{{
            peppy_schema: "node/v1",
            manifest: {{ name: "test_node", tag: "v1", description: ["A test node."] }},
            execution: {{ language: "rust", parameters: {{ value: "{parameter_type}" }}, run_cmd: ["./test"] }},
        }}"#,
    );
    std::fs::write(&path, content).expect("peppy config should be written");
    path
}

#[test]
fn init_parameters_can_only_be_taken_once() {
    let _env_guard = EnvAndDirGuard::new_standalone();

    let temp_dir = tempfile::tempdir().expect("temp dir should be created");
    let peppy_config = write_value_param_config(temp_dir.path(), "i64");

    let config = StandaloneConfig::new().with_parameters_json(serde_json::json!({ "value": 42 }));

    let mut ctx = NodeBuilder::<ValueParam>::new()
        .with_config_path(&peppy_config)
        .standalone(config)
        .init()
        .expect("init should succeed");

    let params = ctx.take_parameters().expect("first take should succeed");
    assert_eq!(params.value, 42);

    let err = ctx.take_parameters().expect_err("second take should fail");
    assert_matches!(
        err,
        PeppyError::ParametersAlreadyTaken,
        "expected ParametersAlreadyTaken, got: {err:?}"
    );
}

#[test]
fn init_fails_eagerly_on_invalid_parameter_types() {
    let _env_guard = EnvAndDirGuard::new_standalone();

    let temp_dir = tempfile::tempdir().expect("temp dir should be created");
    let peppy_config = write_value_param_config(temp_dir.path(), "i64");

    // Provide a string where i64 is expected; this must fail at init(), not
    // when parameters are later read.
    let config = StandaloneConfig::new()
        .with_parameters_json(serde_json::json!({ "value": "not_a_number" }));

    let Err(err) = NodeBuilder::<ValueParam>::new()
        .with_config_path(&peppy_config)
        .standalone(config)
        .init()
    else {
        panic!("init should fail with type mismatch");
    };

    let err_string = err.to_string();
    assert!(
        err_string.contains("value"),
        "error should mention the invalid parameter, got: {err_string}"
    );
}

#[test]
fn init_parses_parameters_eagerly() {
    let _env_guard = EnvAndDirGuard::new_standalone();

    let temp_dir = tempfile::tempdir().expect("temp dir should be created");
    let peppy_config = write_value_param_config(temp_dir.path(), "i64");

    let config = StandaloneConfig::new().with_parameters_json(serde_json::json!({ "value": 99 }));

    let mut ctx = NodeBuilder::<ValueParam>::new()
        .with_config_path(&peppy_config)
        .standalone(config)
        .init()
        .expect("init should succeed");

    let params = ctx.take_parameters().expect("should take parameters");
    assert_eq!(params.value, 99);
}

/// The CLI sets `PEPPY_RUNTIME_CONFIG` for every node it launches, so a set
/// value selects daemon mode even when it is not UTF-8. Daemon mode then
/// reports the unreadable value instead of the node running standalone
/// against the default router.
#[cfg(unix)]
#[test]
fn init_takes_a_non_utf8_runtime_config_as_daemon_mode() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let temp_dir = tempfile::tempdir().expect("temp dir should be created");
    let peppy_config = write_value_param_config(temp_dir.path(), "i64");
    let non_utf8_runtime_config = Path::new(OsStr::from_bytes(b"/tmp/\xffruntime.json5"));
    let _env_guard = EnvAndDirGuard::new(temp_dir.path(), non_utf8_runtime_config);

    // A standalone config with valid parameters, so a standalone init would
    // succeed.
    let config = StandaloneConfig::new().with_parameters_json(serde_json::json!({ "value": 7 }));

    let Err(err) = NodeBuilder::<ValueParam>::new()
        .with_config_path(&peppy_config)
        .standalone(config)
        .init()
    else {
        panic!("init should select daemon mode and fail on the non-UTF-8 value");
    };

    assert_matches!(
        err,
        PeppyError::MissingInstanceIdEnvVar { .. },
        "expected MissingInstanceIdEnvVar, got: {err:?}"
    );
}

/// The slot helpers that generated code splices refuse a `link_id` the manifest
/// declares no slot for, naming the slot kind and the `link_id` they were given.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slot_helpers_name_an_undeclared_slot() {
    let router = HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
        .await
        .expect("failed to start honez router for test");
    let temp_dir = tempfile::tempdir().expect("temp dir should be created");
    let peppy_config = write_value_param_config(temp_dir.path(), "i64");
    let standalone_config = StandaloneConfig::new()
        .with_parameters_json(serde_json::json!({ "value": 1 }))
        .with_messaging(&router.host, router.port);
    let processor = peppylib::runtime::Processor::new_standalone(&peppy_config, &standalone_config)
        .expect("standalone processor");
    let node_runner = peppylib::runtime::NodeRunner::new(processor)
        .await
        .expect("node runner");

    let Err(subscribe_error) = peppylib::runtime::subscribe_peer(
        &node_runner,
        "missing",
        "test_pairing",
        "v1",
        "topic",
        config::node::QoSProfile::Reliable,
    )
    .await
    else {
        panic!("subscribe_peer must refuse an undeclared pairing slot");
    };
    assert_matches!(&subscribe_error, PeppyError::UnknownPairingSlot { link_id } if link_id == "missing",
        "expected UnknownPairingSlot for `missing`, got: {subscribe_error:?}"
    );

    let Err(publisher_error) = peppylib::runtime::declare_peer_publisher(
        &node_runner,
        "missing",
        "test_pairing",
        "v1",
        "topic",
        config::node::QoSProfile::Reliable,
    ) else {
        panic!("declare_peer_publisher must refuse an undeclared pairing slot");
    };
    assert_matches!(&publisher_error, PeppyError::UnknownPairingSlot { link_id } if link_id == "missing",
        "expected UnknownPairingSlot for `missing`, got: {publisher_error:?}"
    );

    let Err(observe_error) = peppylib::runtime::subscribe_observed(
        &node_runner,
        "missing",
        "test_pairing",
        "v1",
        "topic",
        config::node::QoSProfile::Reliable,
    )
    .await
    else {
        panic!("subscribe_observed must refuse an undeclared observer slot");
    };
    assert_matches!(&observe_error, PeppyError::UnknownObservationSlot { link_id } if link_id == "missing",
        "expected UnknownObservationSlot for `missing`, got: {observe_error:?}"
    );
}

/// A node under a daemon reads the setup budget the daemon wrote into its
/// launch config.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_node_reads_the_setup_budget_of_its_launch_config() {
    let stack = start_daemon_stack_with_lifecycle(TEST_NODE_PEPPY_CONFIG, |lifecycle| {
        lifecycle.setup_timeout_secs =
            config::node::SetupTimeout::from_secs(180).expect("in range");
    })
    .await;

    let (budget_tx, budget_rx) = tokio::sync::oneshot::channel::<Duration>();
    let mut runner_task = tokio::task::spawn_blocking(move || {
        NodeBuilder::new().run(async |_parameters: Parameters, node_runner| {
            let _ = budget_tx.send(node_runner.setup_timeout());
            Ok(())
        })
    });

    let budget = tokio::time::timeout(Duration::from_secs(5), budget_rx)
        .await
        .expect("runner setup should run")
        .expect("the setup budget should be sent");
    assert_eq!(budget, Duration::from_secs(180));

    send_shutdown_when_reachable(&stack, &mut runner_task).await;
    tokio::time::timeout(Duration::from_secs(10), &mut runner_task)
        .await
        .expect("runner should exit")
        .expect("runner task should not panic")
        .expect("runner should return Ok");
}

/// A node that answered ready answers the shutdown request, and the shutdown
/// ends a setup that waits forever, with its hook run: this is how the daemon
/// stops a starting instance that answered ready. The order in which the
/// runtime declares the two services, the shutdown request first, is checked
/// by `the_shutdown_request_is_served_before_the_ready_signal` in the
/// runtime's unit tests, on a mock session that records it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_answers_ready_answers_the_shutdown_request() {
    let stack = start_daemon_stack(TEST_NODE_PEPPY_CONFIG, None).await;

    let (hook_tx, hook_rx) = tokio::sync::oneshot::channel::<()>();
    let mut runner_task = tokio::task::spawn_blocking(move || {
        NodeBuilder::new().run(async |_parameters: Parameters, node_runner| {
            node_runner.on_shutdown(async move {
                let _ = hook_tx.send(());
            });
            std::future::pending::<()>().await;
            Ok(())
        })
    });

    let messenger = stack.connect_control_messenger().await;

    // The daemon's ready wait: poll until the node answers.
    poll_test_node_until_answered(
        &messenger,
        &mut runner_task,
        NODE_READY_SERVICE,
        Payload::from_static(b"ready"),
    )
    .await;

    assert!(
        is_test_node_service_reachable(&messenger, SHUTDOWN_SERVICE).await,
        "a node that answered ready must already serve the shutdown request"
    );
    poll_test_node(
        &messenger,
        SHUTDOWN_SERVICE,
        Payload::from_static(b"shutdown"),
        Duration::from_secs(2),
    )
    .await
    .expect("the shutdown request should be answered");

    tokio::time::timeout(Duration::from_secs(10), &mut runner_task)
        .await
        .expect("runner should exit while its setup still waits")
        .expect("runner task should not panic")
        .expect("runner should return Ok");
    hook_rx
        .await
        .expect("the shutdown hook registered during setup should have run");
}
