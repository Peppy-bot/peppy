macro_rules! assert_rendered {
    ($cond:expr, $rendered:expr, $($arg:tt)+) => {
        if !$cond {
            eprintln!("rendered output:\n{}", $rendered);
            panic!($($arg)+);
        }
    };
}

use config::consts::{NODE_CONFIG_FILE, PEPPYGEN_OUTPUT_PATH};
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tempfile::TempDir;

use super::types::{DependencyContext, InterfaceArtifact};
use config::node::{Cardinality, MessageFormat};

/// A consumed service whose producer declares no request (or response) format
/// reaches the generator as an empty `MessageFormat`: the daemon defaults the
/// absent side rather than passing an `Option`. A parsed format is never
/// empty, so the empty case is built the way the daemon builds it.
pub(super) fn empty_message_format() -> MessageFormat {
    MessageFormat::default()
}

/// A node dependency slot at the manifest's default `one` cardinality,
/// for tests where cardinality is irrelevant to what is being verified.
/// Cardinality-specific tests spell out [`DependencyContext::native`]
/// with an explicit fourth argument instead.
pub(super) fn native_dep(node_name: &str, node_tag: &str, link_id: &str) -> DependencyContext {
    DependencyContext::native(node_name, node_tag, link_id, Cardinality::One)
}

/// Contract twin of [`native_dep`]: a `depends_on.contracts` slot at the
/// default `one` cardinality, whose contract declares no failure kinds.
pub(super) fn contract_dep(
    contract_name: &str,
    contract_tag: &str,
    link_id: &str,
) -> DependencyContext {
    DependencyContext::contract(
        contract_name,
        contract_tag,
        link_id,
        Cardinality::One,
        Default::default(),
    )
}

pub(super) const STUB_NODE_CONFIG: &str = r#"{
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

pub(super) fn prepare_directories(temp_dir: &TempDir) -> (PathBuf, PathBuf, PathBuf) {
    let user_node = temp_dir.path().join("user_node");
    let output_dir = user_node.join(PEPPYGEN_OUTPUT_PATH);
    let peppy_node_config = user_node.join(NODE_CONFIG_FILE);
    fs::create_dir_all(&output_dir).unwrap();
    fs::create_dir_all(&user_node).unwrap();
    fs::write(&peppy_node_config, STUB_NODE_CONFIG).unwrap();
    (output_dir, user_node, peppy_node_config)
}

pub(super) fn init_test_env<G: Default>(temp_dir: &TempDir) -> (G, PathBuf, PathBuf, PathBuf) {
    let (output_dir, user_node, peppy_node_config_path) = prepare_directories(temp_dir);
    (G::default(), output_dir, user_node, peppy_node_config_path)
}

pub(super) fn copy_config_to_output(user_node: &Path, output_dir: &Path) -> PathBuf {
    let source = user_node.join(NODE_CONFIG_FILE);
    let destination = output_dir.join(NODE_CONFIG_FILE);
    fs::copy(&source, &destination).unwrap();
    destination
}

/// Converts artifacts into a vector of generated code strings.
pub(super) fn render_artifacts(artifacts: Vec<InterfaceArtifact>) -> Vec<String> {
    artifacts
        .into_iter()
        .map(|artifact| artifact.code_output)
        .collect()
}

pub(super) use config_test_support::assert_contains_all;

/// Returns a stable, shared target directory for test compilations so that
/// dependencies are compiled once and reused across all clippy/build tests.
///
/// Rooted at [`config_test_support::test_data_root`] (the disk-backed test root),
/// NOT `PeppyDirs::default()`: in dev the latter is the data root of the dev
/// daemon, which peppy clears at each boot, so the compiled dependencies would
/// not be reused across boots.
fn stable_test_target_dir() -> PathBuf {
    config_test_support::test_data_root().join("cache/rust/test-targets")
}

/// Stable per-crate-dir hash used to derive a unique package name. Canonicalizes
/// so the same directory always hashes identically regardless of how the path was
/// spelled.
///
/// Deliberately duplicates `crate_identity_hash` in the integration-test helpers
/// (`tests/helpers.rs`): that module is a separate compilation unit and this one is
/// `#[cfg(test)]`-gated in the lib `src`, so they cannot share a private item
/// without leaking test-only scaffolding into the non-test API.
fn crate_identity_hash(crate_dir: &Path) -> u64 {
    let stable_identity = crate_dir
        .canonicalize()
        .unwrap_or_else(|_| crate_dir.to_path_buf());
    let mut hasher = DefaultHasher::new();
    stable_identity.hash(&mut hasher);
    hasher.finish()
}

/// Rewrites the generated `peppygen` crate's `Cargo.toml` `package.name` to a
/// per-test-unique value before it is built.
///
/// The generator names every node's library `peppygen` (`peppygen v0.1.0`). These
/// checks build that crate directly into the shared test target dir, so without a
/// unique name cargo treats two structurally different `peppygen v0.1.0` crates as
/// one interchangeable unit and may reuse (or clobber) a single cached rlib. A
/// generated-code regression in one test could then be masked by another test's
/// already-fresh artifact, defeating the point of these compile/clippy checks. A
/// unique name per crate dir keeps each test's peppygen a distinct cargo unit; the
/// heavy shared deps (peppylib, tokio, capnp, ...) keep their names and are still
/// reused across builds.
///
/// The crate is built standalone here (nothing consumes it by name), so unlike the
/// wrapper-consumed case in `tests/helpers.rs` no `package = "..."` consumer alias
/// is needed. Idempotent; a no-op if the peppygen `Cargo.toml` is absent.
fn rename_peppygen_package(peppygen_dir: &Path) {
    let unique = format!("peppygen_{:016x}", crate_identity_hash(peppygen_dir));
    let peppygen_cargo = peppygen_dir.join("Cargo.toml");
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

/// Runs `cargo clippy` on a generated crate.
///
/// Lints with every feature enabled, so the `testing`-gated `mock` and
/// `fixtures` modules every node compiles into its test builds face the same
/// `-D warnings` gate as the production surface.
pub(super) fn run_clippy(output_dir: &Path) {
    run_cargo_on_generated_crate(
        output_dir,
        "clippy",
        &[
            "--all-targets",
            "--all-features",
            "--color",
            "always",
            "--",
            "-D",
            "warnings",
        ],
    );
}

/// Runs `cargo build` on a generated crate.
pub(super) fn run_cargo_build(output_dir: &Path) {
    run_cargo_on_generated_crate(output_dir, "build", &[]);
}

/// Runs `cargo <subcommand> <extra_args>` in a generated crate and asserts
/// that it succeeds.
///
/// Uses a shared target directory so heavy dependencies are compiled once and
/// reused across all checks. Two protections cover its two distinct hazards:
/// `rename_peppygen_package` gives this test's peppygen a distinct cargo unit so a
/// neighbouring test's cached rlib cannot be reused in its place (correctness),
/// and the exclusive file lock serializes the cargo invocations so parallel
/// processes do not exhaust file descriptors (sccache "Too many open files"). The
/// lock alone does not prevent the reuse: identity is decided in the target dir, so
/// even serialized builds can pick up a stale same-named unit.
fn run_cargo_on_generated_crate(output_dir: &Path, subcommand: &str, extra_args: &[&str]) {
    let target_dir = stable_test_target_dir();
    fs::create_dir_all(&target_dir).expect("failed to create stable test target directory");
    rename_peppygen_package(output_dir);
    config_test_support::seed_workspace_lockfile(Path::new(env!("CARGO_MANIFEST_DIR")), output_dir);

    // Held until this function returns, so the cargo run below happens under
    // the lock.
    let lock_file = fs::File::create(target_dir.join(".compile.lock"))
        .expect("failed to create compile lock file");
    lock_file.lock().expect("failed to acquire compile lock");

    let cargo_output = Command::new("cargo")
        .arg(subcommand)
        .args(extra_args)
        .env("CARGO_TARGET_DIR", &target_dir)
        .env("CARGO_NET_OFFLINE", "true")
        .current_dir(output_dir)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|err| panic!("failed to run cargo {subcommand} on generated crate: {err}"));
    assert!(
        cargo_output.status.success(),
        "cargo {subcommand} failed for generated crate with status: {:?}\nstdout:\n{}\nstderr:\n{}",
        cargo_output.status.code(),
        String::from_utf8_lossy(&cargo_output.stdout),
        String::from_utf8_lossy(&cargo_output.stderr)
    );
}

/// Asserts that at least one artifact contains the given pattern.
pub(super) fn assert_artifact_contains(artifacts: &[String], pattern: &str) {
    let rendered = artifacts.join("\n");
    assert_rendered!(
        artifacts.iter().any(|artifact| artifact.contains(pattern)),
        &rendered,
        "expected an artifact containing pattern: {:?}",
        pattern
    );
}
