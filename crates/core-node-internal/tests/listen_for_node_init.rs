mod common;

use common::{assert_failure, start_core_node_with_mock_messenger};
use config::consts::{NODE_CONFIG_FILE, PEPPYGEN_OUTPUT_PATH};
use config::failure_kind::PeppyFailureKind;
use config::node::Toolchain;
use config_test_support::assert_contains_all;
use core_node_api::encoding::{NodeInitRequest, NodeInitResponse};
use daemon_config::consts::{
    DEFAULT_PYTHON_BASE_IMAGE, DEFAULT_RUST_BASE_IMAGE, PEPPY_OUTPUT_DIR, PEPPYLIB_OUTPUT_PATH,
};
use peppylib::messaging::Failure;
use std::fs;
use std::path::Path;
use std::time::Duration;
use tempfile::tempdir;
use tokio::process::Command;

const NODE_INIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Sends `request` to the `node_init` service of the started core node and
/// returns the response, or the failure of the daemon's error reply. Panics
/// when the request fails without a reply.
async fn send_node_init(
    started_core_node: &common::StartedCoreNode,
    request: &NodeInitRequest,
) -> Result<NodeInitResponse, Failure> {
    common::poll_core_node_as(
        started_core_node,
        common::CALLER_INSTANCE_ID,
        request,
        NODE_INIT_TIMEOUT,
    )
    .await
    .map_err(|error| {
        error
            .failure()
            .cloned()
            .unwrap_or_else(|| panic!("node_init failed without an error reply: {error}"))
    })
}

/// Asserts the files every initialized node has, whatever its toolchain: the
/// node directory with its git hash, its node config, the generated peppygen
/// output with its codegen fingerprint, and its `.gitignore`.
fn assert_node_scaffold(node_dir: &Path) {
    assert!(
        node_dir.exists(),
        "node_dir should exist at {}",
        node_dir.display()
    );

    let guidance = fs::read_to_string(node_dir.join("AGENTS.md")).expect("read node guidance");
    assert_contains_all(
        &guidance,
        &[
            "peppy node sync",
            "peppygen",
            "peppylib",
            "monotonic()",
            "clock.tick",
        ],
    );

    let git_hash_file = node_dir.join(PEPPY_OUTPUT_DIR).join("git.hash");
    assert!(
        git_hash_file.exists(),
        "git.hash file should exist at {}",
        git_hash_file.display()
    );

    let node_config_path = node_dir.join(NODE_CONFIG_FILE);
    assert!(
        node_config_path.exists(),
        "node config should exist at {}",
        node_config_path.display()
    );

    let peppygen_dir = node_dir.join(PEPPYGEN_OUTPUT_PATH);
    assert!(
        peppygen_dir.exists(),
        "peppygen directory should exist at {}",
        peppygen_dir.display()
    );

    assert!(
        config::fingerprint::read_codegen_fingerprint(&node_config_path, PEPPYGEN_OUTPUT_PATH)
            .is_ok(),
        "fingerprint file should exist in peppygen directory"
    );

    let gitignore_path = node_dir.join(".gitignore");
    assert!(
        gitignore_path.exists(),
        ".gitignore should exist at {}",
        gitignore_path.display()
    );
}

/// Asserts the Cargo project of a Rust node: a `Cargo.toml` that depends on
/// the generated peppygen crate, and a `src/main.rs`.
fn assert_cargo_project(node_dir: &Path) {
    assert!(node_dir.join("clippy.toml").is_file());
    let cargo_toml_path = node_dir.join("Cargo.toml");
    assert!(
        cargo_toml_path.exists(),
        "node Cargo.toml should exist at {}",
        cargo_toml_path.display()
    );
    let cargo_toml =
        fs::read_to_string(&cargo_toml_path).expect("failed to read generated Cargo.toml");
    assert!(
        cargo_toml.contains("peppygen"),
        "Cargo.toml should contain peppygen dependency, got:\n{cargo_toml}"
    );
    assert!(
        cargo_toml.contains(PEPPYGEN_OUTPUT_PATH),
        "Cargo.toml should reference generated peppygen path, got:\n{cargo_toml}"
    );

    let main_rs_path = node_dir.join("src/main.rs");
    assert!(
        main_rs_path.exists(),
        "src/main.rs should exist at {}",
        main_rs_path.display()
    );
}

/// Asserts the uv project of the Python node `node_name`: a `pyproject.toml`
/// that depends on the generated peppygen package and the deployed peppylib,
/// and the `src/<node_name>` package with its `__init__.py` and `__main__.py`.
fn assert_uv_project(node_dir: &Path, node_name: &str) {
    assert!(!node_dir.join("clippy.toml").exists());
    let pyproject_toml_path = node_dir.join("pyproject.toml");
    assert!(
        pyproject_toml_path.exists(),
        "pyproject.toml should exist at {}",
        pyproject_toml_path.display()
    );
    let pyproject_toml =
        fs::read_to_string(&pyproject_toml_path).expect("failed to read generated pyproject.toml");
    assert!(
        pyproject_toml.contains("peppygen"),
        "pyproject.toml should contain peppygen dependency, got:\n{pyproject_toml}"
    );
    assert!(
        pyproject_toml.contains(PEPPYGEN_OUTPUT_PATH),
        "pyproject.toml should reference generated peppygen path, got:\n{pyproject_toml}"
    );
    assert!(
        pyproject_toml.contains("peppylib"),
        "pyproject.toml should contain peppylib dependency, got:\n{pyproject_toml}"
    );
    assert!(
        pyproject_toml.contains(PEPPYLIB_OUTPUT_PATH),
        "pyproject.toml should reference deployed peppylib path, got:\n{pyproject_toml}"
    );

    let init_py_path = node_dir.join(format!("src/{node_name}/__init__.py"));
    assert!(
        init_py_path.exists(),
        "src/{}/__init__.py should exist at {}",
        node_name,
        init_py_path.display()
    );

    let main_py_path = node_dir.join(format!("src/{node_name}/__main__.py"));
    assert!(
        main_py_path.exists(),
        "src/{}/__main__.py should exist at {}",
        node_name,
        main_py_path.display()
    );
}

/// Asserts the container setup of a node initialized with a container: an
/// `apptainer.def` that bootstraps from `base_image`, and a `container:`
/// section in the node config.
fn assert_container_definition(node_dir: &Path, base_image: &str) {
    let apptainer_def_path = node_dir.join("apptainer.def");
    assert!(
        apptainer_def_path.exists(),
        "apptainer.def should exist at {}",
        apptainer_def_path.display()
    );
    let apptainer_def =
        fs::read_to_string(&apptainer_def_path).expect("failed to read generated apptainer.def");
    assert_contains_all(
        &apptainer_def,
        &["Bootstrap: docker", &format!("From: {base_image}")],
    );

    let node_config = fs::read_to_string(node_dir.join(NODE_CONFIG_FILE))
        .expect("failed to read generated peppy.json5");
    assert_contains_all(&node_config, &["container:"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listen_for_node_init_rust_success() {
    const NODE_NAME: &str = "example_node";

    let started_core_node = start_core_node_with_mock_messenger().await;

    let nodes_root = common::new_test_data_dir();

    let response = send_node_init(
        &started_core_node,
        &NodeInitRequest::new(
            nodes_root.path(),
            NODE_NAME,
            node_description(),
            "abc123",
            false,
            Toolchain::Cargo,
        ),
    )
    .await;

    if let Err(failure) = response {
        panic!("node_init should succeed, got error: {failure}");
    }

    let node_dir = nodes_root.path().join(NODE_NAME);
    assert_node_scaffold(&node_dir);
    assert_cargo_project(&node_dir);
    assert_node_lints(&node_dir).await;
}

async fn assert_node_lints(node_dir: &Path) {
    config_test_support::seed_workspace_lockfile(Path::new(env!("CARGO_MANIFEST_DIR")), node_dir);
    let mut clippy = Command::new("cargo");
    clippy
        .args([
            "clippy",
            "--offline",
            "--color=never",
            "--all-targets",
            "--no-deps",
            "--",
            "-D",
            "warnings",
        ])
        .env("CARGO_TARGET_DIR", node_dir.join("target"))
        .current_dir(node_dir);

    let source = r"pub async fn bind(runner: &peppygen::NodeRunner) -> peppygen::Result<()> {
    peppygen::clock::init(runner).await?;
    let _ = peppylib::clock::subscribe;
    let _ = peppylib::TopicPublisher::publish;
    let _ = peppylib::testing::HarnessClock::Consumer;
    Ok(())
}";
    fs::write(node_dir.join("tests/clock.rs"), source).unwrap();
    let clean = clippy.output().await.expect("lint the generated node");
    assert!(
        clean.status.success(),
        "{}",
        String::from_utf8_lossy(&clean.stderr)
    );

    let direct = r#"use peppylib::messaging::{ConcurrentAction, SenderTarget, ServiceTarget};
use peppylib::runtime;

pub async fn bypass(runner: &peppygen::NodeRunner, target: SenderTarget) -> peppygen::Result<()> {
    peppylib::clock::for_node(runner).await?;
    let _ = peppylib::TopicMessenger::declare_publisher;
    let _ = peppylib::runtime::subscribe_bound_set;
    let _ = runtime::declare_endpoint_publisher;
    let _ = runtime::subscribe_commands;
    let _ = runtime::listen_at_endpoint;
    let _ = runtime::expose_at_endpoint;
    let node = target.clone();
    peppylib::ServiceMessenger::listen(runner.messenger(), "core", "instance", node, "status")
        .await?;
    let _ = |node: SenderTarget| {
        ConcurrentAction::expose(runner.messenger(), "core", "instance", node, "move", false)
    };
    let _ = peppylib::ActionMessenger::send_goal;
    peppylib::ServiceMessenger::poll(
        runner.messenger(), "core", "instance", target, "status",
        ServiceTarget::Any, peppylib::Payload::new(), None,
    ).await?;
    Ok(())
}"#;
    fs::write(node_dir.join("tests/direct.rs"), direct).unwrap();
    let bypass = clippy.output().await.expect("lint direct runtime calls");
    assert!(!bypass.status.success());
    assert_contains_all(
        &String::from_utf8_lossy(&bypass.stderr),
        &[
            "disallowed_methods",
            "peppylib::runtime::declare_endpoint_publisher",
            "peppylib::runtime::subscribe_commands",
            "peppylib::runtime::listen_at_endpoint",
            "peppylib::runtime::expose_at_endpoint",
            "peppygen::clock::init",
            "peppygen::emitted_topics",
            "peppygen::consumed_topics",
            "peppygen::exposed_services",
            "peppygen::consumed_services",
            "peppygen::exposed_actions",
            "peppygen::consumed_actions::<link>::<action>::ActionHandle::fire_goal",
        ],
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listen_for_node_init_rust_container_success() {
    const NODE_NAME: &str = "example_node";

    let started_core_node = start_core_node_with_mock_messenger().await;

    let nodes_root = tempdir().expect("failed to create temp nodes root directory");

    let response = send_node_init(
        &started_core_node,
        &NodeInitRequest::new(
            nodes_root.path(),
            NODE_NAME,
            node_description(),
            "abc123",
            true,
            Toolchain::Cargo,
        ),
    )
    .await;

    if let Err(failure) = response {
        panic!("node_init should succeed, got error: {failure}");
    }

    let node_dir = nodes_root.path().join(NODE_NAME);
    assert_node_scaffold(&node_dir);
    assert_cargo_project(&node_dir);
    assert_container_definition(&node_dir, DEFAULT_RUST_BASE_IMAGE);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listen_for_node_init_python_success() {
    const NODE_NAME: &str = "example_node";

    let started_core_node = start_core_node_with_mock_messenger().await;

    let nodes_root = tempdir().expect("failed to create temp nodes root directory");

    let response = send_node_init(
        &started_core_node,
        &NodeInitRequest::new(
            nodes_root.path(),
            NODE_NAME,
            node_description(),
            "abc123",
            false,
            Toolchain::Uv,
        ),
    )
    .await;

    if let Err(failure) = response {
        panic!("node_init should succeed, got error: {failure}");
    }

    let node_dir = nodes_root.path().join(NODE_NAME);
    assert_node_scaffold(&node_dir);
    assert_uv_project(&node_dir, NODE_NAME);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listen_for_node_init_python_container_success() {
    const NODE_NAME: &str = "example_node";

    let started_core_node = start_core_node_with_mock_messenger().await;

    let nodes_root = tempdir().expect("failed to create temp nodes root directory");

    let response = send_node_init(
        &started_core_node,
        &NodeInitRequest::new(
            nodes_root.path(),
            NODE_NAME,
            node_description(),
            "abc123",
            true,
            Toolchain::Uv,
        ),
    )
    .await;

    if let Err(failure) = response {
        panic!("node_init should succeed, got error: {failure}");
    }

    let node_dir = nodes_root.path().join(NODE_NAME);
    assert_node_scaffold(&node_dir);
    assert_uv_project(&node_dir, NODE_NAME);
    assert_container_definition(&node_dir, DEFAULT_PYTHON_BASE_IMAGE);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listen_for_node_init_fails_if_directory_exists() {
    const NODE_NAME: &str = "existing_node";

    let started_core_node = start_core_node_with_mock_messenger().await;

    let nodes_root = tempdir().expect("failed to create temp nodes root directory");
    let node_dir = nodes_root.path().join(NODE_NAME);

    fs::create_dir_all(&node_dir).expect("failed to pre-create node directory");
    let sentinel_path = node_dir.join("AGENTS.md");
    fs::write(&sentinel_path, "do not overwrite").expect("failed to write sentinel file");

    assert!(
        !node_dir.join(NODE_CONFIG_FILE).exists(),
        "precondition: node config should not exist"
    );
    assert!(
        !node_dir.join(".gitignore").exists(),
        "precondition: .gitignore should not exist"
    );
    assert!(
        !node_dir.join(PEPPYGEN_OUTPUT_PATH).exists(),
        "precondition: peppygen output should not exist"
    );

    let response = send_node_init(
        &started_core_node,
        &NodeInitRequest::new(
            nodes_root.path(),
            NODE_NAME,
            node_description(),
            "abc123",
            false,
            Toolchain::Cargo,
        ),
    )
    .await;

    assert_failure(
        &response.expect_err("node_init should fail"),
        PeppyFailureKind::PreconditionFailed,
        "Node directory already exists",
    );

    assert_eq!(
        fs::read_to_string(sentinel_path).unwrap(),
        "do not overwrite"
    );
    assert!(!node_dir.join("clippy.toml").exists());
    assert!(
        !node_dir.join(NODE_CONFIG_FILE).exists(),
        "node config should not be created when node_dir already exists"
    );
    assert!(
        !node_dir.join(".gitignore").exists(),
        ".gitignore should not be created when node_dir already exists"
    );
    assert!(
        !node_dir.join(PEPPYGEN_OUTPUT_PATH).exists(),
        "peppygen output should not be created when node_dir already exists"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listen_for_node_init_fails_if_node_directory_cannot_be_created() {
    const NODE_NAME: &str = "unreachable_node";

    let started_core_node = start_core_node_with_mock_messenger().await;

    // The nodes root is a regular file, so the node directory under it does
    // not exist yet and cannot be created either.
    let scratch = tempdir().expect("failed to create temp scratch directory");
    let nodes_root = scratch.path().join("not_a_directory");
    fs::write(&nodes_root, "a file, not a directory").expect("failed to write nodes root file");

    let response = send_node_init(
        &started_core_node,
        &NodeInitRequest::new(
            &nodes_root,
            NODE_NAME,
            node_description(),
            "abc123",
            false,
            Toolchain::Cargo,
        ),
    )
    .await;

    let failure = response.expect_err("node_init should fail");
    assert_failure(
        &failure,
        PeppyFailureKind::AttemptFailed,
        "Failed to create node directory: ",
    );
    assert!(
        failure
            .message()
            .starts_with("Failed to create node directory: "),
        "error should say the node directory could not be created, got: {failure}"
    );
    assert_eq!(
        fs::read_to_string(&nodes_root).expect("failed to read nodes root file"),
        "a file, not a directory",
        "the nodes root file should be left untouched"
    );
}

/// The description that each scaffolded manifest gets.
fn node_description() -> config::description::Description {
    config::description::Description::new("A node that greets.").unwrap()
}
