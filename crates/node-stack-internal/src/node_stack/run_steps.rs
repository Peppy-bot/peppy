//! Concrete start I/O steps invoked from
//! [`super::entity::NodeEntity::prepare_and_spawn`]. Messenger-bound logic
//! (ready check, health check) stays in core-node and runs between
//! [`super::entity::NodeEntity::prepare_and_spawn`] and
//! [`super::entity::NodeEntity::commit_started`].

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use config::consts::RUNTIME_CONFIG_VAR_NAME;
use config::node::{NodeConfig, PeppygenLanguage};
use daemon_config::consts::PeppyDirs;
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::action_log::{ActionLog, Announcer, STDERR_TAIL_HEADER};
use crate::archive::{ArchiveOrigin, extract_tar_zst};
use crate::build_io::StderrTail;
use crate::node_stack::container_scratch::ContainerScratch;
use crate::node_stack::environment::{container_environment, isolated_environment, run_isolated};
use crate::process_group::ProcessGroup;
use crate::time_source::TimeSource;

/// Per-process counter used to name temporary runtime config files uniquely.
///
/// Each spawned node instance writes its `runtime_config.json5` to a unique
/// file under `peppy_dirs.runtime_config_dir()`. Using a shared path can cause
/// cross-test and cross-instance races where a node reads the wrong config
/// (`instance_id/port`), leading to hangs waiting for ready/health responses.
static RUNTIME_CONFIG_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Writes a runtime config to a unique temp file under
/// `peppy_dirs.runtime_config_dir()` and returns the path.
///
/// Used by [`assemble_command`] and [`build_container_command`] to materialize
/// the runtime config that the spawned child reads via the
/// `PEPPY_RUNTIME_CONFIG` environment variable.
/// Writes the runtime config of a spawn to a file of its own, which only the
/// user of the daemon reads (mode 0600) from its creation on.
fn write_runtime_config_temp(peppy_dirs: &PeppyDirs, json5: &str) -> std::io::Result<PathBuf> {
    use std::io::Write as _;

    let runtime_dir = peppy_dirs.runtime_config_dir();
    std::fs::create_dir_all(&runtime_dir)?;
    let counter = RUNTIME_CONFIG_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let runtime_config_path = runtime_dir.join(format!("runtime_config_{pid}_{counter}.json5"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(&runtime_config_path)?
        .write_all(json5.as_bytes())?;
    Ok(runtime_config_path)
}

/// Creates (or recreates) a clean instance directory under `peppy_dirs.instances_dir()`.
/// Returns the path to the newly created directory.
///
/// Used directly for container nodes (whose instance dir is empty) and as the
/// first step of [`extract_node_archive`] for process nodes.
pub(super) fn create_instance_dir(
    instance_id: &str,
    peppy_dirs: &PeppyDirs,
) -> Result<PathBuf, String> {
    let instances_dir = peppy_dirs.instances_dir();
    std::fs::create_dir_all(&instances_dir).map_err(|e| {
        format!(
            "Failed to create instances directory {}: {}",
            instances_dir.display(),
            e
        )
    })?;

    let instance_dir = instances_dir.join(instance_id);

    // Clean up any leftover instance directory from a previous failed attempt,
    // since the instance ID is deterministic and may be retried.
    match std::fs::remove_dir_all(&instance_dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "Failed to clean up existing instance directory {}: {}",
                instance_dir.display(),
                e
            ));
        }
    }

    std::fs::create_dir(&instance_dir).map_err(|e| {
        format!(
            "Failed to create instance directory {}: {}",
            instance_dir.display(),
            e
        )
    })?;

    Ok(instance_dir)
}

/// Extracts a `.tar.zst` node archive to a new instance directory.
/// Returns the path to the extracted instance directory.
///
/// Used for process nodes whose build artifact is a `.tar.zst` of the working
/// directory; container nodes use [`create_instance_dir`] instead since their
/// SIF image is self-contained.
pub(super) fn extract_node_archive(
    archive_path: &Path,
    instance_id: &str,
    peppy_dirs: &PeppyDirs,
) -> Result<PathBuf, String> {
    let instance_dir = create_instance_dir(instance_id, peppy_dirs)?;
    if let Err(e) = extract_tar_zst(archive_path, &instance_dir, ArchiveOrigin::BuiltHere) {
        // Best-effort cleanup of the partially-extracted instance dir so a
        // failed extraction doesn't leave orphaned data on disk.
        let _ = std::fs::remove_dir_all(&instance_dir);
        return Err(e);
    }
    Ok(instance_dir)
}

/// Make `command` spawn as its own process-group leader (PGID == its PID) so the
/// daemon can later SIGKILL the whole group, the node and every descendant it
/// spawns, in one signal on shutdown instead of orphaning them. It also insulates
/// the node from a terminal's SIGINT to the daemon's group, so the daemon's
/// explicit teardown is the single authoritative kill path. `setpgid(0,0)`
/// semantics are identical on Linux and macOS; a no-op off unix.
#[cfg(unix)]
fn spawn_as_process_group_leader(command: &mut Command) {
    command.process_group(0);
}

#[cfg(not(unix))]
fn spawn_as_process_group_leader(_command: &mut Command) {}

/// An unspawned start command plus the metadata its caller needs after the fork.
///
/// `build_process_command`, `build_built_in_command` and
/// `build_container_command` return this so the caller can fork the child
/// under the entity write lock (recording the pid atomically with the spawn)
/// while still owning the runtime config temp file's cleanup and having a
/// human-readable command description for spawn-failure errors.
pub(super) struct SpawnCommand {
    pub(super) command: Command,
    pub(super) runtime_config_path: PathBuf,
    /// The scratch directory of the command of a container node (see
    /// [`ContainerScratch`]), which the caller removes when the process is
    /// over. `None` for a command that runs no container.
    pub(super) container_scratch: Option<PathBuf>,
    /// What the command runs (the joined `run_cmd`, or the Apptainer invocation),
    /// surfaced in the spawn-failure error so a bad `run_cmd` is identifiable.
    pub(super) description: String,
}

/// Builds the [`Command`] for a process node from its `run_cmd`, with
/// `PEPPY_RUNTIME_CONFIG` set as an env var and the process-group-leader flag
/// applied. Returns the unspawned command plus the path of the runtime config
/// temp file it wrote. The caller forks it under the entity write lock, so the
/// child's pid is recorded atomically with the spawn, and owns the temp file's
/// cleanup on spawn failure.
///
/// Used by [`super::entity::NodeEntity::prepare_and_spawn`] for process nodes.
/// The runtime config is written to a unique temp file under
/// `peppy_dirs.runtime_config_dir()` (see [`write_runtime_config_temp`]).
pub(super) fn build_process_command(
    config: &NodeConfig,
    working_dir: &Path,
    runtime_config_json5: &str,
    env_vars: &[(String, String)],
    log: &ActionLog,
    peppy_dirs: &PeppyDirs,
) -> std::io::Result<SpawnCommand> {
    let manifest = &config.manifest;
    let run_cmd = config
        .execution
        .run_cmd
        .as_ref()
        .ok_or_else(|| std::io::Error::other("node has no execution.run_cmd"))?;

    let Some((program, args)) = run_cmd.split_first() else {
        return Err(std::io::Error::other("run_cmd is empty"));
    };

    debug!(
        "Running node '{}:{}' with command: {} {:?} in dir {:?}",
        manifest.name.as_str(),
        manifest.tag,
        program,
        args,
        working_dir
    );

    // Force unbuffered stdout/stderr for Python nodes. Without this, Python
    // defaults to full buffering when stdout is a pipe, delaying log capture.
    let extra_env: Vec<(String, String)> = if config.execution.language == PeppygenLanguage::Python
    {
        vec![("PYTHONUNBUFFERED".to_owned(), "1".to_owned())]
    } else {
        Vec::new()
    };

    assemble_command(
        ProcessSpec {
            program: program.as_ref(),
            args,
            log_tag: "run_cmd",
            extra_env: &extra_env,
            description: run_cmd.join(" "),
        },
        working_dir,
        runtime_config_json5,
        env_vars,
        log,
        peppy_dirs,
    )
}

/// Builds the spawn command of a built-in node: `launch`'s executable and
/// arguments in `working_dir`, with the instance's environment and the
/// recipe's own entries, assembled the way [`build_process_command`]
/// assembles a `run_cmd`.
pub(super) fn build_built_in_command(
    launch: &super::entity::BuiltInLaunch,
    config: &NodeConfig,
    working_dir: &Path,
    runtime_config_json5: &str,
    env_vars: &[(String, String)],
    log: &ActionLog,
    peppy_dirs: &PeppyDirs,
) -> std::io::Result<SpawnCommand> {
    let manifest = &config.manifest;
    let description = std::iter::once(launch.executable.display().to_string())
        .chain(launch.args.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ");
    debug!(
        "Running built-in node '{}:{}' with command: {description} in dir {:?}",
        manifest.name.as_str(),
        manifest.tag,
        working_dir
    );

    assemble_command(
        ProcessSpec {
            program: launch.executable.as_os_str(),
            args: &launch.args,
            log_tag: "built_in",
            extra_env: &launch.env,
            description,
        },
        working_dir,
        runtime_config_json5,
        env_vars,
        log,
        peppy_dirs,
    )
}

/// What a process node runs, wherever it came from: the manifest's
/// `run_cmd` for a sourced node, the recipe for a built-in one.
struct ProcessSpec<'a> {
    program: &'a std::ffi::OsStr,
    args: &'a [String],
    /// The label of the command line's header in the node's log file.
    log_tag: &'a str,
    /// Environment entries beyond the instance's own, applied after them.
    extra_env: &'a [(String, String)],
    /// The command line as the spawn-failure error names it.
    description: String,
}

/// The daemon's spawn contract for a process node, written once for every
/// kind of process: the log header, the runtime config temp file, piped
/// stdio, process-group leadership, and an environment that holds the
/// runtime environment of this machine, the instance's environment, the
/// spec's, `PWD` and `PEPPY_RUNTIME_CONFIG`, and no other variable of the
/// daemon's environment.
fn assemble_command(
    spec: ProcessSpec<'_>,
    working_dir: &Path,
    runtime_config_json5: &str,
    env_vars: &[(String, String)],
    log: &ActionLog,
    peppy_dirs: &PeppyDirs,
) -> std::io::Result<SpawnCommand> {
    log.command(spec.log_tag, &spec.description, working_dir, &[]);

    let runtime_config_path = write_runtime_config_temp(peppy_dirs, runtime_config_json5)?;

    let mut command = Command::new(spec.program);
    command.current_dir(working_dir);
    command
        .args(spec.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Process-group leader so the daemon's shutdown can kill the node and any
    // descendants it spawns (a Python child, a shell wrapper) in one signal.
    spawn_as_process_group_leader(&mut command);
    run_isolated(
        command.as_std_mut(),
        &isolated_environment(
            env_vars
                .iter()
                .chain(spec.extra_env)
                .map(|(key, value)| (key.as_str(), value.as_str())),
        ),
    );
    // Set PWD to match the actual working directory so tools that read this
    // variable (e.g. capnproto's KJ) see a consistent value.
    command.env("PWD", working_dir);
    command.env(RUNTIME_CONFIG_VAR_NAME, &runtime_config_path);

    Ok(SpawnCommand {
        command,
        runtime_config_path,
        container_scratch: None,
        description: spec.description,
    })
}

/// Describes a bind mount for a container node.
struct ContainerBind {
    src: String,
    dest: Option<String>,
    opts: Option<String>,
}

impl ContainerBind {
    /// Whether the bind passes a host device through at its own path: a
    /// source under `/dev/` with no destination or the same one.
    fn is_device_passthrough(&self) -> bool {
        self.src.starts_with("/dev/") && self.dest.as_deref().is_none_or(|dest| dest == self.src)
    }
}

/// The directory, in the working directory of a container node, that the
/// container mounts over the data root: empty at the spawn, so the container
/// sees nothing of the data root but the files bound over it.
const DATA_ROOT_MASK_DIR: &str = ".peppy-data-root";

/// What a container node sees of the data root: an empty directory over it,
/// then, over that, its own working directory, runtime config and key file.
/// The data root holds the keys of every client of the daemon and the
/// machine certificate; a container sees its own key alone.
struct DataRootView<'a> {
    data_root: &'a Path,
    mask: PathBuf,
    working_dir: &'a Path,
    runtime_config: &'a Path,
    credential: &'a Path,
}

impl<'a> DataRootView<'a> {
    fn new(
        data_root: &'a Path,
        working_dir: &'a Path,
        runtime_config: &'a Path,
        credential: &'a Path,
    ) -> Self {
        Self {
            data_root,
            mask: working_dir.join(DATA_ROOT_MASK_DIR),
            working_dir,
            runtime_config,
            credential,
        }
    }

    /// The binds of the view, in the order the container mounts them: the
    /// empty directory over the data root first, so the binds after it go
    /// over it.
    fn binds(&self) -> Vec<ContainerBind> {
        let at_its_path = |path: &Path| ContainerBind {
            src: path.to_string_lossy().into_owned(),
            dest: None,
            opts: None,
        };
        vec![
            ContainerBind {
                src: self.mask.to_string_lossy().into_owned(),
                dest: Some(self.data_root.to_string_lossy().into_owned()),
                opts: None,
            },
            at_its_path(self.working_dir),
            at_its_path(self.runtime_config),
            at_its_path(self.credential),
        ]
    }
}

/// The binds of the mounts that the node declares (format
/// `host[:container[:opts]]`), which the container mounts after the view of
/// the data root.
fn node_mount_binds(mount_paths: &[String]) -> Vec<ContainerBind> {
    mount_paths
        .iter()
        .map(|m| {
            let parts: Vec<&str> = m.splitn(3, ':').collect();
            match parts.len() {
                1 => ContainerBind {
                    src: parts[0].into(),
                    dest: None,
                    opts: None,
                },
                2 => ContainerBind {
                    src: parts[0].into(),
                    dest: Some(parts[1].into()),
                    opts: None,
                },
                _ => ContainerBind {
                    src: parts[0].into(),
                    dest: Some(parts[1].into()),
                    opts: Some(parts[2].into()),
                },
            }
        })
        .collect()
}

/// Inputs for [`build_container_command`].
pub(super) struct SpawnContainerInputs<'a> {
    pub sif_path: &'a Path,
    pub working_dir: &'a Path,
    /// Unique, filesystem-safe identity of this instance. Used as the guest
    /// PGID key (via `cancel_pgid`) so the daemon can SIGKILL the in-VM workload
    /// on macOS teardown. Must match the key the teardown path passes to
    /// `kill_guest_process_group`.
    pub instance_id: &'a str,
    pub runtime_config_json5: &'a str,
    /// The key file of this start, which the container sees alone of the
    /// credentials of the daemon.
    pub credential: &'a Path,
    pub env_vars: &'a [(String, String)],
    pub mount_paths: &'a [String],
    pub apptainer_run_extra_args: &'a [String],
    pub lima_shell_extra_args: &'a [String],
    /// The run log and the feedback channel of the run.
    pub announcer: &'a Announcer,
    pub peppy_dirs: &'a PeppyDirs,
}

/// Builds the Apptainer-runtime [`Command`] for a container node. Runs all the
/// async/expensive setup (Apptainer/Lima init, host mounts, command
/// construction) but NOT the spawn.
///
/// Returns the unspawned tokio [`Command`] (stdout/stderr piped, process-group
/// leader flag applied) plus the path of the written runtime config temp file.
/// The caller forks it under the entity write lock, so the child's pid is
/// recorded atomically with the spawn, and owns the temp file's cleanup on spawn
/// failure.
pub(super) async fn build_container_command(
    inputs: SpawnContainerInputs<'_>,
) -> std::io::Result<SpawnCommand> {
    let SpawnContainerInputs {
        sif_path,
        working_dir,
        instance_id,
        runtime_config_json5,
        credential,
        env_vars,
        mount_paths,
        apptainer_run_extra_args,
        lima_shell_extra_args,
        announcer,
        peppy_dirs,
    } = inputs;
    // Apptainer initialization is expensive (it may bootstrap a Lima VM on
    // macOS). Run it on a blocking pool so the tokio runtime isn't stalled.
    let mut apptainer = tokio::task::spawn_blocking(containers::Apptainer::new)
        .await
        .map_err(|e| std::io::Error::other(format!("Apptainer init task failed: {e}")))?
        .map_err(|e| {
            std::io::Error::other(format!("Failed to initialize Apptainer runtime: {e}"))
        })?;

    let runtime_config_path = write_runtime_config_temp(peppy_dirs, runtime_config_json5)?;
    // Guard that deletes `runtime_config_path` on any early return between
    // here and the successful spawn. On success we `defuse()` it so that
    // ownership of the temp file transfers to `StartedInstanceCtx`, which
    // already removes it during instance teardown.
    let mut runtime_config_guard = TempFileGuard::new(runtime_config_path.clone());

    // The scratch directory of this start. The guard removes it on any early
    // return between here and the successful spawn; on success the caller
    // owns it with the other files of the spawn.
    let container_scratch = ContainerScratch::create(peppy_dirs)?;

    let sif_str = sif_path
        .to_str()
        .ok_or_else(|| std::io::Error::other("SIF path is not valid UTF-8"))?;

    // The view of the data root that the container gets, then the mounts
    // that its node declares. The directory over the data root is empty at
    // each spawn: the container runtime writes the mount points of the files
    // bound over it into it.
    let view = DataRootView::new(
        peppy_dirs.root(),
        working_dir,
        &runtime_config_path,
        credential,
    );
    if view.mask.exists() {
        std::fs::remove_dir_all(&view.mask)?;
    }
    std::fs::create_dir_all(&view.mask)?;
    let view_binds = view.binds();
    let node_binds = node_mount_binds(mount_paths);

    // Ensure the sources of the mounts of the node exist on the host. The
    // files of the view exist already.
    //
    // Behaviour:
    //   - If the path already exists, leave it alone (it may be a file,
    //     device, socket, or directory; we must not touch it).
    //   - If the path is under a device/virtual filesystem (`/dev`, `/proc`,
    //     `/sys`), accept it; those nodes are created by the kernel and
    //     may not exist on the host running the daemon.
    //   - Otherwise, `mkdir -p` the source so node-owned scratch / output
    //     directories Just Work, and emit a loud warning to the per-instance
    //     start log for every auto-create: a silent mkdir would turn a file
    //     bind typo into an empty directory that nobody notices.
    ensure_bind_sources(&node_binds, announcer)?;

    // Ensure host paths outside $HOME are accessible in the Lima VM. The
    // peppy data root is always included: the SIF image and every file of
    // the view live under it, and it sits outside `$HOME` when `PEPPY_HOME`
    // puts it there.
    // `ensure_host_mounts` filters home-relative paths and is a no-op on the
    // native (Linux) backend. Runs on the blocking pool because a first-time
    // mount registration restarts the Lima VM.
    let peppy_root = peppy_dirs
        .root()
        .to_str()
        .ok_or_else(|| std::io::Error::other("peppy root path is not valid UTF-8"))?
        .to_owned();
    let mut src_paths: Vec<String> = vec![peppy_root];
    src_paths.extend(node_binds.iter().map(|b| b.src.clone()));
    let apptainer = tokio::task::spawn_blocking(move || {
        let refs: Vec<&str> = src_paths.iter().map(String::as_str).collect();
        apptainer.ensure_host_mounts(&refs).map(|()| apptainer)
    })
    .await
    .map_err(|e| std::io::Error::other(format!("Host mount registration task failed: {e}")))?
    .map_err(|e| std::io::Error::other(format!("Failed to ensure host mounts: {e}")))?;

    // Build apptainer run command. Environment variables are passed into the
    // container via --env flags (not host-side process env) so they are
    // visible inside the container.
    //
    // `cancel_pgid` records the in-VM workload's process group under a guest-native
    // file keyed by this instance id, so the daemon's teardown can SIGKILL the
    // whole guest group via `kill_guest_process_group` (same key). A no-op on the
    // native backend (Linux), where the host group kill already reaches the
    // shared-namespace container directly.
    // `clean_env`: the node must not inherit the daemon's process environment.
    // Its parameters arrive via the explicit `--env` vars below (chiefly
    // PEPPY_RUNTIME_CONFIG); inheriting the daemon env leaks secrets into the
    // node and, worse, a host var with a shell-invalid name silently breaks
    // apptainer's env-injection script and drops PEPPY_RUNTIME_CONFIG, making
    // the node fall back to standalone defaults. See `ApptainerCommand::clean_env`.
    // `working_dir` goes through the facade: on Linux it becomes the child's
    // `current_dir`; under Lima the facade `cd`s inside the guest (aborting if
    // the directory is not mounted) instead of relying on `limactl shell`'s
    // silent, canonicalizing host-cwd propagation.
    // `scratch_dir`: where apptainer unpacks the image when it does not mount
    // it. The daemon removes it when the process is over, because apptainer
    // leaves the unpacked image of a container that is killed.
    let mut apptainer_cmd = apptainer
        .run(sif_str)
        .working_dir(working_dir)
        .scratch_dir(container_scratch.path())
        .cancel_pgid(instance_id)
        .clean_env();
    for arg in apptainer_run_extra_args {
        apptainer_cmd = apptainer_cmd.raw_flag(arg);
    }
    apptainer_cmd = apptainer_cmd.lima_shell_extra_args(lima_shell_extra_args);
    // Each variable rides the apptainer process environment under the
    // `APPTAINERENV_` prefix, which carries a value whole. See
    // `ApptainerCommand::apptainer_env`.
    for (key, value) in container_environment(env_vars) {
        // Apptainer manages HOME itself and refuses to have it overridden.
        if key.eq_ignore_ascii_case("HOME") {
            continue;
        }
        apptainer_cmd = apptainer_cmd.apptainer_env(&key, &value);
    }
    let runtime_config_str = runtime_config_path
        .to_str()
        .ok_or_else(|| std::io::Error::other("runtime config path is not valid UTF-8"))?;
    apptainer_cmd = apptainer_cmd.apptainer_env(RUNTIME_CONFIG_VAR_NAME, runtime_config_str);

    // Add all bind mounts: the view of the data root, then the mounts of the
    // node.
    // Device passthrough mounts are skipped: Apptainer applies `nodev` to
    // --bind mounts which blocks device-node access. Host devices are
    // already available inside the container via `mount dev = yes` in
    // apptainer.conf. Remapped device mounts (e.g.
    // /dev/video0:/dev/my_video0) still need an explicit --bind.
    for bind in view_binds.iter().chain(&node_binds) {
        if bind.is_device_passthrough() {
            continue;
        }
        apptainer_cmd = apptainer_cmd.bind(&bind.src, bind.dest.as_deref(), bind.opts.as_deref());
    }

    let bind_mounts_str = format!("[{}]", mount_paths.join(", "));
    announcer.log().command(
        "apptainer run",
        &sif_path.display().to_string(),
        working_dir,
        &[("bind_mounts", &bind_mounts_str)],
    );

    // Get the fully-built std::process::Command from the Apptainer facade,
    // then convert to tokio::process::Command for async stdio piping.
    let std_cmd = apptainer_cmd
        .into_std_command()
        .map_err(|e| std::io::Error::other(format!("Failed to build apptainer command: {e}")))?;

    // The facade set the standard input: the null device, or under Lima
    // the pipe that carries the environment of the node to the guest.
    let mut command = Command::from(std_cmd);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    // Process-group leader, like the process-node path. On Linux (native
    // apptainer, shared namespace) the host group kill reaches the container's
    // processes directly. On macOS the workload runs inside the Lima VM, so a
    // host group kill only reaches the `limactl` client; the in-VM group is
    // killed separately by the daemon's teardown via `kill_guest_process_group`
    // (keyed by this instance's `cancel_pgid` above).
    spawn_as_process_group_leader(&mut command);

    // The runtime config temp file now belongs to the caller, which transfers
    // it to `StartedInstanceCtx` on a successful spawn or cleans it up if the
    // fork fails. Defuse so the build-time guard doesn't delete it on return.
    runtime_config_guard.defuse();
    Ok(SpawnCommand {
        command,
        runtime_config_path,
        container_scratch: Some(container_scratch.keep()),
        description: format!("apptainer run {}", sif_path.display()),
    })
}

/// Makes every bind mount source usable by the container runtime, announcing
/// the ones it had to create.
///
/// [`containers::ensure_bind_source`] decides what to touch; this adds the
/// reporting. An auto-create goes to the daemon `tracing` log and, through
/// `announcer`, to the run log of the instance and onto its feedback channel
/// as a Warning-stream line, so an auto-created directory stays visible to
/// the operator.
///
/// Returns the underlying `io::Error` (with the offending path embedded in
/// the message) if a source is missing and cannot be created.
fn ensure_bind_sources(binds: &[ContainerBind], announcer: &Announcer) -> std::io::Result<()> {
    for bind in binds {
        if !containers::ensure_bind_source(Path::new(&bind.src))? {
            continue;
        }
        let warning = containers::auto_created_warning(&bind.src);
        warn!("{}", warning);
        announcer.warning(warning);
    }
    Ok(())
}

/// Drop guard that removes a temp file unless explicitly defused. Used by
/// the start steps to make sure a freshly-written `runtime_config_*.json5`,
/// or the key file of a start, is cleaned up if any later step fails before
/// ownership can be transferred to `StartedInstanceCtx`.
pub(super) struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    pub(super) fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    pub(super) fn defuse(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// How long the end of a start waits for the output readers of an instance
/// it killed, once the process group is dead, on the time of its stack. A
/// reader ends when every process that holds its pipe has exited; a process
/// that left the group (a `setsid` daemon, say) can hold it open past the
/// kill, and the readers it keeps are aborted at the end of this budget.
pub const OUTPUT_READER_JOIN_BUDGET: Duration = Duration::from_secs(2);

/// Kills the process group of a child, reaps it, drains its output readers
/// (so the stderr buffer flushes), and returns a formatted error string with
/// a stderr tail.
///
/// Used by [`super::entity::NodeEntity::abort_started`]. The child is the
/// leader of its process group, so the group kill reaches every process it
/// forked that stayed in the group. The reader handles are joined within
/// [`OUTPUT_READER_JOIN_BUDGET`] on `time`, so the stderr buffer holds every
/// line the group wrote before it was killed.
pub(super) async fn kill_and_collect_error(
    mut child: Child,
    group: ProcessGroup,
    instance_id_str: &str,
    error: &str,
    stderr_buffer: StderrTail,
    mut output_reader_handles: Vec<JoinHandle<std::io::Result<()>>>,
    time: &TimeSource,
) -> String {
    // By the pid recorded at spawn: a probe that saw the process exit has
    // reaped the leader, and the group lives on while it forked anything. A
    // container's group inside the macOS VM goes with it.
    group.force_kill(instance_id_str).await;
    if let Err(kill_err) = child.kill().await {
        debug!(
            "Failed to kill process for node instance '{}': {}",
            instance_id_str, kill_err
        );
    }

    let _ = child.wait().await;

    // Drain any remaining output that was already in-flight so error reporting is stable.
    // We intentionally ignore join errors so we don't mask the actual node start failure.
    join_output_readers(instance_id_str, &mut output_reader_handles, time).await;

    let stderr_output = stderr_buffer.lines().join("\n");
    if stderr_output.is_empty() {
        return error.to_string();
    }

    debug!(
        "Node instance '{}' stderr (tail): {}",
        instance_id_str, stderr_output
    );
    format!("{error}{STDERR_TAIL_HEADER}{stderr_output}")
}

/// Joins the output readers of a killed instance within
/// [`OUTPUT_READER_JOIN_BUDGET`] on `time`, then aborts the ones a surviving
/// process still keeps open.
async fn join_output_readers(
    instance_id_str: &str,
    handles: &mut [JoinHandle<std::io::Result<()>>],
    time: &TimeSource,
) {
    let joined = time
        .timeout(
            OUTPUT_READER_JOIN_BUDGET,
            futures::future::join_all(handles.iter_mut()),
        )
        .await;
    if joined.is_some() {
        return;
    }
    debug!(
        "Output of node instance '{instance_id_str}' is still open {OUTPUT_READER_JOIN_BUDGET:?} \
         after its process group was killed; a process outside the group holds it"
    );
    for handle in handles.iter() {
        handle.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action_log::test_support::scratch_log;
    use crate::build_io::{
        FeedbackLine, FeedbackStream, OutputReaderHooks, spawn_output_reader_async,
    };
    use log_export::{Iostream, LogExporter, LogKind};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::mpsc;

    /// An announcer whose run log is in `dir`, with the receiving end of its
    /// feedback channel.
    fn announcer_in(dir: &Path) -> (Announcer, mpsc::UnboundedReceiver<FeedbackLine>) {
        let log = ActionLog::create(dir, "run.log", LogKind::Run, LogExporter::disabled())
            .expect("create the run log");
        let (tx, rx) = mpsc::unbounded_channel();
        (Announcer::new(log, tx), rx)
    }

    #[test]
    fn ensure_bind_sources_leaves_existing_paths_alone() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let log_dir = tempfile::tempdir().expect("log dir");
        let (announcer, mut rx) = announcer_in(log_dir.path());
        let binds = vec![ContainerBind {
            src: tmp.path().to_string_lossy().into_owned(),
            dest: None,
            opts: None,
        }];
        ensure_bind_sources(&binds, &announcer).expect("existing dir should be accepted");
        assert!(rx.try_recv().is_err(), "no warning should be sent");
        let log_contents = std::fs::read_to_string(announcer.log().path()).expect("read log");
        assert!(
            !log_contents.contains("auto-created"),
            "no warning expected on happy path, got: {log_contents}"
        );
    }

    #[test]
    fn ensure_bind_sources_creates_missing_dir_and_warns() {
        let parent = tempfile::tempdir().expect("tempdir");
        let target = parent.path().join("scratch").join("nested");
        assert!(!target.exists());
        let log_dir = tempfile::tempdir().expect("log dir");
        let (announcer, mut rx) = announcer_in(log_dir.path());
        let binds = vec![ContainerBind {
            src: target.to_string_lossy().into_owned(),
            dest: None,
            opts: None,
        }];

        ensure_bind_sources(&binds, &announcer).expect("missing dir should be auto-created");

        assert!(target.is_dir(), "target dir must have been created");
        let log_contents = std::fs::read_to_string(announcer.log().path()).expect("read log");
        assert!(
            log_contents.contains("auto-created missing bind mount source:"),
            "warning line missing from feedback log, got: {log_contents}"
        );
        assert!(
            log_contents.contains(target.to_string_lossy().as_ref()),
            "warning should mention the offending path, got: {log_contents}"
        );
        // The warning must also be pushed onto the feedback channel as a
        // Warning-stream line so launch forwarders can route it to a
        // high-visibility sink.
        let received = rx
            .try_recv()
            .expect("warning should be pushed to feedback channel");
        assert_eq!(received.stream, FeedbackStream::Warning);
        assert!(
            received
                .line
                .contains("auto-created missing bind mount source:")
        );
        assert!(received.line.contains(target.to_string_lossy().as_ref()));
        assert!(rx.try_recv().is_err(), "exactly one warning expected");
    }

    /// A source that cannot be created stops the start rather than being
    /// warned about: there is nothing to bind. What the failure says is
    /// [`containers::ensure_bind_source`]'s to define; what matters here is
    /// that it reaches the caller instead of being swallowed into a warning.
    #[cfg(unix)]
    #[test]
    fn ensure_bind_sources_propagates_a_failed_auto_create() {
        let parent = tempfile::tempdir().expect("tempdir");
        let target = parent.path().join("bind_source");
        std::os::unix::fs::symlink(parent.path().join("no_such_target"), &target)
            .expect("plant a dangling symlink");

        let log_dir = tempfile::tempdir().expect("log dir");
        let (announcer, mut rx) = announcer_in(log_dir.path());
        let binds = vec![ContainerBind {
            src: target.to_string_lossy().into_owned(),
            dest: None,
            opts: None,
        }];

        let error = ensure_bind_sources(&binds, &announcer)
            .expect_err("an uncreatable source must fail the start");
        assert!(
            error
                .to_string()
                .contains(target.to_string_lossy().as_ref()),
            "error must name the offending path, got: {error}"
        );
        assert!(
            rx.try_recv().is_err(),
            "a source that was never created must not be announced as one"
        );
    }

    #[test]
    fn device_passthrough_is_a_dev_source_bound_at_its_own_path() {
        let cases = [
            ("/dev/ttyUSB0", None, None, true),
            ("/dev/video0", Some("/dev/video0"), None, true),
            ("/dev/video0", Some("/dev/video0"), Some("ro"), true),
            ("/dev/video0", Some("/dev/my_video0"), None, false),
            ("/data/input", None, None, false),
            ("/data/input", Some("/data/input"), None, false),
            ("/devices", None, None, false),
        ];
        for (src, dest, opts, expected) in cases {
            let bind = ContainerBind {
                src: src.to_owned(),
                dest: dest.map(str::to_owned),
                opts: opts.map(str::to_owned),
            };
            assert_eq!(
                bind.is_device_passthrough(),
                expected,
                "src {src}, dest {dest:?}, opts {opts:?}"
            );
        }
    }

    /// Output reader hooks that ignore every event.
    struct NoOpHooks;

    impl OutputReaderHooks for NoOpHooks {}

    /// Kills a `sleep` child, spawned as the leader of its process group as a
    /// start spawns it, through `kill_and_collect_error`, whose stderr reader
    /// read `stderr`, and returns the error it reports.
    async fn collect_error_after_stderr(stderr: &[u8]) -> String {
        let mut command = Command::new("sleep");
        command.arg("5");
        spawn_as_process_group_leader(&mut command);
        let child = command.spawn().expect("spawn sleep");
        let group = ProcessGroup {
            pid: child.id().expect("the child has a pid"),
            is_container: false,
        };
        let stderr_buffer = StderrTail::new();
        let (feedback_tx, _feedback_rx) = mpsc::unbounded_channel();
        let reader = spawn_output_reader_async(
            std::io::Cursor::new(stderr.to_vec()),
            feedback_tx,
            Arc::new(AtomicBool::new(true)),
            Arc::new(NoOpHooks),
            Iostream::Stderr,
            Some(stderr_buffer.clone()),
            scratch_log(),
        );
        kill_and_collect_error(
            child,
            group,
            "sensor_inst",
            "failed",
            stderr_buffer,
            vec![reader],
            &TimeSource::System,
        )
        .await
    }

    /// The error quotes the stderr tail after its header, and is the error
    /// alone when the child printed nothing on stderr. The paused clock keeps
    /// the reader join budget from running out before a slow host schedules
    /// the reader.
    #[tokio::test(start_paused = true)]
    async fn kill_and_collect_error_quotes_the_stderr_tail() {
        let cases: [(&[u8], String); 3] = [
            (b"", "failed".to_owned()),
            (b"boom\n", format!("failed{STDERR_TAIL_HEADER}boom")),
            (b"one\ntwo\n", format!("failed{STDERR_TAIL_HEADER}one\ntwo")),
        ];
        for (stderr, expected) in cases {
            assert_eq!(
                collect_error_after_stderr(stderr).await,
                expected,
                "stderr {stderr:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_runtime_config_file_is_read_by_the_user_of_the_daemon_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let path = write_runtime_config_temp(&PeppyDirs::new(root.path()), "{}").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn the_view_of_the_data_root_masks_it_then_binds_the_files_of_the_instance_over_it() {
        let view = DataRootView::new(
            Path::new("/home/user/.peppy"),
            Path::new("/home/user/.peppy/instances/arm_inst"),
            Path::new("/home/user/.peppy/runtime/runtime_config_99_0.json5"),
            Path::new("/home/user/.peppy/credentials/instances/arm_inst_3.key"),
        );
        let binds: Vec<(String, Option<String>)> = view
            .binds()
            .into_iter()
            .map(|bind| (bind.src, bind.dest))
            .collect();
        assert_eq!(
            binds,
            vec![
                (
                    "/home/user/.peppy/instances/arm_inst/.peppy-data-root".to_owned(),
                    Some("/home/user/.peppy".to_owned())
                ),
                ("/home/user/.peppy/instances/arm_inst".to_owned(), None),
                (
                    "/home/user/.peppy/runtime/runtime_config_99_0.json5".to_owned(),
                    None
                ),
                (
                    "/home/user/.peppy/credentials/instances/arm_inst_3.key".to_owned(),
                    None
                ),
            ],
            "the empty directory over the data root comes first, so the files go over it"
        );
    }

    #[test]
    fn node_mount_binds_read_each_form_of_a_mount() {
        let user_mounts = vec![
            "/data/input:/container/input:ro".to_string(),
            "/dev/ttyUSB0".to_string(),
        ];

        let binds = node_mount_binds(&user_mounts);

        assert_eq!(binds.len(), 2);
        assert_eq!(binds[0].src, "/data/input");
        assert_eq!(binds[0].dest.as_deref(), Some("/container/input"));
        assert_eq!(binds[0].opts.as_deref(), Some("ro"));
        assert_eq!(binds[1].src, "/dev/ttyUSB0");
        assert!(binds[1].dest.is_none());
        assert!(binds[1].opts.is_none());
    }

    /// Sends on its channel when the task that owns it is dropped, so a test
    /// can await the abort of a task it no longer holds.
    struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            if let Some(signal) = self.0.take() {
                let _ = signal.send(());
            }
        }
    }

    /// A reader that a process outside the killed group keeps open never
    /// ends: the end of the start aborts it once its budget runs out, on the
    /// paused clock, and still answers the failure.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn the_end_of_a_start_aborts_the_readers_a_process_outside_the_group_keeps_open() {
        let mut command = Command::new("true");
        spawn_as_process_group_leader(&mut command);
        let child = command.spawn().expect("spawn `true`");
        let group = ProcessGroup {
            pid: child.id().expect("the child has a pid"),
            is_container: false,
        };

        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let held_open = tokio::spawn(async move {
            let _signal = DropSignal(Some(dropped_tx));
            std::future::pending::<std::io::Result<()>>().await
        });
        let stderr = StderrTail::new();
        stderr.push("last words");

        let message = kill_and_collect_error(
            child,
            group,
            "inst",
            "the start gave up",
            stderr,
            vec![held_open],
            &TimeSource::System,
        )
        .await;

        assert_eq!(
            message,
            format!("the start gave up{STDERR_TAIL_HEADER}last words")
        );
        tokio::time::timeout(Duration::from_mins(1), dropped_rx)
            .await
            .expect("the reader a process keeps open must be aborted")
            .expect("the reader's future is dropped on abort");
    }
}
