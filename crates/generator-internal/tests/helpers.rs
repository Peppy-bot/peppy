#![allow(dead_code, reason = "each test binary uses a part of these helpers")]

use config::consts::{
    NODE_CONFIG_FILE, PEPPYGEN_OUTPUT_PATH, PYTHON_MAX_VERSION, PYTHON_MIN_VERSION,
};
use config::failure_kind::MemberSection;
use config::node::{MessageFormat, PeppygenLanguage};
use daemon_config::consts::{PEPPYLIB_OUTPUT_PATH, PeppyDirs};
use generator::{NodeTree, generate_peppygen_lib};
use peppylib::messaging::ServiceTarget;
use peppylib::messaging::{ActionMessenger, NODE_HEALTH_SERVICE, SHUTDOWN_SERVICE};
use peppylib::messaging::{ProducerRef, SenderTarget};
use peppylib::{MessengerHandle, ServiceMessenger};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;
use std::{fs, thread, time::Duration};
use tempfile::TempDir;
use tokio::time::sleep;

/// Returns a `PeppyDirs` instance suitable for use in tests.
///
/// Uses `PeppyDirs::default()` since generator tests need access to the real
/// shared cache directories for deploying vendored crates and Python packages.
pub(crate) fn test_peppy_dirs() -> PeppyDirs {
    PeppyDirs::default()
}

/// Runs [`generate_peppygen_lib`] the way the tests run it: git hash
/// `test-hash`, the shared [`test_peppy_dirs`], the default (symlink) deploy
/// mode, the node's own `peppy.json5` and the source node tree.
pub(crate) fn generate_test_peppygen_lib(
    language: PeppygenLanguage,
    node_dir: &Path,
    interfaces: Vec<generator::DeploymentInterface>,
) -> Result<(), generator::GeneratorError> {
    generate_peppygen_lib(
        language,
        node_dir,
        interfaces,
        "test-hash",
        &test_peppy_dirs(),
        generator::CrateDeployMode::default(),
        None,
        NodeTree::Source,
    )
}

/// A consumed service whose producer declares no request (or response) format
/// reaches the generator as an empty `MessageFormat`: the daemon defaults the
/// absent side rather than passing an `Option`. A parsed format is never
/// empty, so the empty case is built the way the daemon builds it.
pub(crate) fn empty_message_format() -> MessageFormat {
    MessageFormat::default()
}

/// A node dependency slot at the manifest's default `one` cardinality,
/// for tests where cardinality is irrelevant to what is being verified.
/// Cardinality-specific tests spell out `DependencyContext::native` with
/// an explicit fourth argument instead.
pub(crate) fn native_dep(
    node_name: &str,
    node_tag: &str,
    link_id: &str,
) -> generator::DependencyContext {
    generator::DependencyContext::native(
        node_name,
        node_tag,
        link_id,
        config::node::Cardinality::One,
    )
}

/// Contract twin of [`native_dep`]: a `depends_on.contracts` slot at the
/// manifest's default `one` cardinality, so the generated modules address
/// their producer through `SenderTarget::contract`. The contract declares no
/// failure kinds of its own.
pub(crate) fn contract_dep(
    contract_name: &str,
    contract_tag: &str,
    link_id: &str,
) -> generator::DependencyContext {
    contract_dep_with_kinds(contract_name, contract_tag, link_id, &[], &[])
}

/// [`contract_dep`] for a contract whose `failure_kinds` block declares
/// `kinds`, each a name and its meaning, which `members` each list.
pub(crate) fn contract_dep_with_kinds(
    contract_name: &str,
    contract_tag: &str,
    link_id: &str,
    kinds: &[(&str, &str)],
    members: &[(MemberSection, &str)],
) -> generator::DependencyContext {
    generator::DependencyContext::contract(
        contract_name,
        contract_tag,
        link_id,
        config::node::Cardinality::One,
        failure_kinds(kinds, members),
    )
}

/// The kinds of a contract whose `failure_kinds` block declares `kinds`,
/// each a name and its meaning, in that order, and whose `members` each list
/// all of them.
pub(crate) fn failure_kinds(
    kinds: &[(&str, &str)],
    members: &[(MemberSection, &str)],
) -> config::failure_kind::ContractKinds {
    let name = |name: &str| {
        config::failure_kind::FailureKindName::parse(name).expect("a valid failure kind name")
    };
    let declared = config::failure_kind::ContractFailureKinds::new(
        kinds
            .iter()
            .map(|(kind, meaning)| (name(kind), meaning.to_string())),
    )
    .expect("a valid failure_kinds block");
    let listed: Vec<_> = kinds.iter().map(|(kind, _)| name(kind)).collect();
    config::failure_kind::ContractKinds::new(
        declared,
        members
            .iter()
            .map(|(section, member)| (*section, member.to_string(), listed.clone())),
    )
    .expect("each member lists declared kinds")
}

pub(crate) const TEST_NODE_TAG: &str = "v1";

/// The core node every node instance of the communication tests runs on.
pub(crate) const TEST_CORE_NODE: &str = "test_core";
/// The per-boot instance id of the daemon that the test runtime configs name.
/// No daemon runs in these tests, so nothing beats under it.
pub(crate) const TEST_CORE_NODE_INSTANCE_ID: &str = "test-core-boot";

/// The instance id the communication tests probe and shut nodes down as. No
/// node runs under it: it names the test harness on the wire.
pub(crate) const SHUTDOWN_SENDER_INSTANCE_ID: &str = "test_shutdown_sender";

/// Re-exported so the communication test files can name the messaging topology
/// for their `#[case]` parameterization without reaching into the internal path.
pub(crate) use daemon_config::peppy_config::LocalNodesTopology;

/// Applies a messaging topology to a node's runtime config before it is written
/// and handed to a spawned node. This is the single seam the dual-topology
/// communication tests use to run the same body under both the peer (gossip on)
/// and router (gossip off) topology without duplicating the body.
pub(crate) fn apply_topology(
    mut config: config::runtime::RuntimeConfig,
    topology: LocalNodesTopology,
) -> config::runtime::RuntimeConfig {
    config.discovery.gossip = topology.gossip();
    config
}

/// The `execution` block body of every Rust consumer stub.
pub(crate) const RUST_STUB_EXECUTION: &str = r#"language: "rust",
    run_cmd: ["./target/release/generated_node"]"#;

/// Consumer-side variant of [`STUB_NODE_CONFIG`]: declares one
/// `depends_on.nodes` slot so the runtime resolves the slot's bound
/// producers from the boot config's `slot_bindings` (an undeclared slot
/// would stay silent). `link_id` must match the `DependencyContext`
/// `link_id` the test's generator calls use.
pub(crate) fn consumer_stub_node_config(dep_name: &str, dep_tag: &str, link_id: &str) -> String {
    consumer_stub_node_config_with_execution(
        "nodes",
        dep_name,
        dep_tag,
        link_id,
        None,
        RUST_STUB_EXECUTION,
    )
}

/// Variant of [`consumer_stub_node_config`] whose slot declares an
/// explicit `cardinality`, so the runtime validates the bound set against
/// that cardinality instead of the default exactly-one rule.
pub(crate) fn multi_consumer_stub_node_config(
    dep_name: &str,
    dep_tag: &str,
    link_id: &str,
    cardinality: &str,
) -> String {
    consumer_stub_node_config_with_execution(
        "nodes",
        dep_name,
        dep_tag,
        link_id,
        Some(cardinality),
        RUST_STUB_EXECUTION,
    )
}

/// Contract-slot variant of [`multi_consumer_stub_node_config`]: the slot is
/// declared under `depends_on.contracts`, so the generated modules address
/// their producers through `SenderTarget::contract`.
pub(crate) fn contract_consumer_stub_node_config(
    contract_name: &str,
    contract_tag: &str,
    link_id: &str,
    cardinality: &str,
    execution: &str,
) -> String {
    consumer_stub_node_config_with_execution(
        "contracts",
        contract_name,
        contract_tag,
        link_id,
        Some(cardinality),
        execution,
    )
}

/// The manifest of a node that implements the contract `contract_name` at
/// `link_id`, whose `execution` block has the body `execution`.
pub(crate) fn implementer_stub_node_config(
    contract_name: &str,
    link_id: &str,
    execution: &str,
) -> String {
    format!(
        r#"{{
  peppy_schema: "node/v1",
  manifest: {{
    name: "generated_node",
    tag: "v1",
    description: ["A test node."],
    implements: [{{ name: "{contract_name}", tag: "{TEST_NODE_TAG}", link_id: "{link_id}" }}]
  }},
  execution: {{
    {execution}
  }}
}}
"#
    )
}

/// The producer that `target` names on `core_node`, written as a launcher
/// writes the target of a link: `<instance_id>` for a node slot, and
/// `<instance_id>/<slot>` for the implementation slot of a contract.
pub(crate) fn test_producer(core_node: &str, target: &str) -> ProducerRef {
    let target: config::runtime::LinkTarget = target.parse().expect("a valid test link target");
    ProducerRef::new(core_node, target.instance_id).with_endpoint(target.endpoint)
}

/// Shared manifest template behind [`consumer_stub_node_config`],
/// [`multi_consumer_stub_node_config`],
/// [`contract_consumer_stub_node_config`] and
/// [`python_consumer_stub_node_config`]. `slot_list` names the `depends_on`
/// list the slot is declared in (`"nodes"` or `"contracts"`; node slots and
/// contract slots size their bound sets identically, so the list name is the
/// whole difference the fixture carries), `execution` is the body of the
/// `execution` block, and `cardinality` the slot's optional explicit
/// declaration (`None` leaves the manifest's `one` default).
fn consumer_stub_node_config_with_execution(
    slot_list: &str,
    dep_name: &str,
    dep_tag: &str,
    link_id: &str,
    cardinality: Option<&str>,
    execution: &str,
) -> String {
    let cardinality_field =
        cardinality.map_or_default(|cardinality| format!(r#", cardinality: "{cardinality}""#));
    format!(
        r#"{{
  peppy_schema: "node/v1",
  manifest: {{
    name: "generated_node",
    tag: "v1",
    description: ["A test node."],
    depends_on: {{
      {slot_list}: [{{ name: "{dep_name}", tag: "{dep_tag}", link_id: "{link_id}"{cardinality_field} }}]
    }}
  }},
  execution: {{
    {execution}
  }}
}}
"#
    )
}

/// Binds `link_id` to a single producer on the runtime config, exactly
/// what the launcher's binding validator materializes for
/// `--link link_id@instance` on a `cardinality: "one"` slot.
pub(crate) fn bind_slot(
    mut config: config::runtime::RuntimeConfig,
    link_id: &str,
    producer_core_node: &str,
    producer_target: &str,
) -> config::runtime::RuntimeConfig {
    config.node_instance.slot_bindings.insert(
        link_id.to_string(),
        config::runtime::BoundProducers::from(test_producer(producer_core_node, producer_target)),
    );
    config
}

/// Binds `link_id` to an ordered producer set on the runtime config,
/// exactly what the binding validator materializes for a multi-cardinality
/// slot bound to `producer_targets` (in declaration order, possibly
/// empty for a `zero_or_more` slot).
pub(crate) fn bind_slot_many(
    mut config: config::runtime::RuntimeConfig,
    link_id: &str,
    producer_core_node: &str,
    producer_targets: &[&str],
) -> config::runtime::RuntimeConfig {
    let producers: Vec<ProducerRef> = producer_targets
        .iter()
        .map(|target| test_producer(producer_core_node, target))
        .collect();
    config.node_instance.slot_bindings.insert(
        link_id.to_string(),
        config::runtime::BoundProducers::try_from(producers)
            .expect("test producer sets are duplicate-free"),
    );
    config
}

/// Builds a node-shaped [`SenderTarget`] with the standard test tag. Panics on
/// invalid names; tests use known-good values only.
pub(crate) fn test_node_target(name: &str) -> SenderTarget {
    SenderTarget::node(name, TEST_NODE_TAG).expect("test node target")
}

/// Builds a contract-shaped [`SenderTarget`] with the standard test tag, the
/// shape both ends of a contract-backed interface address on the wire.
pub(crate) fn test_contract_target(name: &str) -> SenderTarget {
    SenderTarget::contract(name, TEST_NODE_TAG).expect("test contract target")
}

pub(crate) const STUB_NODE_CONFIG: &str = r#"{
  peppy_schema: "node/v1",
  manifest: {
    name: "generated_node",
    tag: "v1",
    description: ["A test node."],
  },
  execution: {
    language: "rust",
    run_cmd: ["./target/release/generated_node"]
  }
}
"#;

pub(crate) fn prepare_directories(
    temp_dir: &TempDir,
) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let user_node = temp_dir.path().join("user_node");
    let output_dir = user_node.join(PEPPYGEN_OUTPUT_PATH);
    let peppy_node_config = user_node.join(NODE_CONFIG_FILE);
    fs::create_dir_all(&output_dir).unwrap();
    fs::create_dir_all(&user_node).unwrap();
    fs::write(&peppy_node_config, STUB_NODE_CONFIG).unwrap();
    (output_dir, user_node, peppy_node_config)
}

pub(crate) fn init_test_env<G: Default>(
    temp_dir: &TempDir,
    node_config: &str,
) -> (
    G,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let (output_dir, user_node, peppy_node_config_path) = prepare_directories(temp_dir);
    fs::write(&peppy_node_config_path, node_config).unwrap();
    (G::default(), output_dir, user_node, peppy_node_config_path)
}

pub(crate) fn copy_config_to_output(user_node: &Path, output_dir: &Path) -> std::path::PathBuf {
    let source = user_node.join(NODE_CONFIG_FILE);
    let destination = output_dir.join(NODE_CONFIG_FILE);
    fs::copy(&source, &destination).unwrap();
    destination
}

/// Generates a node's peppygen library with the `G` backend in a new project
/// under `temp_dir`: writes `node_config` as the node manifest, lets
/// `register_interfaces` add the node's interfaces, builds the library, and
/// writes the codegen fingerprint that the runtime checks at boot. Returns the
/// user node directory.
pub(crate) fn generate_node_project<G: generator::LanguageGenerator + Default>(
    temp_dir: &TempDir,
    node_config: &str,
    register_interfaces: impl FnOnce(&mut G),
) -> std::path::PathBuf {
    let (mut generator, output_dir, user_node, node_config_path) =
        init_test_env::<G>(temp_dir, node_config);
    register_interfaces(&mut generator);
    let staged_config = copy_config_to_output(&user_node, &output_dir);
    generator
        .build(
            &output_dir,
            &test_peppy_dirs(),
            generator::CrateDeployMode::default(),
        )
        .unwrap();
    fs::remove_file(staged_config).unwrap();
    config::fingerprint::create_codegen_fingerprint(
        &node_config_path,
        Path::new(PEPPYGEN_OUTPUT_PATH),
    );
    user_node
}

/// The runtime config of one test node instance: `node_name` at the test tag,
/// deployed as `instance_id` on [`TEST_CORE_NODE`] and connected to the test
/// router. Callers bind its slots and apply the topology before saving it.
pub(crate) fn test_node_runtime_config(
    router_host: &str,
    router_port: u16,
    node_name: &str,
    instance_id: &str,
) -> config::runtime::RuntimeConfig {
    config::runtime::RuntimeConfig::new(
        router_host,
        router_port,
        config::runtime::NodeInstanceConfig::new(config::runtime::Name::new(instance_id).unwrap()),
        node_name,
        TEST_NODE_TAG,
        TEST_CORE_NODE,
        TEST_CORE_NODE_INSTANCE_ID,
    )
    .unwrap()
}

/// Saves `config` as `peppy_runtime.json5` in `dir` and returns its path, the
/// value a spawned node reads from `RUNTIME_CONFIG_VAR_NAME`.
pub(crate) fn save_runtime_config(config: &config::runtime::RuntimeConfig, dir: &Path) -> String {
    let path = dir.join("peppy_runtime.json5");
    config.save_json5_launch_config(&path).unwrap();
    path.to_str().unwrap().to_owned()
}

const USER_NODE_LAUNCH_BIN: &str = "user_node";

/// Stable per-crate-dir hash used to derive the unique `user_node` and
/// `peppygen` package names. Canonicalizes so the same directory always hashes
/// identically regardless of how the path was spelled.
fn crate_identity_hash(crate_dir: &Path) -> u64 {
    let stable_identity = crate_dir
        .canonicalize()
        .unwrap_or_else(|_| crate_dir.to_path_buf());
    let mut hasher = DefaultHasher::new();
    stable_identity.hash(&mut hasher);
    hasher.finish()
}

pub(crate) fn test_wrapper_crate_name(crate_dir: &Path) -> String {
    format!("user_node_{:016x}", crate_identity_hash(crate_dir))
}

/// Per-test-unique package name for a node's generated `peppygen` library. The
/// generator names every node's library `peppygen`; that collision lets the
/// shared test target dir link one test's cached `peppygen` rlib into another
/// test's `user_node`. A unique name per crate dir keeps each test's peppygen a
/// distinct cargo unit. See [`rename_peppygen_package`] and [`compile_project`].
pub(crate) fn peppygen_crate_name(crate_dir: &Path) -> String {
    format!("peppygen_{:016x}", crate_identity_hash(crate_dir))
}

/// Rewrites the generated `peppygen` crate's `Cargo.toml` `package.name` to the
/// per-test-unique [`peppygen_crate_name`]. The matching `user_node` manifest
/// (written by [`init_cargo_user_node`]) aliases the dependency back to
/// `peppygen` via `package = "..."`, so generated `use peppygen::…` code is
/// unaffected. Idempotent. No-op if the peppygen crate was not generated.
pub(crate) fn rename_peppygen_package(user_node_dir: &Path) {
    let unique = peppygen_crate_name(user_node_dir);
    let peppygen_cargo = user_node_dir.join(PEPPYGEN_OUTPUT_PATH).join("Cargo.toml");
    let Ok(contents) = fs::read_to_string(&peppygen_cargo) else {
        return;
    };
    if contents.contains(&format!("name = \"{unique}\"")) {
        return;
    }
    let renamed = contents.replacen("name = \"peppygen\"", &format!("name = \"{unique}\""), 1);
    assert_ne!(
        renamed,
        contents,
        "expected `name = \"peppygen\"` in generated peppygen Cargo.toml at {}",
        peppygen_cargo.display()
    );
    fs::write(&peppygen_cargo, renamed)
        .expect("failed to rewrite peppygen Cargo.toml package name");
}

/// The node-manifest dependency line for this crate dir's per-test-unique
/// peppygen package, aliased back to `peppygen`.
pub(crate) fn peppygen_dependency_line(crate_dir: &Path) -> String {
    format!(
        "peppygen = {{ package = \"{}\", path = \"{}\" }}",
        peppygen_crate_name(crate_dir),
        PEPPYGEN_OUTPUT_PATH,
    )
}

/// The dev-dependency section enabling the generated test surfaces
/// (`peppygen::mock` / `peppygen::fixtures`) the way `peppy node sync`
/// writes it into real node manifests.
pub(crate) fn peppygen_dev_dependency_line(crate_dir: &Path) -> String {
    format!(
        "[dev-dependencies]\npeppygen = {{ package = \"{}\", path = \"{}\", features = [\"testing\"] }}",
        peppygen_crate_name(crate_dir),
        PEPPYGEN_OUTPUT_PATH,
    )
}

/// Writes `library` as the crate of the generated node at `user_node` and
/// `tests` as its tests, which drive the setups of the library through the
/// generated harness, and runs them. `NODE::` in `tests` is the crate.
pub(crate) fn run_harness_tests(user_node: &Path, library: &str, tests: &str) {
    let crate_name = test_wrapper_crate_name(user_node);
    let manifest = format!(
        r#"[package]
name = "{crate_name}"
version = "0.1.0"
edition = "2024"

[lib]
name = "{crate_name}"
path = "src/lib.rs"

[dependencies]
tokio = {{ version = "1", features = ["macros", "rt-multi-thread", "time"] }}
peppylib = {{ path = "{PEPPYLIB_OUTPUT_PATH}" }}
{main_dep}
{dev_dep}
"#,
        main_dep = peppygen_dependency_line(user_node),
        dev_dep = peppygen_dev_dependency_line(user_node),
    );
    fs::write(user_node.join("Cargo.toml"), manifest).unwrap();
    fs::create_dir_all(user_node.join("src")).unwrap();
    fs::write(user_node.join("src/lib.rs"), library).unwrap();
    fs::create_dir_all(user_node.join("tests")).unwrap();
    fs::write(
        user_node.join("tests/harness.rs"),
        tests.replace("NODE::", &format!("{crate_name}::")),
    )
    .unwrap();
    run_cargo_test(user_node);
}

/// Runs `cargo test` inside a generated node crate (the node-author loop the
/// generated mock/fixtures surfaces exist for), against the shared test
/// target dir. Forwards the honezd binary this test toolchain resolved: the
/// node's vendored pmi is built without `build_honez`, so inside the test
/// environment (no `peppy` on PATH) it has nothing else to resolve.
pub(crate) fn run_cargo_test(dir: impl AsRef<Path>) {
    run_cargo_test_with(dir, |_| {});
}

/// [`run_cargo_test`], with `adjust` applied to the command last, such as to
/// set or remove a variable of the environment of the tests.
pub(crate) fn run_cargo_test_with(dir: impl AsRef<Path>, adjust: impl FnOnce(&mut Command)) {
    let dir = dir.as_ref();
    let target_dir = stable_test_target_dir();
    fs::create_dir_all(&target_dir).expect("failed to create stable test target directory");
    rename_peppygen_package(dir);
    config_test_support::seed_workspace_lockfile(Path::new(env!("CARGO_MANIFEST_DIR")), dir);

    let mut command = Command::new("cargo");
    command
        .arg("test")
        .env("CARGO_NET_OFFLINE", "true")
        .env("CARGO_TARGET_DIR", &target_dir)
        .current_dir(dir)
        .stdin(Stdio::null());
    if let Some(honezd) = pmi::HonezdFacade::resolved_honezd_binary() {
        command.env(pmi::HONEZD_PATH_VAR, honezd);
    }
    adjust(&mut command);
    let output = command
        .output()
        .expect("failed to invoke cargo test on generated node crate");
    assert!(
        output.status.success(),
        "cargo test failed for generated node crate with status: {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

pub(crate) fn executable_filename(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

pub(crate) fn init_cargo_user_node(to_dir: impl AsRef<Path>) {
    let crate_dir = to_dir.as_ref();
    fs::create_dir_all(crate_dir).expect("failed to create user node directory");
    let src_dir = crate_dir.join("src");
    fs::create_dir_all(&src_dir).expect("failed to create user node src directory");
    let main_rs = src_dir.join("main.rs");
    if !main_rs.exists() {
        fs::write(&main_rs, "fn main() {}\n").expect("failed to write default user node main.rs");
    }

    let cargo_toml_path = crate_dir.join("Cargo.toml");
    let crate_name = test_wrapper_crate_name(crate_dir);
    // Depend on the per-test-unique peppygen package, aliased back to `peppygen`
    // so the generated `use peppygen::…` code is unchanged. `compile_project`
    // renames the peppygen crate to match before building.
    let manifest = format!(
        r#"[package]
name = "{crate_name}"
version = "0.1.0"
edition = "2024"

[[bin]]
name = "{crate_name}"
path = "src/main.rs"

[dependencies]
tokio = {{ version = "1", features = ["macros", "rt-multi-thread", "time"] }}
{peppygen_dep}
"#,
        peppygen_dep = peppygen_dependency_line(crate_dir),
    );

    let should_write_manifest = match fs::read_to_string(&cargo_toml_path) {
        Ok(existing) => existing != manifest,
        Err(_) => true,
    };
    if should_write_manifest {
        fs::write(&cargo_toml_path, manifest).expect("failed to write user node Cargo.toml");
    }
}

/// Spawns the binary that [`compile_project`] copied to `target/debug` of
/// `dir`, with piped stdout and stderr. The binary runs directly rather than
/// through `cargo run`, which would contend for cargo's global package-cache
/// lock.
pub(crate) fn spawn_cargo_run(dir: &Path, env_vars: &[(&str, &str)]) -> std::process::Child {
    let binary_path = dir
        .join("target")
        .join("debug")
        .join(executable_filename(USER_NODE_LAUNCH_BIN));
    assert!(
        binary_path.exists(),
        "spawn_cargo_run needs compile_project first: no binary at {}",
        binary_path.display()
    );
    let mut command = Command::new(&binary_path);
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .current_dir(dir);

    for &(key, value) in env_vars {
        command.env(key, value);
    }

    command
        .spawn()
        .expect("failed to spawn the compiled user node")
}

/// Wraps a spawned child whose stdout/stderr are piped, draining them
/// from background threads into shared buffers. This lets a test
/// inspect stdout while the child is still running (for example, to
/// wait for a specific line to appear before sending shutdown) without
/// blocking on the pipe. Helpers that take a plain
/// `&mut std::process::Child` use the exposed `child` field.
pub(crate) struct CapturedChild {
    pub child: std::process::Child,
    stdout: Arc<Mutex<Vec<u8>>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    stdout_drainer: Option<thread::JoinHandle<()>>,
    stderr_drainer: Option<thread::JoinHandle<()>>,
}

impl CapturedChild {
    pub(crate) fn new(mut child: std::process::Child) -> Self {
        let stdout = Arc::new(Mutex::new(Vec::new()));
        let stderr = Arc::new(Mutex::new(Vec::new()));

        let stdout_drainer = child.stdout.take().map(|pipe| {
            let buf = Arc::clone(&stdout);
            thread::spawn(move || drain_pipe(pipe, &buf))
        });
        let stderr_drainer = child.stderr.take().map(|pipe| {
            let buf = Arc::clone(&stderr);
            thread::spawn(move || drain_pipe(pipe, &buf))
        });

        Self {
            child,
            stdout,
            stderr,
            stdout_drainer,
            stderr_drainer,
        }
    }

    /// Kills the child, reaps its exit status, and joins both drainer
    /// threads so the captured buffers reflect every byte the child wrote
    /// before its pipes closed. Idempotent against already-exited children
    /// (`kill` on a dead pid is a no-op error we ignore) so callers can
    /// invoke this from both the timeout and post-exit paths.
    fn reap_and_join(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self.stdout_drainer.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_drainer.take() {
            let _ = handle.join();
        }
    }

    /// Blocks until captured stdout contains `pattern` (as a substring).
    /// Panics if the child exits first or if `timeout` elapses.
    pub(crate) fn wait_for_stdout_contains(
        &mut self,
        pattern: &str,
        timeout: Duration,
        dir: &Path,
    ) {
        let start = Instant::now();
        let needle = pattern.as_bytes();
        loop {
            if stdout_contains(&self.stdout, needle) {
                return;
            }

            if let Some(status) = self
                .child
                .try_wait()
                .expect("failed to poll process status for generated project")
            {
                self.reap_and_join();
                let stdout = lossy_snapshot(&self.stdout);
                let stderr = lossy_snapshot(&self.stderr);
                panic!(
                    "process exited before stdout contained {:?} (status: {:?}) for project at {}\nstdout:\n{}\nstderr:\n{}",
                    pattern,
                    status.code(),
                    dir.display(),
                    stdout,
                    stderr,
                );
            }

            if start.elapsed() > timeout {
                self.reap_and_join();
                let stdout = lossy_snapshot(&self.stdout);
                let stderr = lossy_snapshot(&self.stderr);
                panic!(
                    "timed out after {:?} waiting for stdout to contain {:?} for project at {}\nstdout so far:\n{}\nstderr so far:\n{}",
                    timeout,
                    pattern,
                    dir.display(),
                    stdout,
                    stderr,
                );
            }

            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Waits for the child to exit and returns the captured output.
    /// Mirrors [`wait_for_child`] but pulls from the background buffers
    /// instead of reading the pipes directly (the drainer threads own
    /// them).
    pub(crate) fn wait(mut self, timeout: Option<Duration>, dir: &Path) -> std::process::Output {
        let start = Instant::now();
        loop {
            if let Some(limit) = timeout
                && start.elapsed() > limit
            {
                self.reap_and_join();
                panic!(
                    "process timed out after {:?} for project at {}\nstdout:\n{}\nstderr:\n{}",
                    limit,
                    dir.display(),
                    lossy_snapshot(&self.stdout),
                    lossy_snapshot(&self.stderr),
                );
            }

            if let Some(status) = self
                .child
                .try_wait()
                .expect("failed to poll process status for generated project")
            {
                // Joining the drainer handles guarantees the buffers
                // contain every byte the child wrote before its pipes
                // closed; a fixed sleep here would race against slow
                // drainers under load.
                if let Some(handle) = self.stdout_drainer.take() {
                    let _ = handle.join();
                }
                if let Some(handle) = self.stderr_drainer.take() {
                    let _ = handle.join();
                }
                let stdout = std::mem::take(&mut *self.stdout.lock().unwrap());
                let stderr = std::mem::take(&mut *self.stderr.lock().unwrap());
                return std::process::Output {
                    status,
                    stdout,
                    stderr,
                };
            }

            thread::sleep(Duration::from_millis(50));
        }
    }
}

fn drain_pipe<R: Read + Send + 'static>(mut pipe: R, buf: &Arc<Mutex<Vec<u8>>>) {
    let mut chunk = [0u8; 4096];
    while let Ok(n) = pipe.read(&mut chunk) {
        if n == 0 {
            break;
        }
        if let Ok(mut guard) = buf.lock() {
            guard.extend_from_slice(&chunk[..n]);
        }
    }
}

fn stdout_contains(buf: &Arc<Mutex<Vec<u8>>>, needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    let guard = buf.lock().unwrap();
    guard.windows(needle.len()).any(|w| w == needle)
}

fn lossy_snapshot(buf: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&buf.lock().unwrap()).into_owned()
}

/// What the consumer and the exposer of a two-node communication test
/// printed, read once both exited successfully.
pub(crate) struct ConsumerExposerOutput {
    pub consumer_stdout: String,
    pub consumer_stderr: String,
    pub exposer_stdout: String,
    pub exposer_stderr: String,
}

/// A generated node project ready to compile and spawn: its directory and
/// its saved runtime config.
pub(crate) struct NodeProject {
    /// Keeps the project directory on disk while the node runs.
    _temp_dir: TempDir,
    pub dir: std::path::PathBuf,
    /// Path of the saved runtime config, the value the node reads from
    /// `RUNTIME_CONFIG_VAR_NAME`.
    pub runtime_config: String,
}

impl NodeProject {
    /// `dir` is the project directory inside `temp_dir`, and `runtime_config`
    /// the path [`save_runtime_config`] returned.
    pub(crate) fn new(temp_dir: TempDir, dir: std::path::PathBuf, runtime_config: String) -> Self {
        Self {
            _temp_dir: temp_dir,
            dir,
            runtime_config,
        }
    }
}

/// Asserts that the process behind `output` exited with success and returns
/// its stdout and stderr as text for the caller's content checks. `label`
/// names the process in the failure message.
pub(crate) fn assert_exited_successfully(
    label: &str,
    output: &std::process::Output,
) -> (String, String) {
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "{label} failed with status: {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout,
        stderr
    );
    (stdout, stderr)
}

pub(crate) fn wait_for_child(
    child: &mut std::process::Child,
    timeout: Option<Duration>,
    dir: &Path,
) -> std::process::Output {
    let start = Instant::now();
    loop {
        if let Some(limit) = timeout
            && start.elapsed() > limit
        {
            let _ = child.kill();
            let _ = child.wait();
            let mut stdout = Vec::new();
            if let Some(mut out) = child.stdout.take() {
                let _ = out.read_to_end(&mut stdout);
            }
            let mut stderr = Vec::new();
            if let Some(mut err) = child.stderr.take() {
                let _ = err.read_to_end(&mut stderr);
            }
            panic!(
                "process timed out after {:?} for project at {}\nstdout:\n{}\nstderr:\n{}",
                limit,
                dir.display(),
                String::from_utf8_lossy(&stdout),
                String::from_utf8_lossy(&stderr),
            );
        }

        if let Some(status) = child
            .try_wait()
            .expect("failed to poll process status for generated project")
        {
            let mut stdout = Vec::new();
            if let Some(mut out) = child.stdout.take() {
                out.read_to_end(&mut stdout)
                    .expect("failed to capture cargo stdout");
            }
            let mut stderr = Vec::new();
            if let Some(mut err) = child.stderr.take() {
                err.read_to_end(&mut stderr)
                    .expect("failed to capture cargo stderr");
            }
            return std::process::Output {
                status,
                stdout,
                stderr,
            };
        }

        thread::sleep(Duration::from_millis(50));
    }
}

/// Returns a stable, shared target directory for test compilations so that sccache can
/// reuse the same dir across runs.
///
/// Rooted at [`config_test_support::test_data_root`] (the disk-backed test root),
/// NOT `PeppyDirs::default()`: in dev the latter is the data root of the dev
/// daemon, which peppy clears at each boot, so the compiled dependencies would
/// not be reused across boots.
fn stable_test_target_dir() -> std::path::PathBuf {
    config_test_support::test_data_root().join("cache/rust/test-targets")
}

/// Runs `cargo build` on the generated crate in `dir`, in the shared test
/// target directory.
fn cargo_build(dir: &Path) -> std::process::Output {
    let target_dir = stable_test_target_dir();
    fs::create_dir_all(&target_dir).expect("failed to create stable test target directory");

    // Give this node's generated `peppygen` crate a per-test-unique package name
    // before building. The generator names every node's library `peppygen`, so in
    // the shared target dir cargo treats them as one interchangeable
    // `peppygen v0.1.0` unit and may link a *different* test's cached rlib into
    // this `user_node`: e.g. a pinned consumer silently getting another test's
    // unpinned `fire_goal`, which then discovers instead of pinning. A unique
    // name forces cargo to compile (and link) the peppygen this test just
    // generated. Mirrors the unique `user_node` wrapper name; the heavy shared
    // dependencies (peppylib, honez, …) are still reused across builds.
    rename_peppygen_package(dir);
    config_test_support::seed_workspace_lockfile(Path::new(env!("CARGO_MANIFEST_DIR")), dir);

    Command::new("cargo")
        .arg("build")
        .env("CARGO_NET_OFFLINE", "true")
        .env("CARGO_TARGET_DIR", &target_dir)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect("failed to invoke cargo build on generated crate")
}

/// Builds the generated crate in `dir`, which must fail to compile, and
/// returns what the compiler wrote to stderr.
pub(crate) fn compile_project_expecting_failure(dir: impl AsRef<Path>) -> String {
    let cargo_output = cargo_build(dir.as_ref());
    let stderr = String::from_utf8_lossy_owned(cargo_output.stderr);
    assert!(
        !cargo_output.status.success(),
        "cargo build succeeded for a crate that must not compile\nstderr:\n{stderr}"
    );
    stderr
}

pub(crate) fn compile_project(dir: impl AsRef<Path>) {
    let dir = dir.as_ref();
    let target_dir = stable_test_target_dir();
    let cargo_output = cargo_build(dir);
    assert!(
        cargo_output.status.success(),
        "cargo build failed for generated crate with status: {:?}\nstdout:\n{}\nstderr:\n{}",
        cargo_output.status.code(),
        String::from_utf8_lossy(&cargo_output.stdout),
        String::from_utf8_lossy(&cargo_output.stderr)
    );

    // The shared target dir gives dependency reuse, and each test wrapper
    // has a unique package + binary name. That gives Cargo disjoint
    // fingerprints and output artifact paths while preserving the fixed local
    // launch path that `spawn_cargo_run` expects.
    let shared_binary = target_dir
        .join("debug")
        .join(executable_filename(&test_wrapper_crate_name(dir)));
    assert!(
        shared_binary.exists(),
        "cargo build succeeded but expected binary was not found at {}",
        shared_binary.display()
    );
    let local_bin_dir = dir.join("target").join("debug");
    fs::create_dir_all(&local_bin_dir).expect("failed to create local target/debug dir");
    fs::copy(
        &shared_binary,
        local_bin_dir.join(executable_filename(USER_NODE_LAUNCH_BIN)),
    )
    .expect("failed to copy compiled binary to local target dir");
}

pub(crate) fn insert_dependency_line(contents: &str, dependency_line: &str) -> String {
    let header = "[dependencies]";
    if let Some(section_start) = contents.find(header) {
        let after_header = contents[section_start..]
            .find('\n')
            .map_or(contents.len(), |offset| section_start + offset + 1);
        let insert_pos = contents[after_header..]
            .find("\n[")
            .map_or(contents.len(), |offset| after_header + offset);

        let mut updated = contents.to_string();
        if insert_pos > 0 && !updated[..insert_pos].ends_with('\n') {
            updated.insert(insert_pos, '\n');
        }
        updated.insert_str(insert_pos, dependency_line);
        updated
    } else {
        let mut updated = contents.to_string();
        if !updated.ends_with('\n') {
            updated.push('\n');
        }
        updated.push_str("[dependencies]\n");
        updated.push_str(dependency_line);
        updated
    }
}

pub(crate) fn run_generate_peppygen_lib_test(
    language: PeppygenLanguage,
    json_config_content: &str,
) -> (TempDir, std::path::PathBuf) {
    let temp_dir = TempDir::new_in(config_test_support::test_tmp_root())
        .expect("failed to create temp directory");
    let node_dir = temp_dir.path();

    // Write the peppy.json5 config
    let config_path = node_dir.join(NODE_CONFIG_FILE);
    fs::write(&config_path, json_config_content).expect("failed to write peppy.json5");

    // Generate the library
    generate_test_peppygen_lib(language, node_dir, Vec::new()).expect("failed to generate library");

    // Verify the generated library structure exists
    let peppygen_dir = node_dir.join(PEPPYGEN_OUTPUT_PATH);
    assert!(
        peppygen_dir.exists(),
        "peppygen directory should exist at {}",
        peppygen_dir.display()
    );

    // Check that the fingerprint was created
    let config_path = node_dir.join(NODE_CONFIG_FILE);
    let fingerprint =
        config::fingerprint::read_codegen_fingerprint(&config_path, PEPPYGEN_OUTPUT_PATH)
            .expect("fingerprint file should exist in peppygen directory");
    assert!(!fingerprint.is_empty(), "fingerprint should not be empty");

    // Check that the git.hash was created
    let git_hash_path = node_dir
        .join(daemon_config::consts::PEPPY_OUTPUT_DIR)
        .join("git.hash");
    let git_hash_content =
        fs::read_to_string(&git_hash_path).expect("git.hash file should exist in .peppy directory");
    assert_eq!(
        git_hash_content, "test-hash",
        "git.hash should contain the expected hash value"
    );

    (temp_dir, peppygen_dir)
}

/// Context for waiting on service reachability in tests. The harness
/// always knows the generated project's core node (`target_core_node`),
/// so reachability probes for a known instance carry the full
/// `(core_node, instance_id)` wire address.
pub(crate) struct WaitContext<'a> {
    pub messenger: &'a MessengerHandle,
    pub bound_core_node: &'a str,
    pub caller_instance_id: &'a str,
    pub target_core_node: &'a str,
}

/// The wait context of the communication tests: the harness speaks from
/// [`TEST_CORE_NODE`] as [`SHUTDOWN_SENDER_INSTANCE_ID`], and every node
/// instance it waits for runs on [`TEST_CORE_NODE`].
pub(crate) fn test_wait_context(messenger: &MessengerHandle) -> WaitContext<'_> {
    WaitContext {
        messenger,
        bound_core_node: TEST_CORE_NODE,
        caller_instance_id: SHUTDOWN_SENDER_INSTANCE_ID,
        target_core_node: TEST_CORE_NODE,
    }
}

/// Default deadline for the wait-family helpers. Long enough for slow CI
/// (honez discovery + queryable propagation can take a couple of seconds
/// on a cold session); short enough that a true hang (e.g. a probed
/// endpoint that will never come up) fails loudly with a clear panic
/// instead of stalling the whole test binary. Each helper accepts an
/// explicit `timeout` so call sites can opt into something larger or
/// smaller; pass [`DEFAULT_WAIT_TIMEOUT`] when no value is meaningful.
pub(crate) const DEFAULT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) async fn wait_for_service_reachable_or_exit(
    ctx: &WaitContext<'_>,
    to_node_name: &str,
    to_service_name: &str,
    target_instance_id: Option<&str>,
    child: &mut std::process::Child,
    dir: &Path,
    timeout: Duration,
) {
    let start = Instant::now();
    loop {
        assert!(
            start.elapsed() <= timeout,
            "timed out after {:?} waiting for service `{}` (node={}, instance={:?}) to become reachable for project at {}",
            timeout,
            to_service_name,
            to_node_name,
            target_instance_id,
            dir.display(),
        );

        if let Some(status) = child
            .try_wait()
            .expect("failed to poll process status for generated project")
        {
            let output = wait_for_child(child, None, dir);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            panic!(
                "process exited before `{}` became reachable (status: {:?}) for project at {}\nstdout:\n{}\nstderr:\n{}",
                to_service_name,
                status.code(),
                dir.display(),
                stdout,
                stderr
            );
        }

        let target = target_instance_id.map(|inst| ProducerRef::new(ctx.target_core_node, inst));
        let reachable = ServiceMessenger::is_reachable(
            ctx.messenger,
            ctx.bound_core_node,
            ctx.caller_instance_id,
            test_node_target(to_node_name),
            to_service_name,
            target
                .as_ref()
                .map_or(ServiceTarget::Any, ServiceTarget::Producer),
        )
        .await
        .unwrap_or_else(|err| {
            panic!(
                "failed to check reachability for service `{}` (node={}, instance={:?}) for project at {}: {}",
                to_service_name,
                to_node_name,
                target_instance_id,
                dir.display(),
                err
            )
        });

        if reachable {
            return;
        }

        sleep(Duration::from_millis(50)).await;
    }
}

pub(crate) async fn wait_for_action_service_reachable_or_exit(
    ctx: &WaitContext<'_>,
    to_node_name: &str,
    to_action_name: &str,
    producer: Option<&str>,
    child: &mut std::process::Child,
    dir: &Path,
    timeout: Duration,
) {
    wait_for_action_reachable_via_target_or_exit(
        ctx,
        test_node_target(to_node_name),
        to_action_name,
        producer,
        child,
        dir,
        timeout,
    )
    .await;
}

/// Target-shaped core of [`wait_for_action_service_reachable_or_exit`]: a
/// contract-exposed action is addressed by a contract [`SenderTarget`], so
/// the contract-slot communication tests probe with the same target shape
/// their generated consumers fire at.
pub(crate) async fn wait_for_action_reachable_via_target_or_exit(
    ctx: &WaitContext<'_>,
    to_target: SenderTarget,
    to_action_name: &str,
    producer: Option<&str>,
    child: &mut std::process::Child,
    dir: &Path,
    timeout: Duration,
) {
    let start = Instant::now();
    loop {
        assert!(
            start.elapsed() <= timeout,
            "timed out after {:?} waiting for action `{}` (target={:?}, producer={:?}) to become reachable for project at {}",
            timeout,
            to_action_name,
            to_target,
            producer,
            dir.display(),
        );

        if let Some(status) = child
            .try_wait()
            .expect("failed to poll process status for generated project")
        {
            let output = wait_for_child(child, None, dir);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            panic!(
                "process exited before action `{}` became reachable (status: {:?}) for project at {}\nstdout:\n{}\nstderr:\n{}",
                to_action_name,
                status.code(),
                dir.display(),
                stdout,
                stderr
            );
        }

        let target = producer.map(|producer| test_producer(ctx.target_core_node, producer));
        let reachable = ActionMessenger::is_reachable(
            ctx.messenger,
            ctx.bound_core_node,
            ctx.caller_instance_id,
            to_target.clone(),
            to_action_name,
            target.as_ref(),
        )
        .await
        .unwrap_or_else(|err| {
            panic!(
                "failed to check reachability for action `{}` (target={:?}, producer={:?}) for project at {}: {}",
                to_action_name,
                to_target,
                producer,
                dir.display(),
                err
            )
        });

        if reachable {
            break;
        }

        sleep(Duration::from_millis(50)).await;
    }
}

pub(crate) async fn wait_for_health_service_reachable_or_exit(
    ctx: &WaitContext<'_>,
    to_node_name: &str,
    target_instance_id: &str,
    child: &mut std::process::Child,
    dir: &Path,
    timeout: Duration,
) {
    wait_for_service_reachable_or_exit(
        ctx,
        to_node_name,
        NODE_HEALTH_SERVICE,
        Some(target_instance_id),
        child,
        dir,
        timeout,
    )
    .await;
}

pub(crate) async fn send_shutdown(
    messenger: &MessengerHandle,
    bound_core_node: &str,
    sender_instance_id: &str,
    to_node_name: &str,
    target_core_node: &str,
    target_instance_id: &str,
    timeout: Duration,
) {
    poll_shutdown(
        messenger,
        bound_core_node,
        sender_instance_id,
        to_node_name,
        target_core_node,
        target_instance_id,
        timeout,
    )
    .await
    .unwrap_or_else(|err| {
        panic!(
            "failed to send shutdown to node={to_node_name} instance={target_instance_id} (project core node={bound_core_node}): {err}"
        )
    });
}

/// Shuts down the `instance_id` instance of `node_name` on [`TEST_CORE_NODE`]
/// with the harness identity of [`test_wait_context`]. Panics when the
/// request does not reach the instance within 5 seconds.
pub(crate) async fn shut_down_test_node(
    messenger: &MessengerHandle,
    node_name: &str,
    instance_id: &str,
) {
    send_shutdown(
        messenger,
        TEST_CORE_NODE,
        SHUTDOWN_SENDER_INSTANCE_ID,
        node_name,
        TEST_CORE_NODE,
        instance_id,
        Duration::from_secs(5),
    )
    .await;
}

/// Like `send_shutdown` but doesn't panic if the service is unreachable
/// (e.g., the process has already exited).
pub(crate) async fn try_send_shutdown(
    messenger: &MessengerHandle,
    bound_core_node: &str,
    sender_instance_id: &str,
    to_node_name: &str,
    target_core_node: &str,
    target_instance_id: &str,
    timeout: Duration,
) {
    let _ = poll_shutdown(
        messenger,
        bound_core_node,
        sender_instance_id,
        to_node_name,
        target_core_node,
        target_instance_id,
        timeout,
    )
    .await;
}

/// Polls the shutdown service of one instance of `to_node_name`, the request
/// both `send_shutdown` and `try_send_shutdown` send.
async fn poll_shutdown(
    messenger: &MessengerHandle,
    bound_core_node: &str,
    sender_instance_id: &str,
    to_node_name: &str,
    target_core_node: &str,
    target_instance_id: &str,
    timeout: Duration,
) -> peppylib::PeppyResult<peppylib::Message> {
    let payload = peppylib::types::Payload::from_static(b"shutdown");
    ServiceMessenger::poll(
        messenger,
        bound_core_node,
        sender_instance_id,
        test_node_target(to_node_name),
        SHUTDOWN_SERVICE,
        ServiceTarget::Producer(&ProducerRef::new(target_core_node, target_instance_id)),
        payload,
        timeout,
    )
    .await
}

// ---------------------------------------------------------------------------
// Python-specific helpers
// ---------------------------------------------------------------------------

pub(crate) const STUB_PYTHON_NODE_CONFIG: &str = r#"{
  peppy_schema: "node/v1",
  manifest: { name: "generated_node",
    tag: "v1", description: ["A test node."] },
  execution: { language: "python",
    run_cmd: ["uv", "run", "python", "main.py"]
  }
}
"#;

/// The `execution` block body of every Python consumer stub.
pub(crate) const PYTHON_STUB_EXECUTION: &str = r#"language: "python",
    run_cmd: ["uv", "run", "python", "main.py"]"#;

/// Python-toolchain variant of [`consumer_stub_node_config`].
pub(crate) fn python_consumer_stub_node_config(
    dep_name: &str,
    dep_tag: &str,
    link_id: &str,
) -> String {
    consumer_stub_node_config_with_execution(
        "nodes",
        dep_name,
        dep_tag,
        link_id,
        None,
        PYTHON_STUB_EXECUTION,
    )
}

/// Initialises a Python user-node project at `to_dir`.
///
/// Creates a minimal `pyproject.toml` that depends on the generated `peppygen`
/// and `peppylib` packages (located at [`PEPPYGEN_OUTPUT_PATH`] and
/// [`PEPPYLIB_OUTPUT_PATH`] relative to the project root).
pub(crate) fn init_python_user_node(to_dir: impl AsRef<Path>) {
    let project_dir = to_dir.as_ref();
    fs::create_dir_all(project_dir).expect("failed to create Python user node directory");

    let pyproject = format!(
        r#"[project]
name = "user_node"
version = "0.1.0"
requires-python = ">={PYTHON_MIN_VERSION},<{PYTHON_MAX_VERSION}"
dependencies = ["peppygen", "peppylib"]

[tool.uv.sources]
peppygen = {{ path = "{PEPPYGEN_OUTPUT_PATH}" }}
peppylib = {{ path = "{PEPPYLIB_OUTPUT_PATH}" }}
"#
    );
    fs::write(project_dir.join("pyproject.toml"), pyproject)
        .expect("failed to write Python user node pyproject.toml");
}

/// Holds every other Python test until the first `uv sync` of the process has
/// filled the shared uv cache. See [`init_python_project_venv`].
static UV_CACHE_FILLED: OnceLock<()> = OnceLock::new();

/// Runs `uv <args>` in `dir` and returns its output.
pub(crate) fn run_uv(dir: impl AsRef<Path>, args: &[&str]) -> std::process::Output {
    Command::new("uv")
        .args(args)
        .current_dir(dir.as_ref())
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|err| panic!("failed to invoke `uv {}`: {err}", args.join(" ")))
}

/// Resolves and installs dependencies for the Python project via `uv sync`.
///
/// The first call in the process runs its sync alone and every other caller
/// blocks behind it, because only that first sync writes the shared entries of
/// the uv cache (`target/uv-cache`, pointed there by the workspace
/// `.cargo/config.toml`).
///
/// Two syncs that materialise the same distribution at the same moment race:
/// uv unpacks the wheel into a temp directory and renames it onto the archive
/// id recorded in that distribution's cache pointer, so the loser dies with
/// "Failed to read from the distribution cache ... Directory not empty".
/// Every Python test project here is written by [`init_python_user_node`] with
/// the same two path dependencies, so one completed sync leaves their whole
/// third-party closure in the cache and every later sync only reads it. The
/// per-test `peppygen` and `peppylib` builds cannot collide in their turn: uv
/// keys built wheels by source path (`sdists-v9/path/<hash>`) and gives each a
/// freshly generated archive id, and every test builds them under its own
/// temporary directory.
///
/// The gate is per process, which is the whole race: cargo runs test binaries
/// one at a time, so the parallel syncs all come from this binary's threads.
pub(crate) fn init_python_project_venv(dir: impl AsRef<Path>) {
    let dir = dir.as_ref();
    let mut filled_the_cache = false;

    UV_CACHE_FILLED.get_or_init(|| {
        sync_python_project(dir);
        filled_the_cache = true;
    });

    if !filled_the_cache {
        sync_python_project(dir);
    }
}

/// The `uv sync` itself, shared by the cache-filling first call and every
/// parallel call after it.
fn sync_python_project(dir: &Path) {
    let output = run_uv(dir, &["sync"]);
    assert!(
        output.status.success(),
        "uv sync failed for Python project with status: {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Installs the generated packages of the Python project at `project_dir`
/// into its venv and runs `script` with the venv's interpreter, failing with
/// both output streams when the script fails. `what` names the check in that
/// failure.
pub(crate) fn run_python_check(project_dir: &Path, script: &str, what: &str) {
    init_python_user_node(project_dir);
    init_python_project_venv(project_dir);
    let output = Command::new(project_dir.join(".venv/bin/python"))
        .args(["-c", script])
        .current_dir(project_dir)
        .output()
        .expect("failed to run venv python");
    assert!(
        output.status.success(),
        "{what} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Spawns `uv run python main.py` inside the given project directory.
pub(crate) fn spawn_python_run(dir: &Path, env_vars: &[(&str, &str)]) -> std::process::Child {
    let mut command = Command::new("uv");
    command
        .args(["run", "python", "main.py"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .current_dir(dir);

    for &(key, value) in env_vars {
        command.env(key, value);
    }

    command.spawn().expect("failed to spawn uv run python")
}

// ---------------------------------------------------------------------------
// Interface/config fixtures shared verbatim by the Rust and Python twin test
// suites. Only constants whose values are byte-identical across the pair
// live here; per-language fixtures stay inline in their test file.
// ---------------------------------------------------------------------------

/// A contract member that keeps its joint vectors generic: the length is the
/// implementing arm's to pin. Shared by the Rust and Python `refine`
/// wire-compatibility capstones, which are twins of each other: one member,
/// so the two cannot drift apart and quietly stop testing the same thing.
pub(crate) const JOINTS_CONTRACT_NAME: &str = "limb_motion";

pub(crate) const JOINTS_CONTRACT_ACTION: &str = r#"
{
  name: "move_arm_joints",
  description: "A test member.",
  goal_service: {
    request_message_format: {
      arm_id: "u16",
      joint_positions: { $type: "array", $items: "f64" }
    },
    response_message_format: {
      accepted: "bool"
    }
  },
  result_service: {
    response_message_format: {
      success: "bool",
      final_joint_positions: { $type: "array", $items: "f64" }
    }
  }
}
"#;

/// The three-joint implementer's `refine` block for that member.
pub(crate) const JOINTS_REFINEMENT: &str = r"
{
  goal_service: { request_message_format: { joint_positions: { $length: 3 } } },
  result_service: { response_message_format: { final_joint_positions: { $length: 3 } } }
}
";

pub(crate) const EXPOSED_ACTION_EXAMPLE: &str = r#"
{
  name: "move_arm",
  description: "A test member.",
  goal_service: {
    request_message_format: {
      arm_id: "u16",
      desired_position: {
        $type: "array",
        $items: "i32",
        $length: 3
      }
    },
    response_message_format: {
      accepted: "bool"
    }
  },
  feedback_topic: {
    qos_profile: "sensor_data",
    message_format: {
      new_position: {
        $type: "array",
        $items: "i32",
        $length: 3
      }
    }
  },
  result_service: {
    response_message_format: {
      success: "bool",
      error_msg: {
        $type: "string",
        $optional: true
      },
      final_position: {
        $type: "array",
        $items: "i32",
        $length: 3
      }
    }
  }
}
"#;

pub(crate) const CONSUMED_ACTION_FEEDBACK_FORMAT: &str = r#"
{
  new_position: {
    $type: "array",
    $items: "i32",
    $length: 3
  }
}
"#;

pub(crate) const CONSUMED_ACTION_RESULT_FORMAT: &str = r#"
{
  success: "bool",
  error_msg: {
    $type: "string",
    $optional: true
  },
  final_position: {
    $type: "array",
    $items: "i32",
    $length: 3
  }
}
"#;

pub(crate) const CONSUMED_ACTION_GOAL_FORMAT: &str = r#"
{
  arm_id: "u16",
  desired_position: {
    $type: "array",
    $items: "i32",
    $length: 3
  }
}
"#;

pub(crate) const CONSUMED_ACTION_GOAL_RESPONSE_FORMAT: &str = r#"
{
  accepted: "bool"
}
"#;

/// The consumer side of the `move_arm` action of [`EXPOSED_ACTION_EXAMPLE`]:
/// its goal request, goal response, feedback and result formats.
pub(crate) fn consumed_move_arm_action_messages() -> generator::ConsumedActionMessage {
    generator::ConsumedActionMessage {
        goal_request: Some(json5::from_str(CONSUMED_ACTION_GOAL_FORMAT).unwrap()),
        goal_response: Some(json5::from_str(CONSUMED_ACTION_GOAL_RESPONSE_FORMAT).unwrap()),
        feedback: Some(json5::from_str(CONSUMED_ACTION_FEEDBACK_FORMAT).unwrap()),
        result_response: Some(json5::from_str(CONSUMED_ACTION_RESULT_FORMAT).unwrap()),
    }
}

pub(crate) const TOPIC_DEDUP_SHARED_FORMAT: &str = r#"{
  positions: { $type: "array", $items: "f64", $length: 3 },
  velocities: { $type: "array", $items: "f64", $length: 3 },
  timestamp: "time"
}"#;

pub(crate) const EXPOSED_SERVICE_EXAMPLE: &str = r#"
{
  name: "enable_camera",
  description: "A test member.",
  request_message_format: {
    enable: "bool"
  },
  response_message_format: {
    enabled: "bool",
    error_msg: {
      $type: "string",
      $optional: true
    },
  }
}
"#;

pub(crate) const CONSUMED_SERVICE_RESPONSE_FORMAT_EXAMPLE: &str = r#"
{
    enabled: "bool",
    error_msg: {
      $type: "string",
      $optional: true
    },
}
"#;

pub(crate) const EXPOSED_SERVICE_NO_REQUEST_EXAMPLE: &str = r#"
{
  name: "get_system_status",
  description: "A test member.",
  response_message_format: {
    healthy: "bool"
  }
}
"#;

pub(crate) const CONSUMED_SERVICE_NO_REQUEST_EXAMPLE: &str = r#"
{
  link_id: "uvc_camera",
  name: "get_system_status",
}
"#;

/// The consumer side of `enable_camera` of [`EXPOSED_SERVICE_EXAMPLE`],
/// consumed through the `uvc_camera` slot.
pub(crate) const CONSUMED_SERVICE_EXAMPLE: &str = r#"
{
  link_id: "uvc_camera",
  name: "enable_camera",
}
"#;

pub(crate) const CONSUMED_SERVICE_REQUEST_FORMAT_EXAMPLE: &str = r#"
{
  enable: "bool"
}
"#;

pub(crate) const CONSUMED_SERVICE_NO_REQUEST_RESPONSE_FORMAT_EXAMPLE: &str = r#"
{
  healthy: "bool"
}
"#;

/// The optional-scalar fixture of the codec: an optional scalar of each
/// type at the root, and optional scalars in a nested object, in the object
/// items of an array, in an optional object, and in the object items of an
/// array that an optional object holds.
pub(crate) const OPTIONAL_SCALARS_FORMAT: &str =
    include_str!("../../../peppy-shared/peppy-codec/tests/fixtures/optional_scalars.json5");

/// The values of [`OPTIONAL_SCALARS_FORMAT`] in canonical JSON: every
/// optional scalar present, present at zero, and absent.
pub(crate) const OPTIONAL_SCALARS_VALUES: [&str; 3] = [
    include_str!("../../../peppy-shared/peppy-codec/tests/fixtures/optional_scalars.present.json"),
    include_str!("../../../peppy-shared/peppy-codec/tests/fixtures/optional_scalars.zero.json"),
    include_str!("../../../peppy-shared/peppy-codec/tests/fixtures/optional_scalars.absent.json"),
];

/// The instance ids of the consumer and the exposer of the single-exposer
/// service tests.
pub(crate) const SOLE_CONSUMER_INSTANCE_ID: &str = "the_consumer";
pub(crate) const SOLE_EXPOSER_INSTANCE_ID: &str = "the_exposer";

/// One consumed service and the exposed service that answers it, as the
/// consumer and the exposers of a service communication test declare them.
pub(crate) struct ServicePair {
    pub consumed: config::node::ConsumedService,
    pub request_format: MessageFormat,
    pub response_format: MessageFormat,
    pub exposed: config::node::NativeExposedService,
}

impl ServicePair {
    /// `enable_camera` of [`EXPOSED_SERVICE_EXAMPLE`], consumed through the
    /// `uvc_camera` slot.
    pub(crate) fn enable_camera() -> Self {
        Self {
            consumed: json5::from_str(CONSUMED_SERVICE_EXAMPLE).unwrap(),
            request_format: json5::from_str(CONSUMED_SERVICE_REQUEST_FORMAT_EXAMPLE).unwrap(),
            response_format: json5::from_str(CONSUMED_SERVICE_RESPONSE_FORMAT_EXAMPLE).unwrap(),
            exposed: json5::from_str(EXPOSED_SERVICE_EXAMPLE).unwrap(),
        }
    }

    /// `echo_optional_scalars`, whose request and response are both the
    /// optional-scalar fixture of the codec, consumed through the
    /// `uvc_camera` slot.
    pub(crate) fn echo_optional_scalars() -> Self {
        let format: MessageFormat = json5::from_str(OPTIONAL_SCALARS_FORMAT).unwrap();
        let mut exposed: config::node::NativeExposedService =
            json5::from_str(EXPOSED_SERVICE_EXAMPLE).unwrap();
        exposed.name = "echo_optional_scalars".to_string();
        exposed.request_message_format = Some(format.clone());
        exposed.response_message_format = Some(format.clone());
        let mut consumed: config::node::ConsumedService =
            json5::from_str(CONSUMED_SERVICE_EXAMPLE).unwrap();
        consumed.name = "echo_optional_scalars".to_string();
        Self {
            consumed,
            request_format: format.clone(),
            response_format: format,
            exposed,
        }
    }

    /// `get_system_status` of [`EXPOSED_SERVICE_NO_REQUEST_EXAMPLE`], which
    /// declares no request, consumed through the `uvc_camera` slot.
    pub(crate) fn get_system_status() -> Self {
        Self {
            consumed: json5::from_str(CONSUMED_SERVICE_NO_REQUEST_EXAMPLE).unwrap(),
            request_format: empty_message_format(),
            response_format: json5::from_str(CONSUMED_SERVICE_NO_REQUEST_RESPONSE_FORMAT_EXAMPLE)
                .unwrap(),
            exposed: json5::from_str(EXPOSED_SERVICE_NO_REQUEST_EXAMPLE).unwrap(),
        }
    }
}

pub(crate) const EMITTED_TOPIC_EXAMPLE: &str = r#"
{
  name: "video_stream",
  description: "A test member.",
  qos_profile: "sensor_data",
  message_format: {
    header: {
    $type: "object",
    stamp: "time",
    frame_id: "u32"
  },
  encoding: "string",
    width: "u32",
    height: "u32",
    frame: {
      $type: "array",
      $items: "u8"
    },
    tags: {
      $type: "array",
      $items: "string"
    }
  }
}
"#;

pub(crate) const SUBSCRIBED_TOPIC_FORMAT_EXAMPLE: &str = r#"
{
  header: {
    $type: "object",
    stamp: "time",
    frame_id: "u32"
  },
  encoding: "string",
  width: "u32",
  height: "u32",
  frame: {
    $type: "array",
    $items: "u8"
  },
  tags: {
    $type: "array",
    $items: "string"
  }
}
"#;

/// How the emitter of a two-node topic test publishes, and when its receiver
/// starts.
#[derive(Clone, Copy)]
pub(crate) enum TopicScenario {
    /// A live-only topic published at a rate, with both nodes started together.
    LiveStream,
    /// A retaining topic published once during the emitter's setup, with the
    /// receiver started once the emitter is healthy.
    RetainingThenLateJoin,
}

impl TopicScenario {
    pub(crate) fn retention(self) -> config::node::TopicRetention {
        match self {
            Self::LiveStream => config::node::TopicRetention::LiveOnly,
            Self::RetainingThenLateJoin => {
                config::node::TopicRetention::latest(1).expect("1 is in range")
            }
        }
    }
}
