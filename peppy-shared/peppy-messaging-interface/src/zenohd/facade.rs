use super::super::error::{Error, Result};
use super::router_config::RouterConfigFile;
use super::spawner::ZenohdSpawner;
use super::{ZenohEndpoint, ZenohNetProtocol};
use crate::zenoh_config::connectable_host;
use std::env;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use zenoh::config::Config;

/// Bound on one local TCP dial of the router endpoint (the port-in-use
/// pre-flight and each readiness poll attempt): loopback answers within
/// microseconds, and the bound keeps a filtered or non-local host from pinning
/// startup on a single dial.
const ROUTER_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
/// Bound on the wait for a spawned zenohd to accept TCP connections.
const ROUTER_READINESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The pause between two readiness polls starts at the first backoff and
/// doubles after each poll up to the largest one, so a router that binds
/// quickly is seen quickly and a slow one is not polled in a tight loop.
const READINESS_FIRST_BACKOFF: std::time::Duration = std::time::Duration::from_millis(10);
const READINESS_MAX_BACKOFF: std::time::Duration = std::time::Duration::from_millis(500);

/// The longest a managed router's start takes to end with the router
/// accepting connections: the port-in-use pre-flight, the readiness
/// timeout, and the pause and poll that can follow its last check.
pub const ROUTER_START_BOUND: std::time::Duration = ROUTER_PROBE_TIMEOUT
    .saturating_add(ROUTER_READINESS_TIMEOUT)
    .saturating_add(READINESS_MAX_BACKOFF)
    .saturating_add(ROUTER_PROBE_TIMEOUT);

#[derive(Debug)]
enum RouterOwnership {
    /// A router spawned and supervised by peppy from a rendered (or
    /// operator-pinned) config file.
    Managed {
        zenohd_path: Option<String>,
        zenohd_config: RouterConfigFile,
        pinned: bool,
        zenohd_log_path: PathBuf,
        /// On Linux, forks every zenohd of this router from a thread that lives
        /// as long as the router, so the kernel ends zenohd when this process
        /// dies.
        spawner: ZenohdSpawner,
        /// The process that built this facade. A fork inherits the facade but
        /// not the spawner thread, and its zenohd belongs to the owner.
        owner_pid: u32,
    },
    /// An already-running router that peppy only probes and uses. No binary or
    /// router config belongs to peppy in this mode.
    External {
        /// Set by `adopt_external_router` once the endpoint has answered as a
        /// responsive zenoh router.
        adopted: bool,
    },
}

/// Checks whether a child process has exited prematurely.
/// Ok if it is still alive; otherwise an error carrying the tail of the router
/// log. zenohd's stdout/stderr are redirected to `log_path`, so the diagnostic
/// comes from the file rather than from a pipe.
fn check_process_alive(child: &mut Child, log_path: &Path) -> std::result::Result<(), Error> {
    match child.try_wait() {
        Ok(Some(status)) => Err(Error::BackendError(format!(
            "zenohd exited unexpectedly with status: {}{}",
            status,
            zenohd_log_excerpt(log_path),
        ))),
        Ok(None) => Ok(()),
        Err(e) => Err(Error::BackendError(format!(
            "Failed to check zenohd status: {e}"
        ))),
    }
}

/// How many trailing lines of the zenohd log an exit error quotes.
const LOG_EXCERPT_LINES: usize = 20;

/// Builds a short suffix describing why zenohd exited by reading the tail of
/// its redirected log file. Used only on the error path; falls back to the log
/// path when the file is empty or unreadable.
fn zenohd_log_excerpt(log_path: &Path) -> String {
    match std::fs::read_to_string(log_path) {
        Ok(contents) if !contents.trim().is_empty() => {
            let mut tail: Vec<&str> = contents.lines().rev().take(LOG_EXCERPT_LINES).collect();
            tail.reverse();
            let tail = tail.join("\n");
            format!(" – last zenohd log lines:\n{tail}")
        }
        _ => format!(" (see zenohd log at {})", log_path.display()),
    }
}

/// The endpoints a router reads from the `listen` or `connect` section of a
/// zenoh config. Zenoh accepts `endpoints` as a plain array, which applies to
/// every mode, or as a per-mode map, of which a router reads the `router`
/// entry.
fn router_endpoints(section: &serde_json::Value) -> Vec<&str> {
    let endpoints = &section["endpoints"];
    endpoints
        .as_array()
        .or_else(|| endpoints["router"].as_array())
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .collect()
}

/// Environment variable naming an explicit `zenohd` binary to run, taking
/// precedence over every packaged/built candidate. The escape hatch for
/// installed-wheel and installed-crate consumers whose build baked a
/// build-machine `ZENOHD_BINARY_PATH` that does not exist on this host. On
/// Linux the kernel ends a managed zenohd with the peppy process only for a
/// binary without file capabilities: `execve` of a setcap binary clears
/// `PR_SET_PDEATHSIG`.
///
/// The binary must be the zenohd of the release of the fork Peppy-bot/zenoh
/// that the `zenoh` dependency of pmi names, as the packaged and built
/// candidates are. An upstream zenohd panics on the route query of
/// [`super::RouterLinksProbe`], so each start of a router with `connect`
/// endpoints then waits for the full bound of the probe.
pub const ZENOHD_PATH_VAR: &str = "PEPPY_ZENOHD_PATH";

/// Resolve only release-authorized router artifacts: a binary packaged beside
/// the current executable, or the exact content-tagged artifact embedded by
/// pmi's build script. In particular this helper has no PATH input, which keeps
/// the release selection policy easy to test without mutating process globals.
fn packaged_or_built_zenohd(
    current_executable: Option<&Path>,
    built_artifact: Option<&Path>,
) -> Option<String> {
    if let Some(candidate) = current_executable
        .and_then(Path::parent)
        .map(|directory| directory.join("zenohd"))
        .filter(|candidate| candidate.is_file())
    {
        return Some(candidate.to_string_lossy().into_owned());
    }

    built_artifact
        .filter(|candidate| candidate.is_file())
        .map(|candidate| candidate.to_string_lossy().into_owned())
}

/// A `zenohd` packaged beside the `peppy` binary found on `path_var`. Unlike a
/// bare `zenohd` on PATH, this candidate has provenance: an installed peppy
/// distribution ships its router next to the CLI, so the peppy install anchors
/// which zenohd belongs with this workspace even when the *current* executable
/// is not peppy itself (a node's test binary, an installed peppylib wheel).
/// Release-authorized for that reason.
fn zenohd_beside_peppy_on_path(path_var: Option<&std::ffi::OsStr>) -> Option<String> {
    env::split_paths(path_var?)
        .filter(|dir| dir.join("peppy").is_file())
        .map(|dir| dir.join("zenohd"))
        .find(|candidate| candidate.is_file())
        .map(|candidate| candidate.to_string_lossy().into_owned())
}

/// Full resolution policy, ordered by provenance strength. Pure in its inputs
/// so the order is testable without mutating process globals:
/// 1. an explicit [`ZENOHD_PATH_VAR`] override (used verbatim: a missing file
///    surfaces as the spawn error naming the operator's path, never a silent
///    fallback to a different binary),
/// 2. a `zenohd` packaged beside the current executable,
/// 3. the exact artifact embedded by pmi's `build_zenoh` build script,
/// 4. a `zenohd` beside the `peppy` binary found on PATH,
/// 5. (debug builds only) a bare `zenohd` anywhere on PATH.
fn resolve_zenohd_binary(
    env_override: Option<std::ffi::OsString>,
    current_executable: Option<&Path>,
    built_artifact: Option<&Path>,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<String> {
    if let Some(explicit) = env_override.filter(|value| !value.is_empty()) {
        return Some(explicit.to_string_lossy().into_owned());
    }

    if let Some(path) = packaged_or_built_zenohd(current_executable, built_artifact) {
        return Some(path);
    }

    if let Some(path) = zenohd_beside_peppy_on_path(path_var) {
        return Some(path);
    }

    // Developer builds may use an explicitly installed zenohd for fast
    // iteration: the zenohd of the release of the fork Peppy-bot/zenoh that
    // pmi names, as for `ZENOHD_PATH_VAR`. Release builds deliberately
    // compile this branch out: a bare `zenohd` picked up from PATH has no
    // provenance and no guaranteed version relationship to the `zenoh`
    // library this binary links, while every candidate above is packaged or
    // built alongside it (or an explicit operator choice). Note that this
    // follows the Cargo profile's `debug-assertions` setting rather than the
    // profile name, so a release profile that turns debug assertions back on
    // opts back into it.
    #[cfg(debug_assertions)]
    if let Some(path_var) = path_var
        && let Some(candidate) = env::split_paths(path_var)
            .map(|dir| dir.join("zenohd"))
            .find(|candidate| candidate.is_file())
    {
        return Some(candidate.to_string_lossy().into_owned());
    }

    None
}

/// The Zenoh daemon binary facade. Zenohd is not accessible via the Rust API (or in a very limited fashion).
/// This facade allows calling the binary in the background.
#[derive(Debug)]
pub struct ZenohdFacade {
    ownership: RouterOwnership,
    router_process: Option<Child>,
    pub zenoh_endpoint: ZenohEndpoint,
}

impl ZenohdFacade {
    /// Creates a facade for a peppy-managed zenohd process. The router endpoint
    /// is extracted from the exact config that will be passed to zenohd. The
    /// facade keeps a rendered config as long as it lives.
    pub(crate) fn managed(zenohd_config: RouterConfigFile) -> Result<Self> {
        let zenohd_config_path = zenohd_config.path();
        let zenoh_endpoint = Self::get_endpoint_from_config(zenohd_config_path)?;
        // The router is operator-pinned when it runs the `ZENOH_CONFIG` file
        // verbatim (`router_config_file` returns that path unchanged). Captured
        // once, here, when the router is built, so `is_pinned` answers from the
        // config the router actually runs rather than from the process-global
        // env as it happens to read later.
        let pinned = crate::zenohd::config_override().as_deref() == Some(zenohd_config_path);
        // Keep the log next to the config (same directory), one file per
        // router port.
        let zenohd_log_path = zenohd_config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!("zenohd_{}.log", zenoh_endpoint.port()));
        let spawner = ZenohdSpawner::start().map_err(|e| {
            Error::BackendError(format!("Failed to start the zenohd spawner thread: {e}"))
        })?;
        Ok(Self {
            ownership: RouterOwnership::Managed {
                zenohd_path: Self::get_zenohd_binary(),
                zenohd_config,
                pinned,
                zenohd_log_path,
                spawner,
                owner_pid: std::process::id(),
            },
            router_process: None,
            zenoh_endpoint,
        })
    }

    /// Creates a facade for a router whose process and configuration are owned
    /// by the operator. The endpoint has already been validated as a dialable
    /// TCP locator by [`ZenohAdapter::with_external_router`](crate::ZenohAdapter::with_external_router).
    pub fn external(zenoh_endpoint: ZenohEndpoint) -> Self {
        Self {
            ownership: RouterOwnership::External { adopted: false },
            router_process: None,
            zenoh_endpoint,
        }
    }

    fn get_zenohd_binary() -> Option<String> {
        let current_executable = env::current_exe().ok();
        let built_artifact = option_env!("ZENOHD_BINARY_PATH").map(Path::new);
        let path_var = env::var_os("PATH");
        resolve_zenohd_binary(
            env::var_os(ZENOHD_PATH_VAR),
            current_executable.as_deref(),
            built_artifact,
            path_var.as_deref(),
        )
    }

    /// The zenohd binary the resolution rules select in this process, if any,
    /// for test tooling that must forward it to a child process via
    /// [`ZENOHD_PATH_VAR`] (e.g. running a node's `cargo test` from an
    /// environment that has no `peppy` on PATH: the node's vendored pmi has
    /// no built artifact of its own to fall back on).
    pub fn resolved_zenohd_binary() -> Option<String> {
        Self::get_zenohd_binary()
    }

    fn connect_addr(&self) -> String {
        format!(
            "{}:{}",
            connectable_host(self.zenoh_endpoint.host()),
            self.zenoh_endpoint.port()
        )
    }

    fn tcp_based(&self) -> bool {
        matches!(
            self.zenoh_endpoint.protocol(),
            ZenohNetProtocol::Tcp | ZenohNetProtocol::Tls
        )
    }

    /// Asynchronously checks whether the configured TCP endpoint accepts a
    /// connection within `timeout`.
    ///
    /// External endpoints may require DNS resolution or route to a remote
    /// network. Using Tokio's connect future keeps that work off the async
    /// startup thread, while the outer timeout prevents an unreachable endpoint
    /// from stalling adoption indefinitely. This is intentionally only a socket
    /// reachability check; the caller performs a separate Zenoh handshake so it
    /// can distinguish an absent endpoint from a non-Zenoh service.
    pub(crate) async fn router_endpoint_reachable(&self, timeout: std::time::Duration) -> bool {
        if !self.tcp_based() {
            return false;
        }

        match tokio::time::timeout(timeout, tokio::net::TcpStream::connect(self.connect_addr()))
            .await
        {
            Ok(Ok(stream)) => {
                // Linux can occasionally satisfy a loopback connect to an
                // unbound ephemeral port with a TCP self-connection: the
                // kernel selects that same port for the client side, making
                // local and peer addresses identical. That is not a listening
                // router and must not advance external-router adoption to the
                // Zenoh handshake path.
                match (stream.local_addr(), stream.peer_addr()) {
                    (Ok(local), Ok(peer)) => local != peer,
                    _ => false,
                }
            }
            _ => false,
        }
    }

    pub fn is_adopted(&self) -> bool {
        matches!(self.ownership, RouterOwnership::External { adopted: true })
    }

    pub(crate) fn is_external(&self) -> bool {
        matches!(self.ownership, RouterOwnership::External { .. })
    }

    pub(crate) fn is_pinned(&self) -> bool {
        matches!(
            &self.ownership,
            RouterOwnership::Managed { pinned: true, .. }
        )
    }

    pub(crate) fn managed_config_path(&self) -> Option<&Path> {
        match &self.ownership {
            RouterOwnership::Managed { zenohd_config, .. } => Some(zenohd_config.path()),
            RouterOwnership::External { .. } => None,
        }
    }

    pub(crate) fn managed_log_path(&self) -> Option<&Path> {
        match &self.ownership {
            RouterOwnership::Managed {
                zenohd_log_path, ..
            } => Some(zenohd_log_path),
            RouterOwnership::External { .. } => None,
        }
    }

    /// The `connect.endpoints` of the active managed router config (rendered or
    /// operator-pinned): the links the router dials on startup, which
    /// [`super::RouterLinksProbe`] waits on before the boot presence check.
    /// Empty for an external router (its config is the operator's, unknown to
    /// peppy) and for a standalone managed router; also empty, with a warning,
    /// when the config cannot be read, so a broken read degrades to "nothing to
    /// wait for" rather than an error on the startup path (zenohd itself already
    /// parsed the same file to boot).
    ///
    /// Endpoints are read in both config shapes (see [`router_endpoints`]): a
    /// plain array (what peppy renders) and the per-mode `{ router: [...] }` map
    /// an operator may pin.
    pub(crate) fn configured_connect_endpoints(&self) -> Vec<String> {
        let Some(config_path) = self.managed_config_path() else {
            return Vec::new();
        };
        let connect = Config::from_file(config_path)
            .map_err(|e| e.to_string())
            .and_then(|config| config.get_json("connect").map_err(|e| e.to_string()))
            .and_then(|json| {
                serde_json::from_str::<serde_json::Value>(&json).map_err(|e| e.to_string())
            });
        let connect = match connect {
            Ok(connect) => connect,
            Err(error) => {
                tracing::warn!(
                    config = %config_path.display(),
                    error,
                    "failed to read the router config's connect endpoints"
                );
                return Vec::new();
            }
        };
        router_endpoints(&connect)
            .into_iter()
            .map(str::to_string)
            .collect()
    }

    pub(crate) fn adopt_external_router(&mut self) {
        debug_assert!(self.is_external());
        let RouterOwnership::External { adopted } = &mut self.ownership else {
            return;
        };
        *adopted = true;
        tracing::info!(
            "Adopted external zenoh router at {}; peppy will not manage its lifecycle",
            self.zenoh_endpoint
        );
    }

    fn get_endpoint_from_config(zenohd_config_path: impl AsRef<Path>) -> Result<ZenohEndpoint> {
        let config = Config::from_file(zenohd_config_path).map_err(|e| {
            Error::ConfigurationError(format!("Failed to load zenoh config file: {e}"))
        })?;
        let listen_json = config
            .get_json("listen")
            .map_err(|e| Error::ConfigurationError(format!("Failed to get listen config: {e}")))?;

        let listen: serde_json::Value = serde_json::from_str(&listen_json).map_err(|e| {
            Error::ConfigurationError(format!("Failed to parse listen config: {e}"))
        })?;

        let endpoint_str = router_endpoints(&listen).first().copied().ok_or_else(|| {
            Error::ConfigurationError("No router endpoint found in config".to_string())
        })?;

        endpoint_str.parse()
    }

    /// Starts a managed zenohd process without blocking the async runtime during
    /// readiness. The child is stored before the first await, so cancellation
    /// leaves it supervised by the facade.
    ///
    /// `Tls` is TLS-over-TCP, so the plain TCP probes here apply to it too: the
    /// listening socket accepts TCP before the TLS handshake, which is all a
    /// "port already bound / accepting yet?" check needs.
    pub(crate) async fn start_router(&mut self) -> Result<()> {
        let (zenohd_config_path, zenohd_log_path) = if let (
            RouterOwnership::Managed {
                zenohd_config,
                zenohd_log_path,
                ..
            },
            true,
        ) =
            (&self.ownership, self.router_process.is_some())
        {
            // A managed child already exists (an earlier, e.g. timed-out,
            // start spawned it): resume waiting on that child instead of
            // spawning a replacement.
            (zenohd_config.path().to_path_buf(), zenohd_log_path.clone())
        } else {
            // Pre-flight (managed routers only, since the external case falls
            // through to `spawn_router_process`'s ownership error): refuse to
            // spawn onto a port something is already listening on.
            if !self.is_external() && self.router_endpoint_reachable(ROUTER_PROBE_TIMEOUT).await {
                return Err(Error::BackendError(format!(
                    "Zenoh router port already in use: {}",
                    self.connect_addr()
                )));
            }
            self.spawn_router_process()?
        };

        if self.tcp_based() {
            self.wait_until_router_accepts(&zenohd_log_path).await?;
        } else {
            self.ensure_spawned_process_alive(&zenohd_log_path).await?;
        }

        tracing::info!(
            "Zenoh router started (config {}, logs {})",
            zenohd_config_path.display(),
            zenohd_log_path.display()
        );

        Ok(())
    }

    /// Polls the router endpoint until it accepts TCP connections, checking
    /// before each poll that the spawned child still runs. Fails when the
    /// child exits, and stops the child and fails when
    /// [`ROUTER_READINESS_TIMEOUT`] elapses first.
    async fn wait_until_router_accepts(&mut self, zenohd_log_path: &Path) -> Result<()> {
        tracing::info!(
            "Waiting for Zenoh router to accept connections at {}://{}",
            self.zenoh_endpoint.protocol(),
            self.connect_addr()
        );
        let start = tokio::time::Instant::now();
        let mut backoff = READINESS_FIRST_BACKOFF;

        loop {
            self.ensure_spawned_process_alive(zenohd_log_path).await?;

            if self.router_endpoint_reachable(ROUTER_PROBE_TIMEOUT).await {
                return Ok(());
            }
            if start.elapsed() >= ROUTER_READINESS_TIMEOUT {
                if let Err(error) = self.stop_router_async().await {
                    tracing::warn!(
                        "Failed to stop zenohd after its readiness timeout: {}",
                        error
                    );
                }
                return Err(Error::BackendError(format!(
                    "zenohd readiness timeout after {}s (TCP {})",
                    ROUTER_READINESS_TIMEOUT.as_secs(),
                    self.connect_addr()
                )));
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(READINESS_MAX_BACKOFF);
        }
    }

    /// Fails with the error of [`Self::check_spawned_process`] when the
    /// spawned child is not running, after discarding the child with
    /// [`Self::discard_failed_router_process`].
    async fn ensure_spawned_process_alive(&mut self, zenohd_log_path: &Path) -> Result<()> {
        let Err(error) = self.check_spawned_process(zenohd_log_path) else {
            return Ok(());
        };
        self.discard_failed_router_process().await;
        Err(error)
    }

    /// Spawns the managed zenohd child and records it on the facade, returning
    /// the config and log paths the readiness wait needs.
    fn spawn_router_process(&mut self) -> Result<(PathBuf, PathBuf)> {
        if self.router_process.is_some() {
            return Err(Error::BackendError(
                "refusing to replace an existing managed zenohd process".to_string(),
            ));
        }

        let RouterOwnership::Managed {
            zenohd_path,
            zenohd_config,
            zenohd_log_path,
            spawner,
            owner_pid,
            ..
        } = &self.ownership
        else {
            return Err(Error::BackendError(
                "cannot spawn an operator-managed external Zenoh router".to_string(),
            ));
        };
        let pid = std::process::id();
        if pid != *owner_pid {
            return Err(Error::BackendError(format!(
                "process {pid} is a fork of process {owner_pid}, which owns this Zenoh router; \
                 start a router of its own with `ZenohAdapter::with_router` or \
                 `start_router_ephemeral`"
            )));
        }
        let zenohd_path = zenohd_path.clone().ok_or_else(|| {
            Error::ZenohdError(format!(
                "Zenohd binary not found. Checked, in order: the `{ZENOHD_PATH_VAR}` \
                 environment variable (unset), a `zenohd` packaged beside the current \
                 executable, the exact artifact produced by pmi's `build_zenoh` feature, \
                 and a `zenohd` beside the `peppy` binary on PATH. Fix: set \
                 `{ZENOHD_PATH_VAR}` to the zenohd of the release of the fork \
                 Peppy-bot/zenoh that pmi names, or install a peppy distribution \
                 (which ships zenohd next to `peppy`). A bare `zenohd` on \
                 PATH is honored only in debug builds, because it has no guaranteed \
                 version relationship to the linked zenoh library."
            ))
        })?;
        let zenohd_config_path = zenohd_config.path().to_path_buf();
        let zenohd_log_path = zenohd_log_path.clone();

        // Redirect stdout+stderr to a log file instead of unread pipes: a full
        // pipe buffer blocks a zenohd thread in `write` and deadlocks the whole
        // router. Pin the log level too, so a verbose inherited `RUST_LOG`
        // can't flood the file (override with `PEPPY_ZENOHD_LOG`).
        let log_file = File::create(&zenohd_log_path).map_err(|e| {
            Error::BackendError(format!(
                "Failed to create zenohd log file {}: {}",
                zenohd_log_path.display(),
                e
            ))
        })?;
        let stderr_file = log_file
            .try_clone()
            .map_err(|e| Error::BackendError(format!("Failed to set up zenohd log file: {e}")))?;
        let zenohd_log_level =
            env::var("PEPPY_ZENOHD_LOG").unwrap_or_else(|_| "zenoh=warn".to_string());

        let mut command = Command::new(&zenohd_path);
        command
            .env("ZENOH_CONFIG", zenohd_config_path.as_os_str())
            .env("RUST_LOG", zenohd_log_level)
            .arg("-c")
            .arg(&zenohd_config_path)
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(stderr_file));
        let child = spawner.spawn(command).map_err(|e| {
            Error::BackendError(format!("Failed to start zenohd `{zenohd_path}`: {e}"))
        })?;

        // Store the child before any async readiness wait. If the caller's
        // timeout cancels that wait, Drop or the next stop/start still owns it.
        self.router_process = Some(child);
        Ok((zenohd_config_path, zenohd_log_path))
    }

    /// Reports whether the child recorded by [`Self::spawn_router_process`] is
    /// still running. A missing handle means an invariant broke between the
    /// spawn and this check, which the caller gets as an error rather than a
    /// panic.
    fn check_spawned_process(&mut self, zenohd_log_path: &Path) -> Result<()> {
        let child = self.router_process.as_mut().ok_or_else(|| {
            Error::BackendError("zenohd process handle disappeared during startup".to_string())
        })?;
        check_process_alive(child, zenohd_log_path)
    }

    /// Drops a managed child whose startup liveness check failed, so the stored
    /// handle never outlives the process it describes: leaving it set would make
    /// a later `start_router` resume waiting on a dead child instead of spawning
    /// a fresh one.
    async fn discard_failed_router_process(&mut self) {
        if let Err(error) = self.stop_router_async().await {
            tracing::warn!(
                "Failed to clear zenohd after its startup check failed: {}",
                error
            );
        }
        self.router_process = None;
    }

    pub fn stop_router(&mut self) -> Result<()> {
        let Some(child) = self.take_router_process_for_stop() else {
            return Ok(());
        };
        Self::terminate_router_process(child);
        Ok(())
    }

    /// Stops a managed router without running `Child::wait` on an async worker.
    ///
    /// The child moves into the blocking task before the first await. If a
    /// caller bounds or cancels this future, that task keeps ownership and
    /// finishes reaping the process in the background.
    pub(crate) async fn stop_router_async(&mut self) -> Result<()> {
        let Some(child) = self.take_router_process_for_stop() else {
            return Ok(());
        };
        tokio::task::spawn_blocking(move || Self::terminate_router_process(child))
            .await
            .map_err(|e| Error::BackendError(format!("zenohd process-reaper task failed: {e}")))?;
        Ok(())
    }

    fn take_router_process_for_stop(&mut self) -> Option<Child> {
        match &self.ownership {
            RouterOwnership::External { .. } => {
                tracing::info!("leaving operator-managed external zenoh router running");
                None
            }
            RouterOwnership::Managed { owner_pid, .. } if *owner_pid != std::process::id() => {
                tracing::warn!(
                    owner_pid,
                    "leaving the Zenoh router to the process that owns it; this process is a fork"
                );
                None
            }
            RouterOwnership::Managed { .. } => self.router_process.take(),
        }
    }

    fn terminate_router_process(mut child: Child) {
        // Kill the process (SIGKILL on Unix).
        if let Err(e) = child.kill() {
            tracing::warn!("Failed to terminate zenohd router process: {}", e);
        } else {
            tracing::info!("Zenohd router process terminated");
        }

        // Reap it so a managed router never leaves a zombie process behind.
        if let Err(e) = child.wait() {
            tracing::warn!("Error waiting for zenohd process to exit: {}", e);
        }
    }
}

impl Drop for ZenohdFacade {
    fn drop(&mut self) {
        if let Err(e) = self.stop_router() {
            tracing::warn!("Failed to stop router during drop: {}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The config of a test, which the test keeps.
    fn unowned(path: &Path) -> RouterConfigFile {
        RouterConfigFile::Unowned(path.to_path_buf())
    }

    #[test]
    fn release_router_resolution_accepts_only_adjacent_or_exact_built_artifact() {
        let dir = tempfile::tempdir().expect("temp dir");
        let package_dir = dir.path().join("package");
        std::fs::create_dir(&package_dir).expect("create package dir");
        let current_executable = package_dir.join("peppy");
        let adjacent = package_dir.join("zenohd");
        let built = dir.path().join("target/policy-tagged/zenohd");
        std::fs::create_dir_all(built.parent().unwrap()).expect("create build dir");
        std::fs::write(&built, b"built").expect("write built artifact");

        assert_eq!(
            packaged_or_built_zenohd(Some(&current_executable), Some(&built)),
            Some(built.to_string_lossy().into_owned()),
            "the exact build artifact is used when no adjacent package exists"
        );

        std::fs::write(&adjacent, b"packaged").expect("write adjacent artifact");
        assert_eq!(
            packaged_or_built_zenohd(Some(&current_executable), Some(&built)),
            Some(adjacent.to_string_lossy().into_owned()),
            "a packaged adjacent router takes precedence"
        );

        std::fs::remove_file(&adjacent).expect("remove adjacent fixture");
        std::fs::remove_file(&built).expect("remove built fixture");
        assert_eq!(
            packaged_or_built_zenohd(Some(&current_executable), Some(&built)),
            None,
            "missing authorized artifacts do not become a command-name/PATH fallback"
        );
    }

    #[test]
    fn explicit_env_override_wins_and_is_used_verbatim() {
        let dir = tempfile::tempdir().expect("temp dir");
        let package_dir = dir.path().join("package");
        std::fs::create_dir(&package_dir).expect("create package dir");
        let current_executable = package_dir.join("peppy");
        let adjacent = package_dir.join("zenohd");
        std::fs::write(&adjacent, b"packaged").expect("write adjacent artifact");
        let operator_choice = dir.path().join("operator/zenohd");

        // The override wins over an existing packaged candidate, and is used
        // verbatim even though the file does not exist: a missing operator
        // path must surface as a spawn error naming that path, not silently
        // fall back to a different binary.
        assert_eq!(
            resolve_zenohd_binary(
                Some(operator_choice.clone().into_os_string()),
                Some(&current_executable),
                None,
                None,
            ),
            Some(operator_choice.to_string_lossy().into_owned()),
        );

        // An empty override is treated as unset (the common `VAR= cmd` shell
        // idiom for clearing), falling through to the packaged candidate.
        assert_eq!(
            resolve_zenohd_binary(
                Some(std::ffi::OsString::new()),
                Some(&current_executable),
                None,
                None,
            ),
            Some(adjacent.to_string_lossy().into_owned()),
        );
    }

    #[test]
    fn peppy_adjacent_path_probe_requires_the_peppy_anchor() {
        let dir = tempfile::tempdir().expect("temp dir");
        let with_peppy = dir.path().join("with_peppy");
        let without_peppy = dir.path().join("without_peppy");
        std::fs::create_dir(&with_peppy).expect("create dir");
        std::fs::create_dir(&without_peppy).expect("create dir");
        std::fs::write(without_peppy.join("zenohd"), b"unanchored").expect("write");

        let path_var = env::join_paths([&without_peppy, &with_peppy]).expect("join paths");

        // A `zenohd` in a PATH directory with no `peppy` beside it is not a
        // release-authorized candidate for this probe.
        assert_eq!(
            zenohd_beside_peppy_on_path(Some(path_var.as_os_str())),
            None
        );

        // Once a peppy install anchors the directory, its zenohd is used.
        std::fs::write(with_peppy.join("peppy"), b"cli").expect("write");
        std::fs::write(with_peppy.join("zenohd"), b"anchored").expect("write");
        assert_eq!(
            zenohd_beside_peppy_on_path(Some(path_var.as_os_str())),
            Some(with_peppy.join("zenohd").to_string_lossy().into_owned()),
        );

        // A peppy install without a packaged zenohd contributes nothing.
        std::fs::remove_file(with_peppy.join("zenohd")).expect("remove");
        assert_eq!(
            zenohd_beside_peppy_on_path(Some(path_var.as_os_str())),
            None
        );
    }

    #[test]
    fn resolution_order_prefers_packaged_over_peppy_adjacent() {
        let dir = tempfile::tempdir().expect("temp dir");
        let package_dir = dir.path().join("package");
        let path_dir = dir.path().join("on_path");
        std::fs::create_dir(&package_dir).expect("create dir");
        std::fs::create_dir(&path_dir).expect("create dir");
        let current_executable = package_dir.join("node_test_binary");
        std::fs::write(path_dir.join("peppy"), b"cli").expect("write");
        std::fs::write(path_dir.join("zenohd"), b"peppy-adjacent").expect("write");
        let path_var = env::join_paths([&path_dir]).expect("join paths");

        // With no packaged/built candidate, the peppy-adjacent probe answers.
        assert_eq!(
            resolve_zenohd_binary(
                None,
                Some(&current_executable),
                None,
                Some(path_var.as_os_str()),
            ),
            Some(path_dir.join("zenohd").to_string_lossy().into_owned()),
        );

        // A zenohd packaged beside the current executable outranks it.
        std::fs::write(package_dir.join("zenohd"), b"packaged").expect("write");
        assert_eq!(
            resolve_zenohd_binary(
                None,
                Some(&current_executable),
                None,
                Some(path_var.as_os_str()),
            ),
            Some(package_dir.join("zenohd").to_string_lossy().into_owned()),
        );
    }

    /// A bare `zenohd` on PATH, with no `peppy` beside it, has no provenance:
    /// only a debug build falls back to it, and then to the first one on PATH.
    #[test]
    fn a_bare_zenohd_on_path_is_honored_only_in_debug_builds() {
        let dir = tempfile::tempdir().expect("temp dir");
        let empty_dir = dir.path().join("empty");
        let first_dir = dir.path().join("first");
        let second_dir = dir.path().join("second");
        for path_dir in [&empty_dir, &first_dir, &second_dir] {
            std::fs::create_dir(path_dir).expect("create dir");
        }
        std::fs::write(first_dir.join("zenohd"), b"first").expect("write");
        std::fs::write(second_dir.join("zenohd"), b"second").expect("write");
        let path_var = env::join_paths([&empty_dir, &first_dir, &second_dir]).expect("join paths");

        let expected =
            cfg!(debug_assertions).then(|| first_dir.join("zenohd").to_string_lossy().into_owned());
        assert_eq!(
            resolve_zenohd_binary(None, None, None, Some(path_var.as_os_str())),
            expected,
        );
    }

    /// A `.json5` file holding `contents`. Zenoh's config loader picks its
    /// parser from the file extension.
    fn json5_config_file(contents: &str) -> tempfile::NamedTempFile {
        use std::io::Write;

        let mut config_file = tempfile::Builder::new()
            .suffix(".json5")
            .tempfile()
            .expect("Failed to create temp file");
        config_file
            .write_all(contents.as_bytes())
            .expect("Failed to write config");
        config_file
    }

    /// A minimal router config that listens on `tcp/127.0.0.1:{port}`, written
    /// in the per-mode shape peppy renders.
    fn router_config_file(port: u16) -> tempfile::NamedTempFile {
        json5_config_file(&format!(
            r#"{{ "listen": {{ "endpoints": {{ "router": ["tcp/127.0.0.1:{port}"] }} }} }}"#
        ))
    }

    #[test]
    fn test_zenohd_facade_creation_with_config() {
        let expected_host = "127.0.0.1";
        let expected_port = 7447u16;
        let config_file = router_config_file(expected_port);

        let facade = ZenohdFacade::managed(unowned(config_file.path()));
        assert!(facade.is_ok(), "Error creating facade: {:?}", facade.err());

        let facade = facade.unwrap();
        assert_eq!(facade.zenoh_endpoint.host(), expected_host);
        assert_eq!(facade.zenoh_endpoint.port(), expected_port);
        assert_eq!(facade.zenoh_endpoint.protocol(), ZenohNetProtocol::Tcp);

        // The log file sits next to the config, named per router port.
        let RouterOwnership::Managed {
            zenohd_log_path, ..
        } = &facade.ownership
        else {
            panic!("expected a managed router facade");
        };
        let expected_log_path = config_file
            .path()
            .parent()
            .unwrap()
            .join(format!("zenohd_{expected_port}.log"));
        assert_eq!(zenohd_log_path, &expected_log_path);
    }

    /// Zenoh also accepts `listen.endpoints` as a plain array, which applies
    /// to every mode, so an operator-pinned config in that shape names the
    /// router endpoint as well as the per-mode map does.
    #[test]
    fn managed_reads_a_plain_array_listen_endpoint() {
        let config_file =
            json5_config_file(r#"{ "listen": { "endpoints": ["tcp/127.0.0.1:7448"] } }"#);

        let facade = ZenohdFacade::managed(unowned(config_file.path())).expect("create facade");

        assert_eq!(facade.zenoh_endpoint.host(), "127.0.0.1");
        assert_eq!(facade.zenoh_endpoint.port(), 7448);
        assert_eq!(facade.zenoh_endpoint.protocol(), ZenohNetProtocol::Tcp);
    }

    /// A per-mode listen map without a `router` entry names no endpoint this
    /// router listens on.
    #[test]
    fn managed_rejects_a_listen_map_without_a_router_entry() {
        let config_file = json5_config_file(
            r#"{ "listen": { "endpoints": { "peer": ["tcp/127.0.0.1:7448"] } } }"#,
        );

        let Err(error) = ZenohdFacade::managed(unowned(config_file.path())) else {
            panic!("a config with no router listen endpoint must be rejected");
        };

        assert!(
            error
                .to_string()
                .contains("No router endpoint found in config"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn configured_connect_endpoints_reads_both_config_shapes() {
        let expected = vec![
            "tcp/10.0.0.7:7447".to_string(),
            "tls/router.example:7443".to_string(),
        ];
        for (shape, connect_endpoints) in [
            (
                "plain array",
                r#"["tcp/10.0.0.7:7447", "tls/router.example:7443"]"#,
            ),
            (
                "per-mode map",
                r#"{ "router": ["tcp/10.0.0.7:7447", "tls/router.example:7443"] }"#,
            ),
        ] {
            let config_file = json5_config_file(&format!(
                r#"{{
                    "listen": {{ "endpoints": {{ "router": ["tcp/127.0.0.1:7447"] }} }},
                    "connect": {{ "endpoints": {connect_endpoints} }}
                }}"#
            ));
            let facade = ZenohdFacade::managed(unowned(config_file.path())).expect("create facade");

            assert_eq!(facade.configured_connect_endpoints(), expected, "{shape}");
        }

        let standalone = router_config_file(7447);
        let facade = ZenohdFacade::managed(unowned(standalone.path())).expect("create facade");
        assert!(facade.configured_connect_endpoints().is_empty());
    }

    #[test]
    fn test_stop_router_multiple_times() {
        let config_file = router_config_file(7447);
        let mut facade =
            ZenohdFacade::managed(unowned(config_file.path())).expect("Failed to create facade");

        // First stop should succeed (no process to stop)
        facade.stop_router().unwrap();

        // Second stop should also succeed (idempotent)
        facade.stop_router().unwrap();

        // Process should remain None
        assert!(facade.router_process.is_none());
    }

    /// A fork of the owner inherits the facade, but the router stays the
    /// owner's: the fork neither spawns through it nor stops it on drop.
    #[test]
    fn a_fork_leaves_the_owners_router_alone() {
        let config_file = router_config_file(7447);
        let mut facade = ZenohdFacade::managed(unowned(config_file.path())).expect("create facade");
        // What a fork of this process reads back from the inherited facade.
        let RouterOwnership::Managed { owner_pid, .. } = &mut facade.ownership else {
            panic!("expected a managed router facade");
        };
        *owner_pid = std::process::id().wrapping_add(1);

        let refusal = facade
            .spawn_router_process()
            .expect_err("a fork cannot spawn the owner's router");
        assert!(
            refusal.to_string().contains("is a fork of"),
            "unexpected refusal: {refusal}"
        );

        let stand_in = running_child();
        facade.router_process = Some(stand_in);
        facade.stop_router().expect("a fork's stop is a no-op");
        let still_tracked = facade
            .router_process
            .as_mut()
            .expect("the fork leaves the router tracked");
        assert!(
            still_tracked.try_wait().expect("poll the router").is_none(),
            "the fork leaves the owner's router running"
        );

        // Back in the owner, the stop ends it.
        let RouterOwnership::Managed { owner_pid, .. } = &mut facade.ownership else {
            panic!("expected a managed router facade");
        };
        *owner_pid = std::process::id();
        facade.stop_router().expect("the owner stops its router");
        assert!(facade.router_process.is_none());
    }

    #[test]
    fn external_router_has_no_binary_or_config_path() {
        let endpoint = "tcp/zenoh-router.internal:17447"
            .parse()
            .expect("parse external endpoint");
        let facade = ZenohdFacade::external(endpoint);

        assert!(facade.is_external());
        assert_eq!(
            facade.zenoh_endpoint.to_string(),
            "tcp/zenoh-router.internal:17447"
        );
        assert!(facade.managed_config_path().is_none());
        assert!(!facade.is_adopted());
        assert!(facade.router_process.is_none());
    }

    /// The TCP probes dial the address the session configs dial: the
    /// unroutable wildcard bind address becomes loopback, any other host is
    /// dialed as written.
    #[test]
    fn connect_addr_dials_loopback_for_the_ipv4_wildcard() {
        let wildcard = ZenohdFacade::external("tcp/0.0.0.0:7447".parse().expect("parse endpoint"));
        assert_eq!(wildcard.connect_addr(), "127.0.0.1:7447");

        let named = ZenohdFacade::external(
            "tcp/zenoh-router.internal:7447"
                .parse()
                .expect("parse endpoint"),
        );
        assert_eq!(named.connect_addr(), "zenoh-router.internal:7447");
    }

    #[test]
    fn stop_router_is_an_idempotent_no_op_for_an_adopted_router() {
        let endpoint = "tcp/127.0.0.1:7447"
            .parse()
            .expect("parse external endpoint");
        let mut facade = ZenohdFacade::external(endpoint);
        facade.adopt_external_router();

        assert!(facade.is_adopted());
        facade.stop_router().unwrap();
        facade.stop_router().unwrap();
        assert!(facade.router_process.is_none());
    }

    #[tokio::test]
    async fn external_reachability_probe_distinguishes_listening_and_closed_endpoints() {
        let listener =
            std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind external endpoint");
        let port = listener.local_addr().expect("read listener address").port();
        let endpoint = format!("tcp/127.0.0.1:{port}")
            .parse()
            .expect("parse external endpoint");
        let facade = ZenohdFacade::external(endpoint);

        assert!(
            facade
                .router_endpoint_reachable(std::time::Duration::from_secs(1))
                .await,
            "a listening TCP endpoint must be reachable"
        );

        drop(listener);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        while facade
            .router_endpoint_reachable(std::time::Duration::from_millis(50))
            .await
            && tokio::time::Instant::now() < deadline
        {
            // A just-closed listener can remain connectable briefly while the
            // kernel drains its backlog. The probe must converge to closed;
            // requiring that state in the very next scheduler tick is flaky.
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            !facade
                .router_endpoint_reachable(std::time::Duration::from_millis(50))
                .await,
            "a closed TCP endpoint must not be reachable"
        );
    }

    /// A port that nothing listens on: reserved from the kernel, then freed.
    /// A local TCP port that stays closed while the returned socket lives.
    /// The socket is bound to the port but never listens: a connection to the
    /// port is refused, and no other socket of the test run can bind it. A
    /// port that a test only looks up and releases can go to a listener that
    /// a test running at the same time binds, and the router probe then finds
    /// it open.
    fn closed_local_port() -> (u16, tokio::net::TcpSocket) {
        let socket = tokio::net::TcpSocket::new_v4().expect("create socket");
        socket
            .bind(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
            .expect("bind a local port");
        let port = socket.local_addr().expect("bound address").port();
        (port, socket)
    }

    /// A child process that has already exited, as a crashed zenohd looks to
    /// the startup liveness check.
    fn exited_child() -> Child {
        let mut child = Command::new("true")
            .spawn()
            .expect("spawn a child that exits");
        child.wait().expect("wait for the child to exit");
        child
    }

    /// A child process that keeps running for the whole test, as a live
    /// zenohd looks to the startup liveness check.
    fn running_child() -> Child {
        Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn a running stand-in child")
    }

    #[tokio::test]
    async fn repeated_start_keeps_an_existing_unready_managed_child() {
        let (port, _closed_port) = closed_local_port();
        let config_file = router_config_file(port);

        let mut facade = ZenohdFacade::managed(unowned(config_file.path())).expect("create facade");
        let child = running_child();
        let child_id = child.id();
        facade.router_process = Some(child);

        let result =
            tokio::time::timeout(std::time::Duration::from_millis(50), facade.start_router()).await;

        assert!(
            result.is_err(),
            "start should keep waiting for the existing child"
        );
        assert_eq!(
            facade.router_process.as_ref().map(Child::id),
            Some(child_id),
            "a repeated start must not replace the original child handle"
        );
    }

    #[tokio::test]
    async fn start_reports_and_forgets_a_managed_child_that_exited() {
        let (port, _closed_port) = closed_local_port();
        let config_file = router_config_file(port);
        let mut facade = ZenohdFacade::managed(unowned(config_file.path())).expect("create facade");
        facade.router_process = Some(exited_child());

        let error = facade
            .start_router()
            .await
            .expect_err("an exited child is not a running router");

        assert!(
            error.to_string().contains("zenohd exited unexpectedly"),
            "unexpected error: {error}"
        );
        assert!(
            facade.router_process.is_none(),
            "a dead child must not stay recorded for the next start to wait on"
        );
    }

    /// A router on a transport that is not TCP-based has no TCP endpoint to
    /// poll, so its start checks only that the child is still running.
    #[tokio::test]
    async fn start_of_a_non_tcp_router_checks_only_that_its_child_runs() {
        let (port, _closed_port) = closed_local_port();
        let config_file = json5_config_file(&format!(
            r#"{{ "listen": {{ "endpoints": {{ "router": ["udp/127.0.0.1:{port}"] }} }} }}"#
        ));

        let mut running =
            ZenohdFacade::managed(unowned(config_file.path())).expect("create facade");
        let child = running_child();
        let child_id = child.id();
        running.router_process = Some(child);
        running
            .start_router()
            .await
            .expect("a running child is a started router");
        assert_eq!(
            running.router_process.as_ref().map(Child::id),
            Some(child_id)
        );
        running.stop_router().expect("stop the placeholder child");

        let mut exited = ZenohdFacade::managed(unowned(config_file.path())).expect("create facade");
        exited.router_process = Some(exited_child());
        let error = exited
            .start_router()
            .await
            .expect_err("an exited child is not a running router");
        assert!(
            error.to_string().contains("zenohd exited unexpectedly"),
            "unexpected error: {error}"
        );
        assert!(exited.router_process.is_none());
    }

    /// The tokio clock is paused, so the readiness bound elapses on the
    /// virtual clock while the child keeps running and the port stays closed.
    #[tokio::test(start_paused = true)]
    async fn start_stops_a_child_that_never_accepts_connections() {
        let (port, _closed_port) = closed_local_port();
        let config_file = router_config_file(port);
        let mut facade = ZenohdFacade::managed(unowned(config_file.path())).expect("create facade");
        let child = running_child();
        facade.router_process = Some(child);

        let error = facade
            .start_router()
            .await
            .expect_err("a child that never accepts connections is not ready");

        assert_eq!(
            error.to_string(),
            Error::BackendError(format!(
                "zenohd readiness timeout after 30s (TCP 127.0.0.1:{port})"
            ))
            .to_string()
        );
        assert!(
            facade.router_process.is_none(),
            "the unready child is stopped, not left behind"
        );
    }

    #[test]
    fn zenohd_log_excerpt_quotes_the_last_lines_in_file_order() {
        let dir = tempfile::tempdir().expect("Failed to create temp dir");
        let log_path = dir.path().join("zenohd_0.log");
        let lines: Vec<String> = (1..=25).map(|n| format!("line {n}")).collect();
        std::fs::write(&log_path, lines.join("\n")).expect("write log");

        let expected_tail = lines[5..].join("\n");
        assert_eq!(
            zenohd_log_excerpt(&log_path),
            format!(" – last zenohd log lines:\n{expected_tail}")
        );
    }

    #[test]
    fn test_zenohd_log_excerpt() {
        use std::io::Write;
        use tempfile::Builder;

        // Missing file: fall back to pointing at the path. Build it inside a
        // temp dir (without creating the file) so the test is portable.
        let dir = tempfile::tempdir().expect("Failed to create temp dir");
        let missing = dir.path().join("zenohd_0.log");
        assert!(zenohd_log_excerpt(&missing).contains("see zenohd log"));

        // Present file: include the tail of its contents.
        let mut log = Builder::new()
            .suffix(".log")
            .tempfile()
            .expect("Failed to create temp log");
        writeln!(log, "starting up\nerror: address already in use").expect("write");
        let excerpt = zenohd_log_excerpt(log.path());
        assert!(excerpt.contains("address already in use"));
    }
}
