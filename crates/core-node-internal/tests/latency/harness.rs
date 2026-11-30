//! Shared harness for the roundtrip-latency benchmark and threshold test.
//!
//! It spins up **two real peppy nodes** that talk to each other and measures
//! topic / service roundtrip latency between them:
//!
//! - a **driver** node (always Rust) that times each roundtrip with a single
//!   `Instant` clock and reports the distribution back to this process over a
//!   raw `bench_control` service, and
//! - a **responder** node whose language is the variable: Rust or Python.
//!
//! Both are launched exactly the way peppy launches nodes (`NodeBuilder` reading
//! `PEPPY_RUNTIME_CONFIG`, with a generated `peppygen` library present), reusing
//! the codegen + build + spawn machinery from [`crate::helpers`]. The measured
//! hot path uses the raw peppylib messaging API on `node_runner.messenger()`
//! (persistent subscription / queryable, what peppygen wraps) so the tight
//! request/reply loop is race-free; peppygen is still generated so the processes
//! are genuine peppygen nodes.
//!
//! This module is shared between `tests/latency.rs` (via `mod`) and
//! `benches/latency.rs` (via `#[path]`), so it is the single source of truth for
//! what the bench measures and what the threshold test guards.
#![allow(
    dead_code,
    reason = "the test and the bench each use a part of this module"
)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use config::consts::{PEPPYGEN_OUTPUT_PATH, RUNTIME_CONFIG_VAR_NAME};
use config::runtime::Name;
use config::runtime::{NodeInstanceConfig, RuntimeConfig};
use generator::LanguageGenerator;
use peppylib::MessengerHandle;
use peppylib::messaging::{SenderTarget, ServiceMessenger, ServiceTarget};
use peppylib::types::Payload;
use tempfile::TempDir;

use crate::helpers::{
    self, DEFAULT_WAIT_TIMEOUT, STUB_NODE_CONFIG, STUB_PYTHON_NODE_CONFIG, WaitContext,
};

// --- Fixed identities shared by the harness and the embedded node sources.
// Each scenario gets its own ephemeral router, so reusing these names across
// scenarios is safe.
const CORE: &str = "bench_core";
/// The per-boot instance id of the daemon that the node configs name. No
/// daemon runs in a scenario, so nothing beats under it.
const CORE_INSTANCE: &str = "bench-core-boot";
const TAG: &str = "v1";
const DRIVER_NODE: &str = "driver";
const DRIVER_INST: &str = "driver_inst";
const RESPONDER_NODE: &str = "responder";
const RESPONDER_INST: &str = "responder_inst";
const HARNESS_INST: &str = "bench_harness";
const BENCH_CONTROL_SERVICE: &str = "bench_control";
const ECHO_SERVICE: &str = "echo";

/// Generous ceiling for a single `bench_control` call: it runs warmup + all
/// measured roundtrips before replying, so it must comfortably exceed
/// `(warmup + iters) * per-roundtrip`.
const CONTROL_TIMEOUT: Duration = Duration::from_mins(3);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Lang {
    Rust,
    Python,
}

impl Lang {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Python => "python",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Transport {
    Topic,
    Service,
}

impl Transport {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Topic => "topic",
            Self::Service => "service",
        }
    }

    fn wire_tag(self) -> u8 {
        match self {
            Self::Topic => 0,
            Self::Service => 1,
        }
    }
}

/// Default measurement parameters shared by the bench and the threshold test.
/// Larger warmup absorbs cold-start (route propagation, CPU ramp); 1000 samples
/// keep the reported percentiles steady. The guard asserts the median, which is
/// stable well below this count.
pub(crate) const DEFAULT_WARMUP: u64 = 100;
pub(crate) const DEFAULT_SAMPLES: u64 = 1000;

/// Worker-thread cap for every spawned node's tokio runtime, set via the
/// `TOKIO_WORKER_THREADS` env var (honored by `Runtime::new()`). Without it each
/// node spawns one worker per core, so the harness + driver + responder + router
/// heavily oversubscribe the box and preemption-multiplexing adds tail jitter to
/// sub-millisecond roundtrips. A small fixed cap keeps total busy workers near
/// the physical core count.
const NODE_WORKER_THREADS: &str = "2";

/// All (lang, transport) scenarios, in display order.
pub(crate) const ALL_SCENARIOS: &[(Lang, Transport)] = &[
    (Lang::Rust, Transport::Topic),
    (Lang::Rust, Transport::Service),
    (Lang::Python, Transport::Topic),
    (Lang::Python, Transport::Service),
];

/// Per (lang, transport) **median (p50)** ceiling in milliseconds: the
/// threshold the guard test asserts and the bench's status column reports
/// against. The median is the gated metric because it is stable run-to-run;
/// p90/p99 are too sample-starved at these counts to gate on without flaking.
/// Sized at ~4-6x the median observed on stabilized release runs (capped node
/// threads, one reused scenario per language), so a real regression (an
/// accidental debug build, a synchronous discovery per call, or a serialization
/// blowup) trips it while ordinary jitter does not. Overridable via
/// `PEPPY_LATENCY_MAX_MS_<LANG>_<TRANSPORT>` so a slower runner can retune
/// without a code change.
pub(crate) fn ceiling_ms(lang: Lang, transport: Transport) -> u64 {
    let key = format!(
        "PEPPY_LATENCY_MAX_MS_{}_{}",
        lang.as_str().to_uppercase(),
        transport.as_str().to_uppercase()
    );
    if let Ok(value) = std::env::var(&key)
        && let Ok(parsed) = value.parse()
    {
        return parsed;
    }
    match (lang, transport) {
        (Lang::Rust, Transport::Topic | Transport::Service) => 8,
        (Lang::Python, Transport::Topic) => 6,
        (Lang::Python, Transport::Service) => 10,
    }
}

/// Latency distribution reported by the driver for one `bench_control` run.
/// All durations are in nanoseconds.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LatencyStats {
    p50_ns: u64,
    p90_ns: u64,
    mean_ns: u64,
    count: u64,
}

impl LatencyStats {
    fn decode(bytes: &[u8]) -> Self {
        assert_eq!(bytes.len(), 40, "bench_control response must be 40 bytes");
        let read = |i: usize| u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap());
        // Word 0 carries the summed roundtrip time of the measured iterations,
        // which the harness does not read.
        Self {
            p50_ns: read(1),
            p90_ns: read(2),
            mean_ns: read(3),
            count: read(4),
        }
    }

    pub(crate) fn p50(&self) -> Duration {
        Duration::from_nanos(self.p50_ns)
    }
    pub(crate) fn p90(&self) -> Duration {
        Duration::from_nanos(self.p90_ns)
    }
    pub(crate) fn mean(&self) -> Duration {
        Duration::from_nanos(self.mean_ns)
    }
    pub(crate) fn count(&self) -> u64 {
        self.count
    }
}

// ---------------------------------------------------------------------------
// Node build (codegen + compile), cached so each node is built at most once
// per process.
// ---------------------------------------------------------------------------

/// Ensures the freshly `cargo init`-ed Rust node depends on `peppylib` (for the
/// raw messaging types peppygen does not re-export).
///
/// Critically, it points at the **same vendored peppylib that peppygen depends
/// on** (`.peppy/libs/peppylib`, deployed next to the generated peppygen lib),
/// not the workspace crate. peppygen's Cargo.toml uses `path = "../peppylib"`,
/// so both resolve to one canonical source; pointing at the workspace copy
/// instead makes Cargo see two different `build-helpers` packages and refuse to
/// write the lockfile.
fn ensure_peppylib_dep(user_node: &Path) {
    let cargo_toml = user_node.join("Cargo.toml");
    let contents = std::fs::read_to_string(&cargo_toml).expect("read node Cargo.toml");
    if contents
        .lines()
        .any(|l| l.trim_start().starts_with("peppylib"))
    {
        return;
    }
    let vendored = Path::new(PEPPYGEN_OUTPUT_PATH)
        .parent()
        .expect("peppygen libs dir")
        .join("peppylib");
    let dep = format!("peppylib = {{ path = \"{}\" }}\n", vendored.display());
    let updated = helpers::insert_dependency_line(&contents, &dep);
    std::fs::write(&cargo_toml, updated).expect("write node Cargo.toml");
}

/// Shared incremental target dir for node builds (so the vendored
/// peppylib/zenoh stack is compiled once and reused across scenarios).
///
/// Rooted at [`config_test_support::test_data_root`] (the disk-backed test root),
/// NOT `PeppyDirs::default()`; in dev the latter is the data root of the dev
/// daemon, which peppy clears at each boot, so the compiled dependencies would
/// not be reused across boots.
fn shared_target_dir() -> PathBuf {
    config_test_support::test_data_root().join("cache/rust/test-targets")
}

/// Build a node crate in **release**. This is deliberate: production peppy nodes
/// run release (`build_cmd: ["cargo","build","--release"]`), and a debug build
/// of the vendored peppylib + zenoh stack is ~10x slower, which would make the
/// measured latency meaningless (and unfairly slower than the Python responder,
/// whose peppylib extension is always built in release). Builds into the shared
/// target dir under a lock, then copies the binary into the node's own dir so it
/// can be spawned without holding the cargo lock.
fn compile_rust_node_release(dir: &Path) {
    let target = shared_target_dir();
    std::fs::create_dir_all(&target).expect("create shared target dir");

    let lock_file = std::fs::File::create(target.join(".compile-release.lock"))
        .expect("create compile lock file");
    lock_file.lock().expect("acquire compile lock");

    // Give this node's generated `peppygen` crate the same per-test-unique
    // package name that `init_cargo_user_node` wrote into the `user_node`
    // manifest's dependency. Without this the manifest depends on
    // `peppygen_<hash>` while the generated crate is still named `peppygen`, so
    // cargo can't resolve the dependency. Mirrors `helpers::compile_project`.
    helpers::rename_peppygen_package(dir);
    config_test_support::seed_workspace_lockfile(Path::new(env!("CARGO_MANIFEST_DIR")), dir);

    let output = Command::new("cargo")
        .arg("build")
        .arg("--release")
        .env("CARGO_NET_OFFLINE", "true")
        .env("CARGO_TARGET_DIR", &target)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect("invoke cargo build --release on node crate");
    assert!(
        output.status.success(),
        "release build failed for node at {} (status {:?})\nstdout:\n{}\nstderr:\n{}",
        dir.display(),
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    // The shared target dir builds each node under its unique wrapper package
    // name (`user_node_<hash>`), so the produced binary carries that name. Copy
    // it to the fixed local `user_node` launch path that `spawn_rust_node_release`
    // expects.
    let binary = target.join("release").join(helpers::executable_filename(
        &helpers::test_wrapper_crate_name(dir),
    ));
    assert!(
        binary.exists(),
        "release build succeeded but expected binary was not found at {}",
        binary.display(),
    );
    let local_dir = dir.join("target").join("release");
    std::fs::create_dir_all(&local_dir).expect("create local release dir");
    std::fs::copy(&binary, local_dir.join("user_node")).expect("copy release binary");
    // Lock released on drop.
}

/// Spawn a release-built Rust node binary directly (mirrors
/// `helpers::spawn_cargo_run` but for `target/release/user_node`).
fn spawn_rust_node_release(dir: &Path, env_vars: &[(&str, &str)]) -> std::process::Child {
    let binary = dir.join("target").join("release").join("user_node");
    let mut command = Command::new(&binary);
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .current_dir(dir);
    for &(key, value) in env_vars {
        command.env(key, value);
    }
    command.spawn().expect("spawn release node binary")
}

/// Codegen an (interface-less) peppygen library + fingerprint for
/// `node_config` into a fresh node dir, so the process built there is a real
/// peppygen node. Returns the `TempDir` that owns the node dir and the user
/// node directory inside it.
fn generate_peppygen_node<G: LanguageGenerator + Default>(node_config: &str) -> (TempDir, PathBuf) {
    let temp_dir = TempDir::new().expect("temp dir");
    let (generator, output_dir, user_node, peppy_config_path) =
        helpers::init_test_env::<G>(&temp_dir, node_config);
    let output_config = helpers::copy_config_to_output(&user_node, &output_dir);
    generator
        .build(&output_dir, &helpers::test_peppy_dirs(), Default::default())
        .expect("codegen peppygen");
    std::fs::remove_file(output_config).expect("remove staged config");
    config::fingerprint::create_codegen_fingerprint(
        &peppy_config_path,
        Path::new(PEPPYGEN_OUTPUT_PATH),
    );
    (temp_dir, user_node)
}

/// Generates a Rust peppygen node, writes `main`, and builds it. Returns the
/// built node directory. The directory is kept on disk once the build
/// succeeds, so the built artifacts survive for the process lifetime (cached
/// reuse); a failed build removes it.
fn build_rust_node(main_src: &str) -> PathBuf {
    let (temp_dir, user_node) =
        generate_peppygen_node::<generator::RustGenerator>(STUB_NODE_CONFIG);
    helpers::init_cargo_user_node(&user_node);
    ensure_peppylib_dep(&user_node);
    std::fs::write(user_node.join("src").join("main.rs"), main_src).expect("write main.rs");
    compile_rust_node_release(&user_node);

    let _ = temp_dir.keep();
    user_node
}

/// The Python counterpart of [`build_rust_node`]: generates the node, writes
/// `main.py`, and sets up its project venv.
fn build_python_node(main_src: &str) -> PathBuf {
    let (temp_dir, user_node) =
        generate_peppygen_node::<generator::PythonGenerator>(STUB_PYTHON_NODE_CONFIG);
    helpers::init_python_user_node(&user_node);
    std::fs::write(user_node.join("main.py"), main_src).expect("write main.py");
    helpers::init_python_project_venv(&user_node);

    let _ = temp_dir.keep();
    user_node
}

// Each node directory is built once for the test binary. A build that fails
// leaves its cell empty, so each test that needs the node runs the build and
// reports its failure itself.

fn driver_node_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| build_rust_node(DRIVER_MAIN_RS))
}

fn responder_rust_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| build_rust_node(RESPONDER_MAIN_RS))
}

fn responder_python_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| build_python_node(RESPONDER_MAIN_PY))
}

// ---------------------------------------------------------------------------
// Scenario lifecycle: router + two spawned nodes, driven via bench_control.
// ---------------------------------------------------------------------------

fn write_runtime_config(
    cfg_dir: &Path,
    host: &str,
    port: u16,
    node_name: &str,
    instance_id: &str,
) -> PathBuf {
    let runtime_config = RuntimeConfig::new(
        host,
        port,
        NodeInstanceConfig::new(Name::new(instance_id).expect("instance name")),
        node_name,
        TAG,
        CORE,
        CORE_INSTANCE,
    )
    .expect("build runtime config");
    let path = cfg_dir.join(format!("{node_name}_runtime.json5"));
    runtime_config
        .save_json5_launch_config(&path)
        .expect("save runtime config");
    path
}

/// A running scenario: an ephemeral router plus a spawned driver + responder,
/// kept alive so `run` can drive many `bench_control` invocations. One scenario
/// per responder language; both transports run against it.
pub(crate) struct Scenario {
    _router: pmi::ZenohdInstance,
    control: MessengerHandle,
    driver_child: std::process::Child,
    responder_child: std::process::Child,
    driver_dir: PathBuf,
    responder_dir: PathBuf,
    _cfg_dir: TempDir,
}

pub(crate) async fn start_scenario(lang: Lang) -> Scenario {
    let router =
        pmi::ZenohAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .expect("start ephemeral router");
    let host = router.host.clone();
    let port = router.port;

    let driver_dir = driver_node_dir().to_path_buf();
    let responder_dir = match lang {
        Lang::Rust => responder_rust_dir().to_path_buf(),
        Lang::Python => responder_python_dir().to_path_buf(),
    };

    let cfg_dir = TempDir::new().expect("cfg temp dir");
    let driver_cfg = write_runtime_config(cfg_dir.path(), &host, port, DRIVER_NODE, DRIVER_INST);
    let responder_cfg =
        write_runtime_config(cfg_dir.path(), &host, port, RESPONDER_NODE, RESPONDER_INST);

    // Spawn the responder first so its echo service / ping subscription are up
    // before the driver starts probing.
    let responder_env = [
        (RUNTIME_CONFIG_VAR_NAME, responder_cfg.to_str().unwrap()),
        ("TOKIO_WORKER_THREADS", NODE_WORKER_THREADS),
    ];
    let driver_env = [
        (RUNTIME_CONFIG_VAR_NAME, driver_cfg.to_str().unwrap()),
        ("TOKIO_WORKER_THREADS", NODE_WORKER_THREADS),
    ];
    let mut responder_child = match lang {
        Lang::Rust => spawn_rust_node_release(&responder_dir, &responder_env),
        Lang::Python => helpers::spawn_python_run(&responder_dir, &responder_env),
    };
    let mut driver_child = spawn_rust_node_release(&driver_dir, &driver_env);

    let control = MessengerHandle::connect(&host, port)
        .await
        .expect("control messenger");

    {
        let ctx = WaitContext {
            messenger: &control,
            bound_core_node: CORE,
            caller_instance_id: HARNESS_INST,
            target_core_node: CORE,
        };

        helpers::wait_for_health_service_reachable_or_exit(
            &ctx,
            RESPONDER_NODE,
            RESPONDER_INST,
            &mut responder_child,
            &responder_dir,
            DEFAULT_WAIT_TIMEOUT,
        )
        .await;
        helpers::wait_for_service_reachable_or_exit(
            &ctx,
            RESPONDER_NODE,
            ECHO_SERVICE,
            Some(RESPONDER_INST),
            &mut responder_child,
            &responder_dir,
            DEFAULT_WAIT_TIMEOUT,
        )
        .await;
        helpers::wait_for_health_service_reachable_or_exit(
            &ctx,
            DRIVER_NODE,
            DRIVER_INST,
            &mut driver_child,
            &driver_dir,
            DEFAULT_WAIT_TIMEOUT,
        )
        .await;
        helpers::wait_for_service_reachable_or_exit(
            &ctx,
            DRIVER_NODE,
            BENCH_CONTROL_SERVICE,
            Some(DRIVER_INST),
            &mut driver_child,
            &driver_dir,
            DEFAULT_WAIT_TIMEOUT,
        )
        .await;
    }

    // Let the topic ping/pong subscriptions finish propagating through the
    // router before the first measured roundtrip; warmup absorbs the rest.
    tokio::time::sleep(Duration::from_millis(500)).await;

    Scenario {
        _router: router,
        control,
        driver_child,
        responder_child,
        driver_dir,
        responder_dir,
        _cfg_dir: cfg_dir,
    }
}

impl Scenario {
    /// Ask the driver to run `warmup` (discarded) + `iters` (measured)
    /// roundtrips of `transport` and return the reported distribution.
    pub(crate) async fn run(&self, transport: Transport, warmup: u64, iters: u64) -> LatencyStats {
        let mut request = Vec::with_capacity(17);
        request.push(transport.wire_tag());
        request.extend_from_slice(&warmup.to_le_bytes());
        request.extend_from_slice(&iters.to_le_bytes());

        let response = ServiceMessenger::poll(
            &self.control,
            CORE,
            HARNESS_INST,
            SenderTarget::node(DRIVER_NODE, TAG).expect("driver target"),
            BENCH_CONTROL_SERVICE,
            ServiceTarget::Producer(&peppylib::messaging::ProducerRef::new(CORE, DRIVER_INST)),
            Payload::from(request),
            CONTROL_TIMEOUT,
        )
        .await
        .expect("bench_control poll");

        let stats = LatencyStats::decode(response.payload().as_ref());
        // A short count means the driver's measured loop ended early (e.g. the
        // pong stream closed mid-run), which would silently report percentiles
        // over a truncated sample set. Fail loudly instead of trusting it.
        assert_eq!(
            stats.count(),
            iters,
            "short sample count from driver: expected {iters} measured samples, got {} (stream closed early?)",
            stats.count()
        );
        stats
    }

    pub(crate) async fn shutdown(mut self) {
        helpers::try_send_shutdown(
            &self.control,
            CORE,
            HARNESS_INST,
            DRIVER_NODE,
            CORE,
            DRIVER_INST,
            Duration::from_secs(5),
        )
        .await;
        helpers::try_send_shutdown(
            &self.control,
            CORE,
            HARNESS_INST,
            RESPONDER_NODE,
            CORE,
            RESPONDER_INST,
            Duration::from_secs(5),
        )
        .await;
        helpers::wait_for_child(
            &mut self.driver_child,
            Some(Duration::from_secs(15)),
            &self.driver_dir,
        );
        helpers::wait_for_child(
            &mut self.responder_child,
            Some(Duration::from_secs(15)),
            &self.responder_dir,
        );
    }
}

impl Drop for Scenario {
    /// Panic-safe backstop: `std::process::Child` does not kill on drop, so a
    /// test that panics before `shutdown()` would otherwise orphan the driver +
    /// responder. Kill and reap both here. This is a no-op after a normal
    /// `shutdown()` (the children are already reaped, so `kill()` returns `Ok`
    /// without signaling and `wait()` returns the cached status); errors are
    /// ignored so cleanup never panics during unwinding.
    fn drop(&mut self) {
        let _ = self.driver_child.kill();
        let _ = self.driver_child.wait();
        let _ = self.responder_child.kill();
        let _ = self.responder_child.wait();
    }
}

// ---------------------------------------------------------------------------
// Embedded node sources.
//
// All three are real peppygen nodes (NodeBuilder + PEPPY_RUNTIME_CONFIG). The
// measured loops use the raw peppylib messaging API on `node_runner.messenger()`
// with a persistent subscription / queryable and a trivial 8-byte little-endian
// `seq` payload, so the tight request/reply loop is race-free.
// ---------------------------------------------------------------------------

const DRIVER_MAIN_RS: &str = r#"
use peppygen::{NodeBuilder, Result};
use peppylib::config::{QoSProfile, TopicRetention};
use peppylib::messaging::{ProducerRef, SenderTarget, ServiceMessenger, ServiceTarget, Subscription, TopicBuffer, TopicMessenger};
use peppylib::types::Payload;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TAG: &str = "v1";
const CORE: &str = "bench_core";
const DRIVER_NODE: &str = "driver";
const RESPONDER_NODE: &str = "responder";
const RESPONDER_INST: &str = "responder_inst";
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const PONG_TIMEOUT: Duration = Duration::from_secs(5);

/// Make a panic in any spawned task fatal. Tokio swallows task panics, which
/// would leave this node alive with a dead handler and stall the driver's
/// roundtrip loop until the harness control timeout. Aborting after the default
/// hook prints the panic lets the harness startup probe see the exit and
/// surface the cause immediately instead of waiting out the timeout.
fn abort_on_spawned_panic() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        std::process::abort();
    }));
}

fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx]
}

fn encode_stats(mut samples: Vec<u64>) -> Payload {
    samples.sort_unstable();
    let count = samples.len() as u64;
    let total: u64 = samples.iter().sum();
    let p50 = percentile(&samples, 0.50);
    let p90 = percentile(&samples, 0.90);
    let mean = if count == 0 { 0 } else { total / count };
    let mut out = Vec::with_capacity(40);
    for value in [total, p50, p90, mean, count] {
        out.extend_from_slice(&value.to_le_bytes());
    }
    Payload::from(out)
}

async fn run_service(
    node_runner: &peppygen::NodeRunner,
    core: &str,
    inst: &str,
    warmup: u64,
    iters: u64,
) -> Result<Vec<u64>> {
    let messenger = node_runner.messenger();
    let mut samples = Vec::with_capacity(iters as usize);
    for i in 0..(warmup + iters) {
        let payload = Payload::from(i.to_le_bytes().to_vec());
        let start = Instant::now();
        let _ = ServiceMessenger::poll(
            messenger,
            core,
            inst,
            SenderTarget::node(RESPONDER_NODE, TAG)?,
            "echo",
            ServiceTarget::Producer(&peppylib::messaging::ProducerRef::new(CORE, RESPONDER_INST)),
            payload,
            RPC_TIMEOUT,
        )
        .await?;
        if i >= warmup {
            samples.push(start.elapsed().as_nanos() as u64);
        }
    }
    Ok(samples)
}

async fn run_topic(
    node_runner: &peppygen::NodeRunner,
    core: &str,
    inst: &str,
    sub: &mut Subscription,
    warmup: u64,
    iters: u64,
) -> Result<Vec<u64>> {
    let messenger = node_runner.messenger();
    let publisher = TopicMessenger::declare_publisher(
        messenger,
        core,
        inst,
        SenderTarget::node(DRIVER_NODE, TAG)?,
        None,
        "ping",
        QoSProfile::Reliable,
        TopicRetention::LiveOnly,
    )
    .await?;
    let mut samples = Vec::with_capacity(iters as usize);
    for i in 0..(warmup + iters) {
        let payload = Payload::from(i.to_le_bytes().to_vec());
        let mut start = Instant::now();
        publisher.publish(payload.clone()).await?;
        loop {
            match tokio::time::timeout(PONG_TIMEOUT, sub.on_next_message()).await {
                Ok(Some(msg)) => {
                    if msg.payload().as_ref() == i.to_le_bytes().as_slice() {
                        break;
                    }
                    // Stale pong from an earlier seq; keep draining.
                }
                Ok(None) => return Ok(samples),
                Err(_) => {
                    // Lost ping (warmup-phase propagation): re-publish, reset clock.
                    start = Instant::now();
                    publisher.publish(payload.clone()).await?;
                }
            }
        }
        if i >= warmup {
            samples.push(start.elapsed().as_nanos() as u64);
        }
    }
    Ok(samples)
}

fn main() -> Result<()> {
    abort_on_spawned_panic();
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        let core = node_runner.processor().bound_core_node().to_string();
        let inst = node_runner.processor().bound_instance_id().to_string();

        // Persistent subscription to the responder's `pong` topic, declared up
        // front so pongs are buffered from the first ping. Parked in a slot the
        // control handler takes out for the duration of a topic run. Pinned to
        // the responder's full wire address, as every dep-slot subscription is.
        let pong_sub = TopicMessenger::subscribe(
            node_runner.messenger(),
            &core,
            &inst,
            SenderTarget::node(RESPONDER_NODE, TAG)?,
            "pong",
            &ProducerRef::new(CORE, RESPONDER_INST),
            QoSProfile::Reliable,
            TopicRetention::LiveOnly,
            TopicBuffer::Backpressure,
        )
        .await?;
        let pong_slot: Arc<Mutex<Option<Subscription>>> = Arc::new(Mutex::new(Some(pong_sub)));

        let serve_runner = node_runner.clone();
        let serve_core = core.clone();
        let serve_inst = inst.clone();
        tokio::spawn(async move {
            let mut endpoint = ServiceMessenger::listen(
                serve_runner.messenger(),
                &serve_core,
                &serve_inst,
                SenderTarget::node(DRIVER_NODE, TAG).expect("driver target"),
                "bench_control",
            )
            .await
            .expect("listen bench_control");

            let _ = endpoint
                .handle_requests(move |req| {
                    let runner = serve_runner.clone();
                    let core = serve_core.clone();
                    let inst = serve_inst.clone();
                    let pong_slot = pong_slot.clone();
                    async move {
                        let bytes = req.message().payload().as_ref().to_vec();
                        let transport = bytes[0];
                        let warmup = u64::from_le_bytes(bytes[1..9].try_into().unwrap());
                        let iters = u64::from_le_bytes(bytes[9..17].try_into().unwrap());
                        let samples = if transport == 0 {
                            let mut sub = pong_slot
                                .lock()
                                .unwrap()
                                .take()
                                .expect("pong subscription present");
                            let result =
                                run_topic(&runner, &core, &inst, &mut sub, warmup, iters).await;
                            *pong_slot.lock().unwrap() = Some(sub);
                            result?
                        } else {
                            run_service(&runner, &core, &inst, warmup, iters).await?
                        };
                        Ok(encode_stats(samples))
                    }
                })
                .await;
        });

        Ok(())
    })
}
"#;

const RESPONDER_MAIN_RS: &str = r#"
use peppygen::{NodeBuilder, Result};
use peppylib::config::{QoSProfile, TopicRetention};
use peppylib::messaging::{ProducerRef, SenderTarget, ServiceMessenger, TopicBuffer, TopicMessenger};

const TAG: &str = "v1";
const CORE: &str = "bench_core";
const DRIVER_NODE: &str = "driver";
const DRIVER_INST: &str = "driver_inst";
const RESPONDER_NODE: &str = "responder";

/// Make a panic in any spawned task fatal. Tokio swallows task panics, which
/// would leave this node alive with a dead handler so the driver's roundtrip
/// loop stalls until the harness control timeout. Aborting after the default
/// hook prints the panic lets the harness startup probe see the exit and
/// surface the cause immediately instead of waiting out the timeout.
fn abort_on_spawned_panic() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        std::process::abort();
    }));
}

fn main() -> Result<()> {
    abort_on_spawned_panic();
    NodeBuilder::new().run(|_parameters: peppygen::Parameters, node_runner| async move {
        let core = node_runner.processor().bound_core_node().to_string();
        let inst = node_runner.processor().bound_instance_id().to_string();

        // Service echo: persistent queryable, answer requests forever.
        {
            let runner = node_runner.clone();
            let core = core.clone();
            let inst = inst.clone();
            tokio::spawn(async move {
                let mut endpoint = ServiceMessenger::listen(
                    runner.messenger(),
                    &core,
                    &inst,
                    SenderTarget::node(RESPONDER_NODE, TAG).expect("responder target"),
                    "echo",
                )
                .await
                .expect("listen echo");
                let _ = endpoint
                    .handle_requests(|req| async move { Ok(req.message().payload().clone()) })
                    .await;
            });
        }

        // Topic ping -> pong: persistent subscription, echo each ping back.
        {
            let runner = node_runner.clone();
            let core = core.clone();
            let inst = inst.clone();
            tokio::spawn(async move {
                let mut sub = TopicMessenger::subscribe(
                    runner.messenger(),
                    &core,
                    &inst,
                    SenderTarget::node(DRIVER_NODE, TAG).expect("driver target"),
                    "ping",
                    &ProducerRef::new(CORE, DRIVER_INST),
                    QoSProfile::Reliable,
                    TopicRetention::LiveOnly,
                    TopicBuffer::Backpressure,
                )
                .await
                .expect("subscribe ping");
                let pong = TopicMessenger::declare_publisher(
                    runner.messenger(),
                    &core,
                    &inst,
                    SenderTarget::node(RESPONDER_NODE, TAG).expect("responder target"),
                    None,
                    "pong",
                    QoSProfile::Reliable,
                    TopicRetention::LiveOnly,
                )
                .await
                .expect("declare pong publisher");
                while let Some(msg) = sub.on_next_message().await {
                    pong.publish(msg.payload().clone())
                        .await
                        .expect("publish pong");
                }
            });
        }

        Ok(())
    })
}
"#;

const RESPONDER_MAIN_PY: &str = r#"
import asyncio
import os
import sys
import traceback

from peppygen import NodeBuilder
from peppylib import (
    ProducerRef,
    QoSProfile,
    SenderTarget,
    ServiceMessenger,
    TopicBuffer,
    TopicMessenger,
    TopicRetention,
)

TAG = "v1"
CORE = "bench_core"
DRIVER_NODE = "driver"
DRIVER_INST = "driver_inst"
RESPONDER_NODE = "responder"


async def serve_echo(node_runner):
    handle = node_runner.messenger()
    core = node_runner.bound_core_node()
    inst = node_runner.bound_instance_id()
    service = await ServiceMessenger.listen(
        handle, core, inst, SenderTarget.node(RESPONDER_NODE, TAG), "echo"
    )
    while True:
        handled = await service.handle_next_request(lambda request: request.payload)
        if handled is False:
            break


async def echo_topic(node_runner):
    handle = node_runner.messenger()
    core = node_runner.bound_core_node()
    inst = node_runner.bound_instance_id()
    subscription = await TopicMessenger.subscribe(
        handle,
        core,
        inst,
        SenderTarget.node(DRIVER_NODE, TAG),
        "ping",
        ProducerRef(CORE, DRIVER_INST),
        QoSProfile.Reliable,
        TopicRetention.live_only(),
        TopicBuffer.Backpressure,
    )
    pong = await TopicMessenger.declare_publisher(
        handle,
        core,
        inst,
        SenderTarget.node(RESPONDER_NODE, TAG),
        "pong",
        QoSProfile.Reliable,
        TopicRetention.live_only(),
    )
    while True:
        message = await subscription.on_next_message()
        if message is None:
            break
        await pong.publish(message.payload)


def abort_on_task_failure(task):
    # A background handler that dies (e.g. a messaging-binding mismatch raising
    # at subscribe time) would otherwise leave the node alive with a dead
    # handler, so the driver's roundtrip loop stalls until the harness control
    # timeout. Make such a failure fatal and visible: print the traceback and
    # exit, so the harness startup probe sees the dead child and surfaces the
    # cause in seconds instead of after a multi-minute timeout.
    if task.cancelled():
        return
    error = task.exception()
    if error is None:
        return
    traceback.print_exception(type(error), error, error.__traceback__)
    sys.stderr.flush()
    os._exit(1)


async def setup(parameters, node_runner):
    tasks = [
        asyncio.create_task(serve_echo(node_runner)),
        asyncio.create_task(echo_topic(node_runner)),
    ]
    for task in tasks:
        task.add_done_callback(abort_on_task_failure)
    return tasks


def main():
    NodeBuilder().run(setup)


if __name__ == "__main__":
    main()
"#;
