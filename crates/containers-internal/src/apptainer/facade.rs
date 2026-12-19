use super::super::error::{Error, Result};
use super::absent_bind_paths::{AbsentBindPaths, NO_MOUNT_FLAG};
#[cfg(target_os = "linux")]
use super::image_files::{ImageFiles, UnpackedImages};
use super::l4t_manifest::{self, L4T_MANIFEST_DIR, NVLIBLIST_PATH, NvliblistSync};
use super::lima;
use super::registry_auth::{APPTAINER_AUTH_FILE_ENV, RegistryAuth};
#[cfg(target_os = "linux")]
use super::root_user_namespace::{ImageCommand, UserNamespace};
#[cfg(target_os = "linux")]
use super::system_programs::{AND_THEN, FailureSeverity, InstallSteps, Privilege, SystemPrograms};
#[cfg(target_os = "linux")]
use super::unprivileged_user_namespace::{self, UnprivilegedUserNamespace};
use core_node_api::encoding::ArtifactPlatform;
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Serializes Lima VM initialization to prevent concurrent boot/sync races.
///
/// Multiple `Apptainer::new()` calls (e.g. from parallel test threads) would
/// otherwise race on `limactl start` and the guest apptainer tar sync,
/// corrupting the guest installation.
static LIMA_INIT: Mutex<()> = Mutex::new(());

/// Lima hostname that resolves to the macOS host IP from inside the guest VM.
const LIMA_HOST_GATEWAY: &str = "host.lima.internal";

/// Apptainer's env spelling of its hidden `--tmpdir` flag.
const APPTAINER_TMPDIR_ENV: &str = "APPTAINER_TMPDIR";

/// The prefixes of the variables that configure the container runtime
/// itself: its cache, its scratch directory, its registry credentials.
const CONTAINER_RUNTIME_SETTING_PREFIXES: [&str; 2] = ["APPTAINER_", "SINGULARITY_"];

/// What apptainer gets of `environment`, the environment of the daemon: the
/// runtime environment of the machine and the settings of the container
/// runtime, in that order.
///
/// Apptainer runs the `%post` of a build with its own environment, and gives
/// a container each variable it holds under the `APPTAINERENV_` or
/// `SINGULARITYENV_` prefix. So a variable that is neither part of the
/// runtime environment nor a setting of the container runtime would reach
/// the build steps of a node, and a prefixed one the node itself: apptainer
/// gets none of them.
pub(super) fn container_runtime_environment(
    environment: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    let (settings, others): (Vec<_>, Vec<_>) = environment.into_iter().partition(|(name, _)| {
        name.to_str().is_some_and(|name| {
            CONTAINER_RUNTIME_SETTING_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
        })
    });
    daemon_config::env::runtime_environment_of(others)
        .into_iter()
        .chain(settings)
        .collect()
}

/// The flag that binds the host's NVIDIA driver into a container.
const NV_FLAG: &str = "--nv";

/// The flags that contain a container: apptainer then binds `/etc/hosts` and
/// `/etc/localtime` of the host into it, and not the `bind path` entries of
/// its configuration.
const CONTAIN_FLAGS: [&str; 2] = ["--contain", "--containall"];

/// The short forms of [`CONTAIN_FLAGS`].
const CONTAIN_SHORT_FLAGS: [&str; 2] = ["-c", "-C"];

/// The `apptainer build` flag whose value apptainer passes on to `mksquashfs`.
const MKSQUASHFS_ARGS_FLAG: &str = "--mksquashfs-args";

/// The compression of the squashfs of every image [`Apptainer::build`] packs.
/// zstd at level 3 packs a node image about ten times faster than gzip,
/// apptainer's default, at the same size: an 850 MB Rust node image takes 5 s
/// instead of 35 s on 14 cores. The bundled `squashfuse_ll` that mounts the
/// image at run time reads zstd, and so does every `mksquashfs` of
/// squashfs-tools 4.4 or later. For a root daemon apptainer mounts the image
/// with the kernel, and not every kernel reads zstd: see
/// `root_user_namespace`, whose `COMPRESSION_OF_BUILT_IMAGES` names the same
/// compression.
pub(crate) const SQUASHFS_COMPRESSION: &str = "-comp zstd -Xcompression-level 3";

/// Whether `flags` turn on apptainer's `--nv`.
fn passes_nv(flags: &[String]) -> bool {
    passes_bool_flag(flags, NV_FLAG)
}

/// Whether `flags` contain the container of their command. A short form
/// counts when it stands alone, and not in a group of short flags.
pub(crate) fn passes_contain(flags: &[String]) -> bool {
    CONTAIN_FLAGS
        .into_iter()
        .any(|name| passes_bool_flag(flags, name))
        || flags
            .iter()
            .any(|flag| CONTAIN_SHORT_FLAGS.contains(&flag.as_str()))
}

/// Whether `flags` turn on the boolean flag `name` of apptainer, such as
/// `--nv`. As in apptainer's flag parser, the flag is `<name>` or
/// `<name>=<bool>`, and the last one wins.
fn passes_bool_flag(flags: &[String], name: &str) -> bool {
    flags
        .iter()
        .rev()
        .find_map(|flag| bool_flag_value(flag, name))
        .unwrap_or(false)
}

/// The value that `flag` gives the boolean flag `name`, or `None` when it is
/// another flag. The values read as true are the ones apptainer's flag parser
/// reads as true.
fn bool_flag_value(flag: &str, name: &str) -> Option<bool> {
    if flag == name {
        return Some(true);
    }
    let value = flag.strip_prefix(name)?.strip_prefix('=')?;
    Some(matches!(value, "1" | "t" | "T" | "true" | "TRUE" | "True"))
}

/// Scratch directory handed to apptainer as its `--tmpdir`, for a command
/// that has no scratch directory of its own (see
/// [`ApptainerCommand::scratch_dir`]).
///
/// Apptainer `unsquashfs`-extracts the entire rootfs of an image into its
/// `--tmpdir` ("Converting SIF file to temporary sandbox...") in two cases:
/// when peppy asks for it (see [`image_files`](super::image_files)), and
/// when it cannot FUSE-mount the squashfs partition of the image. peppy
/// bundles `squashfuse_ll`, so the second case needs a host with no
/// `/dev/fuse`. Apptainer's own default (`/tmp`) is the worst possible place
/// for the extraction: on a distro that backs `/tmp` with tmpfs under a
/// systemd per-user quota, extracting several node images fails with "Disk
/// quota exceeded" partway through a stack launch. Rooting it in the peppy
/// tree puts it on real storage sized like the rest of peppy's data.
fn apptainer_scratch_dir() -> PathBuf {
    daemon_config::consts::PeppyDirs::default()
        .tmp_dir()
        .join("apptainer")
}

/// Creates the scratch directory and confirms this process can actually write
/// into it.
///
/// The write probe is not redundant with the creation: `create_dir_all`
/// succeeds on a directory that already exists whatever its mode, so a scratch
/// dir left behind non-writable (typically one created while the daemon ran
/// under `sudo`, so owned by root) passes creation and only
/// fails later, inside apptainer, as an opaque `MkdirTemp` error on the extract
/// fallback. Probing here surfaces it at construction, named and pointed at the
/// offending path. The probe is a file rather than a directory (which would
/// mirror apptainer's own `os.MkdirTemp` more closely) because it needs the
/// same `w`+`x` bits on the parent.
///
/// The probe name is unique per call, not merely per process: several threads
/// can build an `Apptainer` at once (the unit tests do), and a name keyed only
/// on the pid has them all probing one shared path, where the first
/// `remove_file` to land leaves the others failing `ENOENT` on a scratch
/// directory that is perfectly writable. For the same reason a probe that has
/// already vanished is not an error: the `create` is what proves writability,
/// and the `remove` only keeps apptainer's `--tmpdir` free of litter.
pub(crate) fn prepare_scratch_dir(tmp_dir: &Path) -> Result<()> {
    static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

    let probe = tmp_dir.join(format!(
        ".peppy-scratch-probe-{}-{}",
        std::process::id(),
        PROBE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(tmp_dir)
        .and_then(|()| std::fs::File::create(&probe))
        .and_then(|_| match std::fs::remove_file(&probe) {
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        })
        .map_err(|source| Error::ScratchDirUnavailable {
            path: tmp_dir.display().to_string(),
            source,
        })
}

/// Returns `true` if the string looks like a URI reference (e.g. `docker://...`, `library://...`)
/// rather than a filesystem path.
pub(crate) fn is_uri(s: &str) -> bool {
    s.contains("://")
}

/// The execution backend: how apptainer commands are actually invoked.
#[derive(Debug)]
pub(crate) enum Backend {
    /// Linux: run apptainer directly on the host.
    Native {
        apptainer_bin: PathBuf,
        /// Host-side scratch directory exported as `APPTAINER_TMPDIR`; see
        /// [`apptainer_scratch_dir`]. The Lima backend has no counterpart: its
        /// commands run over `limactl shell`, which does not carry the host
        /// environment into the guest, and the guest's own `/tmp` is ordinary
        /// disk-backed storage inside the VM rather than a quota-limited tmpfs.
        tmp_dir: PathBuf,
        /// The registry auth file apptainer would read, and the sanitized
        /// copy it reads instead; see [`registry_auth`](super::registry_auth).
        /// The Lima backend has no counterpart: apptainer runs inside the
        /// guest, where it reads the guest user's auth files, not this host's.
        registry_auth: RegistryAuth,
        /// Directory of the host's NVIDIA L4T container manifest, whose shared
        /// libraries a `--nv` command gets; see
        /// [`l4t_manifest`]. The Lima backend has no
        /// counterpart: its guest is a VM on a Mac, never a Jetson.
        l4t_manifest_dir: PathBuf,
        /// Which `run` and which `exec` ask apptainer for a user namespace;
        /// see [`root_user_namespace`](super::root_user_namespace). The Lima
        /// backend has no counterpart: the user of its guest is not root, so
        /// apptainer uses a user namespace there on its own.
        #[cfg(target_os = "linux")]
        user_namespace: UserNamespace,
        /// Which `run` and which `exec` ask apptainer to unpack the image;
        /// see [`image_files`](super::image_files). The Lima backend has no
        /// counterpart: no directory that a container of its guest writes to
        /// is on overlayfs.
        #[cfg(target_os = "linux")]
        unpacked_images: UnpackedImages,
        /// Looks for the programs of the distribution that a container build
        /// of the user of this daemon runs; see
        /// [`system_programs`](super::system_programs). Each build calls it,
        /// so a build finds a package that was installed after the start of
        /// the daemon. The Lima backend has no counterpart: its builds run
        /// the programs of the guest.
        #[cfg(target_os = "linux")]
        system_programs: fn() -> SystemPrograms,
        /// The destinations of the binds of apptainer that a `run` or an
        /// `exec` skips, because this host does not have their source; see
        /// [`absent_bind_paths`](super::absent_bind_paths). The Lima backend
        /// has no counterpart: the sources are in its guest, an Ubuntu system
        /// that has them.
        absent_bind_paths: AbsentBindPaths,
    },
    /// macOS, and a build for another architecture: route commands through
    /// a Lima VM.
    Lima {
        /// Path to `bin/apptainer` used for invocation (guest-side inside the VM).
        apptainer_bin: PathBuf,
        /// Path to the bundled `limactl` binary.
        limactl_path: PathBuf,
        /// `LIMA_HOME` directory for VM instance data.
        lima_home: PathBuf,
        /// The VM the commands run in.
        vm: lima::LimaVm,
    },
}

/// Handle for the Apptainer container runtime.
///
/// Apptainer is installed as a portable, relocatable directory tree (created by
/// `install.sh`) rather than a single binary. This type resolves
/// the installation directory and provides command-builder methods for common
/// apptainer operations.
///
/// On macOS, commands are transparently routed through a bundled Lima VM since
/// apptainer is Linux-only. The host-side installation is synced to
/// `/tmp/peppy/apptainer/` inside the guest and all commands use the guest-side
/// path.
///
/// Construction validates paths, resolves the Lima installation (on macOS), and
/// ensures the backend is fully ready before returning. On Linux this completes
/// instantly; on macOS it boots the Lima VM and syncs apptainer into the guest
/// (may take minutes on first run).
#[derive(Debug)]
#[expect(
    clippy::struct_field_names,
    reason = "`apptainer_dir` is the name of the installation directory across the crate"
)]
pub struct Apptainer {
    /// Root of the apptainer installation on the host (contains `bin/`, arch dirs, etc.)
    pub(crate) apptainer_dir: PathBuf,
    /// Execution backend (Native on Linux, Lima on macOS).
    pub(crate) backend: Backend,
    /// Host paths registered via `ensure_host_mounts()` that are accessible
    /// in the Lima VM even though they are outside `$HOME`.
    pub(crate) extra_mounts: Vec<PathBuf>,
}

/// Check whether AppArmor profiles can actually be managed on this system.
///
/// Returns `true` when the AppArmor security filesystem is fully mounted,
/// meaning we can inspect loaded profiles and load new ones via
/// `apparmor_parser`.
///
/// We check for `policy/` inside the AppArmor directory because:
/// - On a real host with AppArmor, `/sys/kernel/security/apparmor/policy/`
///   exists and contains loaded profile entries.
/// - Inside containers (Docker, Podman, BuildKit, etc.), the directory is
///   either absent entirely or is an empty mount point with no `policy/`
///   subdirectory.
///
/// The procfs value `/proc/sys/kernel/apparmor_restrict_unprivileged_userns`
/// is inherited from the host kernel and may read "1" even inside containers
/// where AppArmor cannot actually be managed.
#[cfg(target_os = "linux")]
fn is_apparmor_manageable() -> bool {
    Path::new("/sys/kernel/security/apparmor/policy").is_dir()
}

/// The state of the prerequisites of Apptainer on this machine.
///
/// Apptainer runs three programs of the Linux distribution that peppy does
/// not bundle with it (see [`SystemPrograms`]). It is built without setuid
/// (`--without-suid`), so a user that is not root builds in a user namespace,
/// with fakeroot. On systems where AppArmor restricts unprivileged user
/// namespaces (e.g. Ubuntu 24.04+), an AppArmor profile must be installed to
/// allow the `apptainer` and `starter` programs to create them.
#[cfg(target_os = "linux")]
#[derive(Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is the result of one check of the setup"
)]
pub struct SetupStatus {
    /// The check of each program of the distribution that Apptainer runs.
    pub programs: SystemPrograms,
    /// System restricts unprivileged user namespaces via AppArmor.
    pub apparmor_restricted: bool,
    /// AppArmor profile of the installation is installed and names the
    /// current paths of its programs (always `true` when
    /// `apparmor_restricted` is `false`, or when AppArmor is not manageable).
    pub apparmor_ok: bool,
    /// AppArmor profile is loaded into the kernel (always `true` when
    /// `apparmor_restricted` is `false`, or when AppArmor is not manageable).
    pub apparmor_loaded: bool,
    /// Whether AppArmor profiles can be managed on this system.
    /// `false` when the AppArmor security filesystem is not mounted
    /// (e.g. inside Docker/Podman/BuildKit containers).
    pub apparmor_manageable: bool,
    /// What the kernel answers to the request of a user namespace for a
    /// container build.
    pub user_namespace: UnprivilegedUserNamespace,
    /// How each node gets the files of its image. An unpacked image is not
    /// a failure of the setup: it has no part in the verdict.
    pub image_files: ImageFiles,
    /// What the checks come to.
    pub verdict: SetupVerdict,
}

/// The fix of the checks of a [`SetupStatus`] that fail and that
/// `peppy container setup` can repair.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupFix {
    /// The shell script that repairs each of these checks.
    pub script: String,
    /// What the most severe of these failures does to the daemon.
    pub severity: FailureSeverity,
    /// Whether the script runs its commands through `sudo`, which it does
    /// for a user that is not root.
    pub uses_sudo: bool,
}

/// What the checks of a [`SetupStatus`] come to, and what
/// `peppy container setup` can do about them.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupVerdict {
    /// Every check passes: a container build has what it needs.
    Ready,
    /// Checks fail, and `fix` repairs each of them.
    Fixable { fix: SetupFix },
    /// The kernel refuses the user namespace of a container build, which no
    /// fix repairs: each container build fails. `refusal` explains it.
    /// `fix` repairs the other checks that fail, and is `None` when each of
    /// them passes.
    Unfixable {
        refusal: String,
        fix: Option<SetupFix>,
    },
}

#[cfg(target_os = "linux")]
impl SetupVerdict {
    /// The verdict for the fix of the failing prerequisites (`None` when
    /// each passes) and the answer of the kernel to the request of a user
    /// namespace.
    pub(crate) fn of(fix: Option<SetupFix>, user_namespace: &UnprivilegedUserNamespace) -> Self {
        if let Some(refusal) = user_namespace.refusal() {
            return Self::Unfixable { refusal, fix };
        }
        match fix {
            Some(fix) => Self::Fixable { fix },
            None => Self::Ready,
        }
    }

    /// The fix of the checks that fail and have one, or `None` when no such
    /// check fails.
    #[must_use]
    pub const fn fix(&self) -> Option<&SetupFix> {
        match self {
            Self::Ready => None,
            Self::Fixable { fix } => Some(fix),
            Self::Unfixable { fix, .. } => fix.as_ref(),
        }
    }

    /// Whether `peppy container setup` has a fix for a check that is a
    /// failure, and not a warning alone: the daemon stops at its start, or
    /// stops each container build, until the setup makes the fix.
    #[must_use]
    pub fn fix_repairs_a_failure(&self) -> bool {
        self.fix().is_some_and(|fix| fix.severity.is_a_failure())
    }
}

/// The prerequisites of the setup that `peppy container setup` has a fix
/// for. To examine them reads files alone.
#[cfg(target_os = "linux")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is the result of one check of the setup"
)]
struct Prerequisites {
    programs: SystemPrograms,
    apparmor_restricted: bool,
    apparmor_ok: bool,
    apparmor_loaded: bool,
    apparmor_manageable: bool,
    /// The fix of the prerequisites that fail, or `None` when each passes.
    fix: Option<SetupFix>,
}

#[cfg(target_os = "linux")]
impl Prerequisites {
    /// Examines the prerequisites of the installation at `apptainer_dir`,
    /// for a user that `builds_as_root` or not.
    fn check(apptainer_dir: &Path, builds_as_root: bool) -> Self {
        let apparmor_manageable = is_apparmor_manageable();
        let programs = SystemPrograms::check(builds_as_root);

        // The procfs flag may read "1" even inside containers (inherited from
        // the host kernel). Only treat it as restricted when AppArmor is also
        // manageable; otherwise we'd try to load profiles into a kernel we
        // have no access to.
        let apparmor_restricted = apparmor_manageable
            && std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
                .is_ok_and(|v| v.trim() == "1");

        let profile = apparmor_profile_ref(apptainer_dir);
        let apparmor_ok = !apparmor_restricted || profile_file_names_programs(&profile);
        let apparmor_loaded = !apparmor_restricted || is_apparmor_profile_loaded(&profile.name);
        // Both AppArmor checks pass on a system that does not restrict user
        // namespaces, so the fix needs no restriction flag of its own.
        let fix = setup_fix(
            &programs,
            apparmor_ok,
            apparmor_loaded,
            &profile,
            Privilege::of_this_process(),
        );

        Self {
            programs,
            apparmor_restricted,
            apparmor_ok,
            apparmor_loaded,
            apparmor_manageable,
            fix,
        }
    }
}

/// The variable of a profile file that holds the programs the profile
/// attaches to.
#[cfg(target_os = "linux")]
const PROFILE_PROGRAMS_VARIABLE: &str = "@{peppy_apptainer_programs}";

/// AppArmor profile identity for one apptainer installation.
///
/// The profile gives a user namespace to the two programs of the
/// installation that ask the kernel for one: `apptainer`, before each build,
/// and `starter`, for each container.
///
/// The profile name embeds a stable hash of the canonical starter path, so
/// every installation on a machine (the version-keyed build caches under
/// `~/.peppy/tmp/`, installed release layouts, `PEPPY_APPTAINER_DIR`
/// overrides) gets its own profile file under `/etc/apparmor.d/`. A single
/// shared profile can only reference the programs of one installation, so
/// regenerating it for one installation would invalidate every other one: two
/// build caches of different apptainer versions on one machine each need the
/// profile, and whichever ran `peppy container setup` last would break the
/// other.
#[cfg(target_os = "linux")]
pub(crate) struct ApparmorProfileRef {
    /// Canonical path of the `apptainer` program, which the profile body
    /// names.
    pub(crate) apptainer_path: String,
    /// Canonical starter path, which the profile body names.
    pub(crate) starter_path: String,
    /// AppArmor profile name (`peppy-apptainer-<hash>`).
    pub(crate) name: String,
    /// Profile file under `/etc/apparmor.d/`.
    pub(crate) file: PathBuf,
}

#[cfg(target_os = "linux")]
impl ApparmorProfileRef {
    /// The line of the profile file that names the programs the profile
    /// attaches to.
    fn programs_line(&self) -> String {
        format!(
            "{PROFILE_PROGRAMS_VARIABLE} = {} {}",
            apparmor_quoted_literal(&self.apptainer_path),
            apparmor_quoted_literal(&self.starter_path)
        )
    }

    /// The content of the profile file, with no newline at its end.
    fn body(&self) -> String {
        format!(
            "abi <abi/4.0>,\n\
             include <tunables/global>\n\
             \n\
             {programs_line}\n\
             \n\
             profile {name} {PROFILE_PROGRAMS_VARIABLE} flags=(unconfined) {{\n\
             \x20 userns,\n\
             }}",
            programs_line = self.programs_line(),
            name = self.name,
        )
    }

    /// The shell command that loads the profile file into the kernel, for a
    /// user that has `privilege`.
    fn load_command(&self, privilege: Privilege) -> String {
        format!(
            "{}apparmor_parser -r {}",
            privilege.prefix(),
            self.file.display()
        )
    }

    /// The shell command that writes the profile file and loads it into the
    /// kernel, for a user that has `privilege`. `printf` writes the body as
    /// it is: the `echo` of a shell can read a backslash of the body as the
    /// start of an escape sequence.
    fn write_and_load_command(&self, privilege: Privilege) -> String {
        format!(
            "printf '%s\\n' '{body}' | {as_root}tee {file} > /dev/null{AND_THEN}{load}",
            body = shell_escape_single_quoted(&self.body()),
            as_root = privilege.prefix(),
            file = self.file.display(),
            load = self.load_command(privilege),
        )
    }
}

/// `path` as a value of an AppArmor variable that matches that path alone:
/// in quotes, so that a space does not end the value, with a backslash
/// before each character that AppArmor reads as a part of a pattern, as the
/// start of a variable or as the end of the quotes.
#[cfg(target_os = "linux")]
fn apparmor_quoted_literal(path: &str) -> String {
    let mut quoted = String::with_capacity(path.len() + 2);
    quoted.push('"');
    for character in path.chars() {
        if matches!(
            character,
            '\\' | '"' | '*' | '?' | '[' | ']' | '{' | '}' | '^' | ',' | '@'
        ) {
            quoted.push('\\');
        }
        quoted.push(character);
    }
    quoted.push('"');
    quoted
}

/// Resolve the AppArmor profile identity for the installation at `apptainer_dir`.
///
/// Uses the canonicalized path of each program when the binary exists (the
/// kernel resolves symlinks at exec time, so the profile must reference the
/// resolved path) and falls back to the literal path otherwise.
#[cfg(target_os = "linux")]
pub(crate) fn apparmor_profile_ref(apptainer_dir: &Path) -> ApparmorProfileRef {
    let canonical_path = |program: &str| {
        let path = apptainer_dir.join(program);
        path.canonicalize().unwrap_or(path).display().to_string()
    };
    let apptainer_path = canonical_path("bin/apptainer");
    let starter_path = canonical_path("libexec/apptainer/bin/starter");
    let name = format!("peppy-apptainer-{:016x}", fnv1a_64(starter_path.as_bytes()));
    let file = Path::new("/etc/apparmor.d").join(&name);
    ApparmorProfileRef {
        apptainer_path,
        starter_path,
        name,
        file,
    }
}

/// 64-bit FNV-1a hash. Profile names derived from it are persisted in
/// `/etc/apparmor.d/`, so the hash must stay stable across peppy releases:
/// `DefaultHasher` gives no such guarantee, and a cryptographic hash would add
/// a dependency for no benefit (the hash only namespaces profile files, it is
/// not a security boundary).
#[cfg(target_os = "linux")]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;
    bytes.iter().fold(FNV_OFFSET_BASIS, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(FNV_PRIME)
    })
}

/// Escape a value for interpolation inside a single-quoted shell string: each
/// embedded quote terminates the string, inserts an escaped quote, and reopens
/// it, so the surrounding quoting survives arbitrary path characters. The fix
/// script embeds the paths of the programs inside a single-quoted string; a
/// home directory containing a quote must not break out of it.
#[cfg(target_os = "linux")]
pub(crate) fn shell_escape_single_quoted(value: &str) -> String {
    value.replace('\'', r"'\''")
}

/// Inspect the prerequisites of Apptainer without failing on errors.
///
/// Returns a [`SetupStatus`] describing which checks pass and which do not,
/// with a [`SetupVerdict`] that holds a ready-to-run fix script when
/// something needs attention.
///
/// The checks are for the user of the container builds: the user of this
/// process, or the caller of `sudo` when `sudo` runs this process as root.
///
/// The caller is responsible for resolving the `apptainer_dir`; use
/// [`Apptainer::resolve_apptainer_dir`] or the `PEPPY_APPTAINER_DIR` env var.
///
/// # Blocking
///
/// Asks the kernel for a user namespace through one run of `unshare`.
#[cfg(target_os = "linux")]
pub fn check_setup_status(apptainer_dir: &Path) -> SetupStatus {
    let Prerequisites {
        programs,
        apparmor_restricted,
        apparmor_ok,
        apparmor_loaded,
        apparmor_manageable,
        fix,
    } = Prerequisites::check(
        apptainer_dir,
        unprivileged_user_namespace::build_user_is_root(),
    );
    let user_namespace = UnprivilegedUserNamespace::for_build_user(apparmor_restricted);
    let verdict = SetupVerdict::of(fix, &user_namespace);
    let image_files = ImageFiles::of_the_nodes_of_the_build_user();

    SetupStatus {
        programs,
        apparmor_restricted,
        apparmor_ok,
        apparmor_loaded,
        apparmor_manageable,
        user_namespace,
        image_files,
        verdict,
    }
}

/// The check of each program of the distribution that Apptainer runs, for
/// the user of the container builds (see [`check_setup_status`]). To examine
/// them reads `PATH` and its directories alone.
#[cfg(target_os = "linux")]
#[must_use]
pub fn check_system_programs() -> SystemPrograms {
    SystemPrograms::check(unprivileged_user_namespace::build_user_is_root())
}

/// The check of each program of the distribution that Apptainer runs, for
/// the user of this process, which is the user of the builds of a daemon.
#[cfg(target_os = "linux")]
fn system_programs_of_this_daemon() -> SystemPrograms {
    SystemPrograms::check(nix::unistd::geteuid().is_root())
}

/// Whether the profile file of `profile` exists and names the programs of
/// its installation. The hashed file name already namespaces installations;
/// the content check additionally catches a manually edited or corrupted
/// profile that would not grant the two programs namespace privileges.
#[cfg(target_os = "linux")]
pub(crate) fn profile_file_names_programs(profile: &ApparmorProfileRef) -> bool {
    let programs_line = profile.programs_line();
    std::fs::read_to_string(&profile.file)
        .is_ok_and(|content| content.lines().any(|line| line == programs_line))
}

/// Whether the kernel has the AppArmor profile `name` loaded. Reads the
/// policy directory listing, which is world-readable, because
/// `/sys/kernel/security/apparmor/profiles` requires `CAP_MAC_ADMIN`.
#[cfg(target_os = "linux")]
pub(crate) fn is_apparmor_profile_loaded(name: &str) -> bool {
    let kernel_entry_prefix = format!("{name}.");
    std::fs::read_dir("/sys/kernel/security/apparmor/policy/profiles").is_ok_and(|entries| {
        entries.flatten().any(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(&kernel_entry_prefix))
        })
    })
}

/// The fix of the failing prerequisites, or `None` when every prerequisite
/// passes. Its script holds its steps joined with `&&`, for a user that has
/// `privilege`, in this order:
///
/// 1. The installation of the packages that a container build needs.
/// 2. The AppArmor profile. A profile that is missing or stale is written
///    and loaded in one step, so the load alone is for a profile that is in
///    place but not loaded.
/// 3. The installation of the packages whose absence is a warning. It is the
///    last step, so a package that the distribution of the machine does not
///    have stops no other fix.
///
/// A profile that fails stops the daemon. A missing program that the builds
/// of the user run stops each container build.
#[cfg(target_os = "linux")]
pub(crate) fn setup_fix(
    programs: &SystemPrograms,
    apparmor_ok: bool,
    apparmor_loaded: bool,
    profile: &ApparmorProfileRef,
    privilege: Privilege,
) -> Option<SetupFix> {
    let InstallSteps {
        of_failures,
        of_warnings,
    } = programs.install_steps(privilege);
    let profile_step = if !apparmor_ok {
        Some(profile.write_and_load_command(privilege))
    } else if !apparmor_loaded {
        Some(profile.load_command(privilege))
    } else {
        None
    };
    let profile_severity = profile_step
        .as_ref()
        .map(|_| FailureSeverity::StopsTheDaemon);
    let severity = programs.severity().max(profile_severity)?;

    let steps: Vec<String> = of_failures
        .into_iter()
        .chain(profile_step)
        .chain(of_warnings)
        .collect();
    Some(SetupFix {
        script: steps.join(AND_THEN),
        severity,
        uses_sudo: privilege == Privilege::Sudo,
    })
}

/// Check that the prerequisites of Apptainer that the daemon needs to start
/// are met.
///
/// The check is for the user of this process, which runs `apptainer`. Only a
/// failure that stops the daemon (see [`FailureSeverity`]) fails it: a
/// daemon without a program that only a container build runs starts, and
/// each of its builds stops (see [`Apptainer::missing_build_programs`]).
///
/// Makes no request to the kernel for a user namespace: each construction of
/// an [`Apptainer`] runs this check, and a refusal of the kernel has no fix
/// to give. [`Apptainer::user_namespace_refusal`] makes the request.
#[cfg(target_os = "linux")]
fn check_required_prerequisites(apptainer_dir: &Path) -> Result<()> {
    let builds_as_root = nix::unistd::geteuid().is_root();
    match Prerequisites::check(apptainer_dir, builds_as_root).fix {
        Some(fix) if fix.severity == FailureSeverity::StopsTheDaemon => {
            Err(unmet_prerequisites_error(&fix.script))
        }
        Some(_) | None => Ok(()),
    }
}

/// The error that gives the copy-pasteable `fix_script` of the prerequisites
/// that fail.
#[cfg(target_os = "linux")]
pub(crate) fn unmet_prerequisites_error(fix_script: &str) -> Error {
    let indented: String = fix_script.lines().fold(String::new(), |mut buf, line| {
        buf.push_str("  ");
        buf.push_str(line);
        buf.push('\n');
        buf
    });
    Error::ConfigurationError(format!(
        "The prerequisites of Apptainer are not met.\n\
         \n\
         To fix, run the following command:\n\
         \n\
         {indented}\n\
         Or run `peppy container setup` to fix this automatically."
    ))
}

impl Apptainer {
    /// Returns `true` if the Lima VM backend is already running and reachable.
    ///
    /// On Linux this always returns `true` (no VM needed). On macOS it checks
    /// whether the Lima instance is booted and SSH-reachable without starting it.
    pub fn is_lima_ready() -> bool {
        !cfg!(target_os = "macos") || running_lima().is_some()
    }

    /// Creates a new `Apptainer` by resolving the apptainer installation directory.
    ///
    /// Resolution order:
    /// 1. `PEPPY_APPTAINER_DIR` environment variable
    /// 2. `apptainer/` relative to the current executable (installed layout)
    /// 3. The apptainer build cache under `~/.peppy/tmp` (development machines)
    ///
    /// # Blocking
    ///
    /// Construction runs `ensure_ready`, so it is not free.
    /// On Linux it checks the prerequisites that the daemon needs, and the first
    /// construction of a root daemon also reads the kernel configuration (see
    /// the `root_user_namespace` module). On macOS it boots the
    /// Lima VM and syncs the apptainer install into the guest, which can take
    /// minutes on first run, so call it from a blocking context (e.g.
    /// `tokio::task::spawn_blocking`). Use [`is_lima_ready`](Self::is_lima_ready)
    /// to preflight without triggering a boot.
    pub fn new() -> Result<Self> {
        let apptainer_dir = Self::resolve_apptainer_dir()?;
        Self::from_dir(apptainer_dir)
    }

    /// Why each container build of this machine fails, when the kernel
    /// refuses the user namespace of a build, or `None` when it does not
    /// refuse. No fix exists for a refusal, and the nodes that are not
    /// containers run without the namespace.
    ///
    /// # Blocking
    ///
    /// As [`check_setup_status`].
    #[cfg(target_os = "linux")]
    pub fn user_namespace_refusal(&self) -> Option<String> {
        match check_setup_status(&self.apptainer_dir).verdict {
            SetupVerdict::Unfixable { refusal, .. } => Some(refusal),
            SetupVerdict::Ready | SetupVerdict::Fixable { .. } => None,
        }
    }

    /// Why each container build of this daemon stops, when this machine
    /// does not have a program of the distribution that a build runs, or
    /// `None` when it has each of them. The text gives the command that
    /// installs each missing package. The images that the daemon has and the
    /// nodes that are not containers run without these programs.
    ///
    /// Each build makes this check before it starts apptainer (see
    /// [`ApptainerCommand::spawn`]), so a build finds a package that was
    /// installed after the start of the daemon.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn missing_build_programs(&self) -> Option<String> {
        let Backend::Native {
            system_programs, ..
        } = &self.backend
        else {
            return None;
        };
        system_programs().build_refusal()
    }

    /// The `Apptainer` that builds containers for `platform`.
    ///
    /// For the platform of this machine it is [`Apptainer::new`]. For the
    /// other Linux platform it is the apptainer of that architecture in a Lima
    /// VM of that architecture, under QEMU system emulation, on Linux and on
    /// macOS: created at the first build that needs it and kept for the later
    /// ones. A build under emulation is many times slower than a native one.
    ///
    /// # Blocking
    ///
    /// As [`Apptainer::new`], and more so: the first emulated build boots the
    /// VM and syncs apptainer into it, which takes many minutes.
    pub fn for_platform(platform: ArtifactPlatform) -> Result<Self> {
        if platform == daemon_config::consts::HOST_ARTIFACT_PLATFORM {
            return Self::new();
        }
        let EmulationToolchain {
            apptainer_dir,
            limactl_path,
            lima_home,
        } = EmulationToolchain::find(platform)?;
        let mut facade = Self {
            apptainer_dir,
            backend: Backend::Lima {
                apptainer_bin: PathBuf::from(env!("GUEST_APPTAINER_DIR")).join("bin/apptainer"),
                limactl_path,
                lima_home,
                vm: lima::LimaVm::emulated(platform.architecture()),
            },
            extra_mounts: Vec::new(),
        };
        facade.ensure_ready()?;
        Ok(facade)
    }

    /// Creates a new `Apptainer` from an explicit installation directory.
    ///
    /// Crate-internal: production callers use [`new`](Self::new); this is the
    /// explicit-dir seam it delegates to (and the entry point the construction
    /// tests drive). Blocks during construction the same way `new` does.
    pub(crate) fn from_dir(apptainer_dir: PathBuf) -> Result<Self> {
        let apptainer_bin = apptainer_dir.join("bin/apptainer");

        if !apptainer_bin.exists() {
            return Err(Error::ApptainerNotFound(format!(
                "bin/apptainer not found in installation directory: {}",
                apptainer_dir.display()
            )));
        }

        let backend = if cfg!(target_os = "macos") {
            let lima_dir = lima::resolve_lima_dir()?;
            let limactl_path = lima_dir.join("bin/limactl");
            if !limactl_path.exists() {
                return Err(Error::LimaRequired);
            }
            let lima_home = lima::resolve_lima_home()?;
            lima::check_lima_version(&limactl_path)?;

            Backend::Lima {
                apptainer_bin: PathBuf::from(env!("GUEST_APPTAINER_DIR")).join("bin/apptainer"),
                limactl_path,
                lima_home,
                vm: lima::LimaVm::host(),
            }
        } else {
            Backend::Native {
                apptainer_bin,
                tmp_dir: apptainer_scratch_dir(),
                registry_auth: RegistryAuth::from_env()?,
                l4t_manifest_dir: PathBuf::from(L4T_MANIFEST_DIR),
                #[cfg(target_os = "linux")]
                user_namespace: UserNamespace::for_this_daemon(&apptainer_dir),
                #[cfg(target_os = "linux")]
                unpacked_images: UnpackedImages::for_this_daemon(
                    daemon_config::consts::PeppyDirs::default().root(),
                ),
                #[cfg(target_os = "linux")]
                system_programs: system_programs_of_this_daemon,
                absent_bind_paths: AbsentBindPaths::of_installation(&apptainer_dir),
            }
        };

        let mut facade = Self {
            apptainer_dir,
            backend,
            extra_mounts: Vec::new(),
        };
        facade.ensure_ready()?;
        Ok(facade)
    }

    /// Ensures the execution backend is fully ready for running commands.
    /// Called once during construction.
    ///
    /// On Linux (`Backend::Native`): prepares the scratch directory apptainer is
    /// pointed at and verifies the prerequisites that the daemon needs (the
    /// programs of the distribution, AppArmor).
    ///
    /// On macOS (`Backend::Lima`): boots the Lima VM if it is not already running,
    /// and syncs the apptainer installation into the guest. This may take minutes
    /// on first run.
    fn ensure_ready(&mut self) -> Result<()> {
        match &mut self.backend {
            Backend::Native { tmp_dir, .. } => {
                // Prepared up front rather than on first use: apptainer's
                // `os.MkdirTemp` into `--tmpdir` fails outright when the
                // directory is absent or unwritable, and that only ever happens
                // on the extract fallback, i.e. the one path that is already
                // struggling.
                prepare_scratch_dir(tmp_dir)?;
                #[cfg(target_os = "linux")]
                check_required_prerequisites(&self.apptainer_dir)?;
                Ok(())
            }
            Backend::Lima {
                limactl_path,
                lima_home,
                apptainer_bin,
                vm,
            } => {
                let _guard = LIMA_INIT.lock().unwrap_or_else(PoisonError::into_inner);

                lima::ensure_lima_instance(limactl_path, lima_home, vm, lima::LIMA_TEMPLATE)?;
                lima::ensure_guest_userns(limactl_path, lima_home, &vm.name)?;
                lima::ensure_guest_uidmap(limactl_path, lima_home, &vm.name)?;

                *apptainer_bin = lima::ensure_guest_apptainer(
                    &self.apptainer_dir,
                    limactl_path,
                    lima_home,
                    &vm.name,
                )?;

                Ok(())
            }
        }
    }

    /// Returns the hostname that resolves to the host machine from inside
    /// the execution environment.
    ///
    /// - `Backend::Lima`: `Some("host.lima.internal")`, Lima's built-in
    ///   hostname for guest-to-host connectivity.
    /// - `Backend::Native`: `None`; Apptainer shares the host network
    ///   namespace, so `127.0.0.1` already refers to the host.
    pub fn host_gateway(&self) -> Option<&'static str> {
        match &self.backend {
            Backend::Native { .. } => None,
            Backend::Lima { .. } => Some(LIMA_HOST_GATEWAY),
        }
    }

    /// Whether a container runs in a VM, which reads a clock of its own:
    /// `Backend::Lima`. A container of `Backend::Native` shares the kernel of
    /// the host, and so its clock.
    pub fn runs_in_a_vm(&self) -> bool {
        match &self.backend {
            Backend::Native { .. } => false,
            Backend::Lima { .. } => true,
        }
    }

    /// Ensure that the given host paths are accessible inside the execution
    /// environment.
    ///
    /// On Linux (`Backend::Native`): no-op; all host paths are directly
    /// accessible.
    ///
    /// On macOS (`Backend::Lima`): Lima only auto-mounts `$HOME` into the
    /// guest VM. Paths outside `$HOME` must be explicitly added to the Lima
    /// configuration. This method updates the Lima YAML config with any
    /// missing mounts and restarts the VM if changes were made.
    pub fn ensure_host_mounts(&mut self, mount_src_paths: &[&str]) -> Result<()> {
        match &self.backend {
            Backend::Native { .. } => Ok(()),
            Backend::Lima {
                limactl_path,
                lima_home,
                vm,
                ..
            } => {
                let external_paths = paths_lima_must_mount(mount_src_paths)?;
                if external_paths.is_empty() {
                    return Ok(());
                }

                let _guard = LIMA_INIT.lock().unwrap_or_else(PoisonError::into_inner);

                let limactl_path = limactl_path.clone();
                let lima_home = lima_home.clone();
                let vm = vm.clone();
                let config_path = vm.config_path(&lima_home);

                let modified = lima::ensure_extra_mounts(&config_path, &external_paths)?;
                if modified {
                    tracing::info!("Lima config updated with new mounts, restarting VM...");
                    lima::stop_instance(&limactl_path, &lima_home, &vm.name)?;
                    lima::ensure_lima_instance(
                        &limactl_path,
                        &lima_home,
                        &vm,
                        lima::LIMA_TEMPLATE,
                    )?;
                    lima::ensure_guest_userns(&limactl_path, &lima_home, &vm.name)?;
                    let apptainer_bin = lima::ensure_guest_apptainer(
                        &self.apptainer_dir,
                        &limactl_path,
                        &lima_home,
                        &vm.name,
                    )?;
                    if let Backend::Lima {
                        apptainer_bin: ref mut bin,
                        ..
                    } = self.backend
                    {
                        *bin = apptainer_bin;
                    }
                }

                // Register paths so translate_path() accepts them.
                for path_str in &external_paths {
                    let abs = resolve_absolute(path_str);
                    if !self.extra_mounts.contains(&abs) {
                        self.extra_mounts.push(abs);
                    }
                }

                Ok(())
            }
        }
    }

    /// Whether [`Self::ensure_host_mounts`] would restart the execution
    /// environment for these paths, asked without doing it.
    ///
    /// Always `false` on `Backend::Native`: there is no VM, so nothing a mount
    /// registration does can disturb a running container. On `Backend::Lima` a
    /// restart is what makes a new mount visible, and it takes every container
    /// in the guest with it, so callers with something running ask first.
    pub fn host_mounts_need_restart(&self, mount_src_paths: &[&str]) -> Result<bool> {
        match &self.backend {
            Backend::Native { .. } => Ok(false),
            Backend::Lima { lima_home, vm, .. } => {
                let external_paths = paths_lima_must_mount(mount_src_paths)?;
                if external_paths.is_empty() {
                    return Ok(false);
                }
                let config_path = vm.config_path(lima_home);
                lima::extra_mounts_would_change(&config_path, &external_paths)
            }
        }
    }

    pub fn version(&self) -> Result<String> {
        let mut cmd = self.command(&["--version"], &[], None, None, None, &[])?;
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let output = cmd.output().map_err(Error::from)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy_owned(output.stderr);
            return Err(Error::CommandFailed {
                command: "apptainer --version".to_string(),
                status: output.status,
                stderr,
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// SIGKILL the guest-side process group recorded for `key` by the Lima
    /// wrapper (see [`ApptainerCommand::cancel_pgid`]). `key` must match the one
    /// passed to `cancel_pgid` for this command; both resolve to the same
    /// guest-native pgid path via `lima::guest_pgid_path`. Used to cancel an
    /// in-flight build (`--force` supersede), to stop an `exec` that runs
    /// after a build (when the build is cancelled or the `exec` runs past its
    /// time limit), and to force-stop a run node's in-VM workload on daemon
    /// teardown.
    ///
    /// On the native backend (Linux) the host process-group SIGKILL already
    /// reached the whole tree (shared namespace), so this is a no-op. Under Lima
    /// (macOS) the guest `apptainer` process and its children (a build's `%post`
    /// steps, a run's container workload) live in a separate kernel; this reaches
    /// into the VM and kills the whole group. Best-effort: a missing or
    /// already-dead group is not an error. A `limactl`-level failure (for example
    /// the VM being unreachable) is surfaced as an error, since the guest-side
    /// kill itself always exits zero (`lima_kill_pgid_argv` swallows a missing or
    /// already-dead group), so a non-zero exit means the invocation, not the
    /// group, failed.
    pub fn kill_guest_process_group(&self, key: &str) -> Result<()> {
        match &self.backend {
            Backend::Native { .. } => Ok(()),
            Backend::Lima {
                limactl_path,
                lima_home,
                vm,
                ..
            } => signal_guest_pgid(limactl_path, lima_home, &vm.name, key, GuestSignal::Kill),
        }
    }

    /// Best-effort batch form of
    /// [`kill_guest_process_group`](Self::kill_guest_process_group) for node
    /// stop / daemon teardown. Owns the platform gate so callers need no
    /// `cfg!(target_os = "macos")` checks: a no-op on non-macOS hosts (the host
    /// process-group SIGKILL already reached the shared-namespace workload) and
    /// when the Lima VM is not running (its guest processes died with it;
    /// never boot a VM just to kill processes inside it, which a full
    /// [`Apptainer::new`] readiness preflight could do). Failures are logged at
    /// debug level, never returned: a guest-kill problem must not block a stop.
    ///
    /// Synchronous (it shells out to `limactl`), so call it from a blocking
    /// context (e.g. `tokio::task::spawn_blocking`).
    pub fn kill_guest_process_groups_best_effort(keys: &[String]) {
        signal_guest_process_groups_best_effort(keys, GuestSignal::Kill);
    }

    /// Best-effort batch form of the guest-side cooperative SIGTERM used by
    /// node stop / daemon teardown before the force-kill phase. Owns the same
    /// platform gate as
    /// [`kill_guest_process_groups_best_effort`](Self::kill_guest_process_groups_best_effort):
    /// a no-op outside macOS/Lima, when no keys are provided, or when the VM is
    /// not running. Failures are logged at debug level, never returned; a failed
    /// cooperative signal still falls through to the existing SIGKILL phase.
    /// Returns `true` when the Lima guest-signal path was available and attempted
    /// for the provided keys; callers can use `false` to fall back to host-side
    /// signaling on native Apptainer.
    ///
    /// Synchronous (it shells out to `limactl`), so call it from a blocking
    /// context (e.g. `tokio::task::spawn_blocking`).
    pub fn terminate_guest_process_groups_best_effort(keys: &[String]) -> bool {
        signal_guest_process_groups_best_effort(keys, GuestSignal::Terminate)
    }

    /// Run `args` in the container runtime environment and capture its output.
    ///
    /// On Linux (`Backend::Native`) the command runs directly on the host. On
    /// macOS (`Backend::Lima`) it runs inside the guest VM via
    /// `limactl shell <instance> -- <args>`. Complements
    /// [`kill_guest_process_group`](Self::kill_guest_process_group) for diagnostics
    /// and lifecycle checks that need to observe runtime-side processes (the same
    /// kernel the build/run executes in).
    pub fn guest_command(&self, args: &[&str]) -> Result<Output> {
        let (program, rest) = args.split_first().ok_or_else(|| {
            Error::ConfigurationError("guest_command requires at least one argument".into())
        })?;
        match &self.backend {
            Backend::Native { .. } => Command::new(program)
                .args(rest)
                .output()
                .map_err(Error::from),
            Backend::Lima {
                limactl_path,
                lima_home,
                vm,
                ..
            } => lima::lima_shell_cmd(limactl_path, lima_home, &vm.name)
                .args(args)
                .output()
                .map_err(Error::from),
        }
    }

    // -----------------------------------------------------------------------
    // Command builders
    // -----------------------------------------------------------------------

    /// The flags that this host needs on `command`, which runs `image`: those
    /// that decide how apptainer gives the container the files of the image
    /// (see [`Self::image_files_flags`]), then one `--no-mount` for each bind
    /// of apptainer whose source the host does not have. The Lima backend
    /// needs none.
    ///
    /// # Errors
    ///
    /// When the command needs the user namespace and root cannot reach a
    /// path of the command from it: the container cannot start.
    fn flags_to_run_an_image(
        &self,
        image: &str,
        command: &ApptainerCommand<'_>,
    ) -> Result<Vec<String>> {
        let Backend::Native {
            absent_bind_paths, ..
        } = &self.backend
        else {
            return Ok(Vec::new());
        };
        let image_files_flags = self.image_files_flags(image, command)?;
        let no_mount_flags = absent_bind_paths
            .of_command(passes_contain(&command.flags))
            .iter()
            .flat_map(|destination| [NO_MOUNT_FLAG.to_string(), destination.clone()]);
        Ok(image_files_flags
            .into_iter()
            .map(str::to_string)
            .chain(no_mount_flags)
            .collect())
    }

    /// The flags that decide how apptainer gives the container of `command`
    /// the files of `image`, if the native backend needs one: the flag that
    /// puts the container of a root daemon in a user namespace (see
    /// [`root_user_namespace`](super::root_user_namespace)), then the flag
    /// that unpacks the image for a daemon that is not root (see
    /// [`image_files`](super::image_files)). No daemon gets the two.
    #[cfg(target_os = "linux")]
    fn image_files_flags(
        &self,
        image: &str,
        command: &ApptainerCommand<'_>,
    ) -> Result<Vec<&'static str>> {
        let Backend::Native {
            user_namespace,
            unpacked_images,
            ..
        } = &self.backend
        else {
            return Ok(Vec::new());
        };
        let image_command = self.image_command(image, command);
        let user_namespace_flag = user_namespace.flag_for(&image_command)?;
        let unpack_flag = unpacked_images.flag_for(&image_command);
        Ok(user_namespace_flag.into_iter().chain(unpack_flag).collect())
    }

    /// The paths of the host that `command`, which runs `image`, hands to
    /// apptainer.
    #[cfg(target_os = "linux")]
    fn image_command<'a>(
        &'a self,
        image: &'a str,
        command: &'a ApptainerCommand<'_>,
    ) -> ImageCommand<'a> {
        ImageCommand {
            image: Path::new(image),
            apptainer_dir: &self.apptainer_dir,
            working_dir: command.working_dir.as_deref(),
            bind_sources: command
                .bind_mounts
                .iter()
                .map(|bind| Path::new(&bind.src))
                .collect(),
        }
    }

    /// No flag: only a Linux host needs one to give a container the files of
    /// its image.
    #[cfg(not(target_os = "linux"))]
    #[expect(
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "the signature is the one of the Linux implementation"
    )]
    fn image_files_flags(
        &self,
        _image: &str,
        _command: &ApptainerCommand<'_>,
    ) -> Result<Vec<&'static str>> {
        Ok(Vec::new())
    }

    /// Start building an `apptainer run` command.
    ///
    /// Returns a builder that can be configured with flags (e.g. `--bind`,
    /// `--env`) before being executed with [`.spawn()`](ApptainerCommand::spawn)
    /// or [`.output()`](ApptainerCommand::output).
    ///
    /// If `image` is a filesystem path (not a URI like `docker://...`) it is
    /// translated to a guest-visible path when running under Lima.
    ///
    /// # Example
    /// ```no_run
    /// # let facade = containers::Apptainer::new()?;
    /// let mut child = facade.run("image.sif")
    ///     .bind("/dev/ttyUSB0", None, None)
    ///     .apptainer_env("ROS_DOMAIN_ID", "42")
    ///     .spawn()?;
    /// # Ok::<(), containers::Error>(())
    /// ```
    pub fn run(&self, image: &str) -> ApptainerCommand<'_> {
        ApptainerCommand::new(
            self,
            CommandKind::Run {
                image: image.to_string(),
                args: Vec::new(),
            },
            Vec::new(),
        )
    }

    /// Start building an `apptainer exec` command.
    ///
    /// If `container` is a filesystem path (not a URI) it is translated to a
    /// guest-visible path when running under Lima.
    pub fn exec(&self, container: &str, cmd: &[&str]) -> ApptainerCommand<'_> {
        ApptainerCommand::new(
            self,
            CommandKind::Exec {
                container: container.to_string(),
                cmd: cmd.iter().map(ToString::to_string).collect(),
            },
            Vec::new(),
        )
    }

    /// Start building an `apptainer build` command.
    ///
    /// Both paths are translated to guest-visible paths when running under Lima.
    /// The command packs the image's squashfs with `SQUASHFS_COMPRESSION`. A
    /// `--mksquashfs-args` flag added later with [`ApptainerCommand::raw_flag`]
    /// replaces it, as apptainer reads the last one.
    pub fn build(&self, output: &Path, def_file: &Path) -> ApptainerCommand<'_> {
        ApptainerCommand::new(
            self,
            CommandKind::Build {
                output: output.to_string_lossy().into_owned(),
                def_file: def_file.to_string_lossy().into_owned(),
            },
            vec![
                MKSQUASHFS_ARGS_FLAG.to_string(),
                SQUASHFS_COMPRESSION.to_string(),
            ],
        )
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

    /// The registry auth file a command that can reach a registry must hand to
    /// apptainer, freshly rewritten from the user's current credentials (see
    /// [`registry_auth`](super::registry_auth)). `None` under Lima, whose
    /// guest apptainer reads the guest user's own auth files.
    fn prepare_registry_auth_file(&self) -> Result<Option<&Path>> {
        match &self.backend {
            Backend::Native { registry_auth, .. } => registry_auth.prepare().map(Some),
            Backend::Lima { .. } => Ok(None),
        }
    }

    /// Puts the shared libraries of the host's NVIDIA L4T container manifest
    /// into the `--nv` library list of the apptainer install, as a command
    /// that passes `--nv` needs them on a Jetson; see
    /// [`l4t_manifest`]. Does nothing on a host without
    /// the manifest, and under Lima.
    fn prepare_nv_library_list(&self) -> Result<()> {
        let Backend::Native {
            l4t_manifest_dir, ..
        } = &self.backend
        else {
            return Ok(());
        };
        let nvliblist = self.apptainer_dir.join(NVLIBLIST_PATH);
        if let NvliblistSync::Updated { libraries } =
            l4t_manifest::sync_nvliblist(l4t_manifest_dir, &nvliblist)?
        {
            tracing::info!(
                "Put the {libraries} shared libraries of the NVIDIA L4T container manifest {} \
                 into the --nv library list {}",
                l4t_manifest_dir.display(),
                nvliblist.display()
            );
        }
        Ok(())
    }

    /// Translate a string argument: if it is a URI, return as-is; otherwise
    /// resolve as a filesystem path via [`translate_path()`](Self::translate_path).
    fn translate_arg(&self, arg: &str) -> Result<String> {
        if is_uri(arg) {
            Ok(arg.to_string())
        } else {
            Ok(self
                .translate_path(Path::new(arg))?
                .to_string_lossy()
                .into_owned())
        }
    }

    /// Translate a host-side path to its guest-visible equivalent.
    ///
    /// When running natively (Linux), all paths are returned unchanged (but
    /// relative paths are resolved to absolute).
    ///
    /// When running under Lima (macOS), Lima auto-mounts the home directory (`~`)
    /// at the same absolute path inside the guest. Paths under `$HOME` are returned
    /// unchanged. Paths outside `$HOME` are accepted if they were registered via
    /// [`ensure_host_mounts()`](Self::ensure_host_mounts); otherwise an error is
    /// returned.
    ///
    /// Host runtime trees (`is_host_provided_mount_source`) are deliberately
    /// still rejected rather than passed through to the guest. Passing them
    /// through would only defer the failure to Apptainer's own "bind source
    /// does not exist", and would be a lie for the case that matters: a device
    /// node attached to *this Mac* is not reachable from the VM at all. They
    /// get [`Error::HostRuntimePathNotInVm`] instead, which names that
    /// constraint rather than suggesting a mount declaration that cannot help.
    pub(crate) fn translate_path(&self, host_path: &Path) -> Result<PathBuf> {
        // Resolve relative paths to absolute using the host CWD. This is critical
        // for Lima: `limactl shell` runs in the guest's home directory, so a
        // relative path would silently resolve to the wrong location in the guest.
        let absolute_path = to_absolute(host_path)?;

        match &self.backend {
            Backend::Native { .. } => Ok(absolute_path),
            Backend::Lima { .. } => {
                let home = lima::home_dir_from_env()?;

                // Ahead of both acceptance checks on purpose. `ensure_host_mounts`
                // already refuses to register these, but a `$HOME`-relative or
                // stale `extra_mounts` entry must not be able to launder one
                // through: the guest's `/run/user` is not the Mac's, whatever the
                // mount list says.
                if crate::is_host_provided_mount_source(&absolute_path) {
                    return Err(Error::HostRuntimePathNotInVm {
                        path: absolute_path.display().to_string(),
                    });
                }

                if absolute_path.starts_with(&home) {
                    return Ok(absolute_path);
                }

                // Check paths registered via ensure_host_mounts().
                if self
                    .extra_mounts
                    .iter()
                    .any(|m| absolute_path.starts_with(m))
                {
                    return Ok(absolute_path);
                }

                Err(Error::PathNotAccessibleInVm {
                    path: absolute_path.display().to_string(),
                })
            }
        }
    }

    /// Build a [`Command`] that will invoke apptainer with the given arguments.
    ///
    /// On Linux: runs `{apptainer_bin} <args...>` directly, with `working_dir`
    /// (when set) applied via [`Command::current_dir`] and `APPTAINER_TMPDIR`
    /// pointed at `scratch_dir`, the scratch directory of the command alone
    /// (see [`ApptainerCommand::scratch_dir`]), or else at the scratch
    /// directory of the backend (see [`apptainer_scratch_dir`]).
    /// On macOS: runs `{limactl} shell peppy -- {guest_apptainer_bin} <args...>` to
    /// execute inside the Lima VM using the synced guest-side binary. A
    /// `working_dir` is translated via [`translate_path`](Self::translate_path)
    /// and entered by an explicit, loudly-failing `cd` inside the guest wrapper.
    /// It must NOT be applied as the host command's `current_dir`: `limactl
    /// shell` propagates the host cwd into the guest with a NON-fatal `cd`, and
    /// the kernel reports the cwd in canonical form (`/private/var/…`) while the
    /// Lima mount exists in the guest only at its literal lima.yaml location
    /// (`/var/folders/…`), so the propagation silently falls back to the guest
    /// home directory and relative paths (a def file's `%files .`) resolve
    /// against `$HOME` instead of the working dir.
    ///
    /// `guest_pgid_file` (Lima only) wraps the guest invocation so apptainer runs
    /// as a process-group leader recording its PGID there; see
    /// [`lima::lima_guest_pgid_argv`]. The native backend ignores it (the host
    /// process group already covers the whole tree in the shared namespace).
    ///
    /// On Linux apptainer starts from [`container_runtime_environment`] and
    /// from no other variable of the daemon's environment. Under Lima it
    /// runs in the guest, which the environment of the daemon does not
    /// reach.
    ///
    /// `apptainer_env` reaches apptainer as `APPTAINERENV_` variables: in the
    /// process environment on Linux, and under Lima on the standard input of
    /// the guest command, never on a command line (see
    /// [`lima::lima_guest_env_args`]). The standard input of the command is
    /// set: the null device, or under Lima with an environment, the pipe that
    /// carries it.
    fn command(
        &self,
        args: &[&str],
        lima_shell_extra_args: &[String],
        guest_pgid_file: Option<&Path>,
        working_dir: Option<&Path>,
        scratch_dir: Option<&Path>,
        apptainer_env: &[(String, String)],
    ) -> Result<Command> {
        match &self.backend {
            Backend::Native {
                apptainer_bin,
                tmp_dir,
                ..
            } => {
                let mut cmd = Command::new(apptainer_bin);
                cmd.env_clear()
                    .envs(container_runtime_environment(std::env::vars_os()));
                cmd.env(APPTAINER_TMPDIR_ENV, scratch_dir.unwrap_or(tmp_dir));
                for (key, value) in apptainer_env {
                    cmd.env(format!("APPTAINERENV_{key}"), value);
                }
                cmd.args(args);
                cmd.stdin(Stdio::null());
                if let Some(dir) = working_dir {
                    cmd.current_dir(dir);
                }
                Ok(cmd)
            }
            Backend::Lima {
                apptainer_bin,
                limactl_path,
                lima_home,
                vm,
            } => {
                // Host process environment does not cross `limactl shell`, and
                // a command line shows in the process list, so the
                // APPTAINERENV_ pairs ride the standard input of the guest
                // command: a guest shell exports them and execs apptainer.
                // Every wrapper below passes its tail through as positional
                // parameters, so the command is never re-tokenized.
                let (guest_bin, guest_args_owned, env_lines): (&Path, Vec<String>, _) =
                    if apptainer_env.is_empty() {
                        (
                            apptainer_bin,
                            args.iter().map(ToString::to_string).collect(),
                            None,
                        )
                    } else {
                        (
                            Path::new(lima::GUEST_SHELL),
                            lima::lima_guest_env_args(apptainer_bin, args),
                            Some(lima::guest_env_lines(apptainer_env)?),
                        )
                    };
                let guest_args: Vec<&str> = guest_args_owned.iter().map(String::as_str).collect();

                let guest_workdir = working_dir
                    .map(|dir| self.translate_path(dir))
                    .transpose()?;
                let mut cmd = lima::lima_shell_base(limactl_path, lima_home, &vm.name);
                for arg in lima_shell_extra_args {
                    cmd.arg(arg);
                }
                cmd.arg("--");
                match (guest_pgid_file, guest_workdir.as_deref()) {
                    (Some(pgid_file), workdir) => {
                        cmd.args(lima::lima_guest_pgid_argv(
                            guest_bin,
                            &guest_args,
                            pgid_file,
                            workdir,
                        ));
                    }
                    (None, Some(workdir)) => {
                        cmd.args(lima::lima_guest_workdir_argv(
                            guest_bin,
                            &guest_args,
                            workdir,
                        ));
                    }
                    (None, None) => {
                        cmd.arg(guest_bin);
                        cmd.args(guest_args);
                    }
                }
                cmd.stdin(match env_lines {
                    Some(lines) => lima::stdin_carrying(lines)?,
                    None => Stdio::null(),
                });
                Ok(cmd)
            }
        }
    }

    // -----------------------------------------------------------------------
    // Path resolution
    // -----------------------------------------------------------------------

    /// The apptainer installation of the Linux architecture `arch`
    /// (`x86_64`, `aarch64`), which a build for that platform runs in a VM of
    /// that architecture.
    ///
    /// Resolution order:
    /// 1. `PEPPY_APPTAINER_DIR_<ARCH>` environment variable
    /// 2. `apptainer-<arch>/` relative to the current executable (installed
    ///    layout)
    /// 3. The apptainer build cache of `arch` under `~/.peppy/tmp`
    pub fn resolve_apptainer_dir_of(arch: &str) -> Result<PathBuf> {
        let cache_dir_name = match arch {
            "x86_64" => env!("APPTAINER_CACHE_DIR_NAME_X86_64"),
            "aarch64" => env!("APPTAINER_CACHE_DIR_NAME_AARCH64"),
            other => {
                return Err(Error::ApptainerNotFound(format!(
                    "peppy ships no apptainer for the architecture {other}"
                )));
            }
        };
        lima::resolve_install_dir(
            &format!("PEPPY_APPTAINER_DIR_{}", arch.to_ascii_uppercase()),
            &format!("apptainer-{arch}"),
            lima::peppy_home_dir(&format!("tmp/{cache_dir_name}")),
            "apptainer build cache",
            || {
                Error::ApptainerNotFound(format!(
                    "The apptainer installation of {arch} is not found: a release of peppy ships \
                     it in apptainer-{arch}/ beside the peppy binary. Set \
                     PEPPY_APPTAINER_DIR_{} to use another one.",
                    arch.to_ascii_uppercase()
                ))
            },
        )
    }

    pub fn resolve_apptainer_dir() -> Result<PathBuf> {
        lima::resolve_install_dir(
            "PEPPY_APPTAINER_DIR",
            "apptainer",
            lima::peppy_home_dir(&format!("tmp/{}", crate::APPTAINER_CACHE_DIR_NAME)),
            "apptainer build cache",
            || {
                Error::ApptainerNotFound(
                    "Apptainer installation not found. Install apptainer or set PEPPY_APPTAINER_DIR."
                        .to_string(),
                )
            },
        )
    }
}

/// Why this machine cannot build for `platform` under emulation, or `None`
/// when it can (see `EmulationToolchain::find`).
pub fn emulation_problem(platform: ArtifactPlatform) -> Option<String> {
    EmulationToolchain::find(platform)
        .err()
        .map(|error| error.to_string())
}

/// What a build for a platform of another architecture than the one of this
/// machine runs with. Lima starts a VM of that architecture with the QEMU
/// system emulator of that architecture and the UEFI firmware of its guests,
/// and the apptainer of that architecture builds in the VM.
struct EmulationToolchain {
    apptainer_dir: PathBuf,
    limactl_path: PathBuf,
    lima_home: PathBuf,
}

impl EmulationToolchain {
    /// The toolchain of a build for `platform`, or the first part of it this
    /// machine lacks: the emulator and the firmware with the packages to
    /// install, then the apptainer of the architecture and Lima, which a
    /// release of peppy ships.
    fn find(platform: ArtifactPlatform) -> Result<Self> {
        let arch = platform.architecture();
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let host = EmulationHost {
            find_program: &find_on_path,
            is_file: &Path::is_file,
            home: home.as_deref(),
        };
        if let Some(problem) = emulator_problem(platform, &host) {
            return Err(Error::EmulationUnavailable(problem));
        }
        let apptainer_dir = Apptainer::resolve_apptainer_dir_of(arch)?;
        if !apptainer_dir.join("bin/apptainer").exists() {
            return Err(Error::ApptainerNotFound(format!(
                "bin/apptainer not found in the {arch} installation directory: {}",
                apptainer_dir.display()
            )));
        }
        let limactl_path = lima::resolve_lima_dir()?.join("bin/limactl");
        if !limactl_path.exists() {
            return Err(Error::LimaRequired);
        }
        let lima_home = lima::resolve_lima_home()?;
        lima::check_lima_version(&limactl_path)?;
        Ok(Self {
            apptainer_dir,
            limactl_path,
            lima_home,
        })
    }
}

/// What [`emulator_problem`] reads of this machine.
pub(crate) struct EmulationHost<'a> {
    /// The path of a program on `PATH`.
    pub(crate) find_program: &'a dyn Fn(&str) -> Option<PathBuf>,
    /// Whether a file is at a path.
    pub(crate) is_file: &'a dyn Fn(&Path) -> bool,
    pub(crate) home: Option<&'a Path>,
}

/// Why `host` cannot emulate the architecture of `platform`, with the
/// packages to install: the QEMU system emulator of the architecture is not
/// on `PATH`, or no UEFI firmware of its guests is where Lima looks for one
/// (see [`lima::uefi_firmware_candidates`]).
pub(crate) fn emulator_problem(
    platform: ArtifactPlatform,
    host: &EmulationHost<'_>,
) -> Option<String> {
    let arch = platform.architecture();
    let emulator = format!("qemu-system-{arch}");
    let packages = || emulation_packages(platform, &host_os_family());
    let Some(qemu_system) = (host.find_program)(&emulator) else {
        return Some(format!(
            "building for {platform} on this machine needs the QEMU system emulator `{emulator}`, \
             which is not on PATH: install {}",
            packages()
        ));
    };
    if lima::uefi_firmware_candidates(arch, &qemu_system, host.home)
        .iter()
        .any(|candidate| (host.is_file)(candidate))
    {
        return None;
    }
    Some(format!(
        "building for {platform} on this machine needs the UEFI firmware of {arch} guests, which \
         Lima starts its VM with, and it is not installed: install {}",
        packages()
    ))
}

/// The family of the operating system of this machine, as its package
/// manager names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostOsFamily {
    MacOs,
    Debian,
    Fedora,
    Arch,
    OtherLinux,
}

fn host_os_family() -> HostOsFamily {
    if cfg!(target_os = "macos") {
        return HostOsFamily::MacOs;
    }
    let release = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    os_family_of_release(&release)
}

/// The family that the `ID` and `ID_LIKE` of an `/etc/os-release` name.
pub(crate) fn os_family_of_release(release: &str) -> HostOsFamily {
    let ids: Vec<String> = release
        .lines()
        .filter_map(|line| {
            line.strip_prefix("ID=")
                .or_else(|| line.strip_prefix("ID_LIKE="))
        })
        .flat_map(|value| {
            value
                .trim_matches('"')
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect();
    let has = |id: &str| ids.iter().any(|known| known == id);
    if has("debian") || has("ubuntu") {
        HostOsFamily::Debian
    } else if has("fedora") || has("rhel") || has("centos") {
        HostOsFamily::Fedora
    } else if has("arch") {
        HostOsFamily::Arch
    } else {
        HostOsFamily::OtherLinux
    }
}

/// The packages that give the QEMU system emulator and the UEFI firmware of
/// `platform` on a machine of `family`, as its install command spells them.
pub(crate) fn emulation_packages(platform: ArtifactPlatform, family: &HostOsFamily) -> String {
    let arm = platform == ArtifactPlatform::LinuxArm64;
    match family {
        HostOsFamily::MacOs => "QEMU: `brew install qemu`".to_owned(),
        HostOsFamily::Debian if arm => {
            "`sudo apt install qemu-system-arm qemu-efi-aarch64`".to_owned()
        }
        HostOsFamily::Debian => "`sudo apt install qemu-system-x86 ovmf`".to_owned(),
        HostOsFamily::Fedora if arm => {
            "`sudo dnf install qemu-system-aarch64-core edk2-aarch64`".to_owned()
        }
        HostOsFamily::Fedora => "`sudo dnf install qemu-system-x86-core edk2-ovmf`".to_owned(),
        HostOsFamily::Arch if arm => "`sudo pacman -S qemu-system-aarch64 edk2-aarch64`".to_owned(),
        HostOsFamily::Arch => "`sudo pacman -S qemu-system-x86 edk2-ovmf`".to_owned(),
        HostOsFamily::OtherLinux if arm => {
            "the QEMU system emulator for aarch64 and the AArch64 UEFI firmware (EDK2) of your \
             distribution"
                .to_owned()
        }
        HostOsFamily::OtherLinux => {
            "the QEMU system emulator for x86_64 and the x86_64 UEFI firmware (OVMF) of your \
             distribution"
                .to_owned()
        }
    }
}

/// The first `program` in the directories of `PATH`.
fn find_on_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

/// The signal a stop or cancel path sends to the guest process group that the
/// Lima wrapper recorded for a key (see [`lima::lima_guest_pgid_argv`]).
#[derive(Clone, Copy)]
pub(crate) enum GuestSignal {
    /// A cooperative SIGTERM to the wrapped `apptainer` child. The pgid file
    /// stays, so the force phase can still SIGKILL the same group if the
    /// workload ignores SIGTERM.
    Terminate,
    /// A SIGKILL to the whole group, which also removes the pgid file.
    Kill,
}

impl GuestSignal {
    /// The guest-side argv that sends this signal to the group recorded at
    /// `pgid_file`.
    pub(crate) fn argv(self, pgid_file: &Path) -> Vec<String> {
        match self {
            Self::Terminate => lima::lima_terminate_pgid_argv(pgid_file),
            Self::Kill => lima::lima_kill_pgid_argv(pgid_file),
        }
    }

    /// How the debug line of a failed best-effort signal names it.
    fn name(self) -> &'static str {
        match self {
            Self::Terminate => "SIGTERM",
            Self::Kill => "kill",
        }
    }
}

/// The `limactl` binary and the `LIMA_HOME` of the peppy Lima VM, or `None` when
/// no Lima installation resolves or its VM is not running. A VM that is not
/// running has no guest processes left to signal, and the callers must never
/// boot one, which a full [`Apptainer::new`] readiness preflight could do.
fn running_lima() -> Option<(PathBuf, PathBuf)> {
    let limactl_path = lima::resolve_lima_dir().ok()?.join("bin/limactl");
    let lima_home = lima::resolve_lima_home().ok()?;
    if !lima::is_lima_instance_running(&limactl_path, &lima_home) {
        return None;
    }
    Some((limactl_path, lima_home))
}

/// Sends `signal` to the guest process group recorded for `key` via `limactl
/// shell`. Shared by [`Apptainer::kill_guest_process_group`] (facade instance)
/// and the best-effort batch forms (no facade).
///
/// Bounded: `limactl shell` reaches into the VM over SSH, which can hang on a
/// wedged VM, and this runs on stop/teardown paths that must not block. On
/// deadline expiry the `limactl` child is killed and a timeout-specific error
/// returned.
fn signal_guest_pgid(
    limactl_path: &Path,
    lima_home: &Path,
    instance: &str,
    key: &str,
    signal: GuestSignal,
) -> Result<()> {
    /// Generous upper bound for one in-VM `kill` round trip over `limactl shell`.
    const SIGNAL_GUEST_PGID_TIMEOUT: Duration = Duration::from_secs(10);
    /// Poll cadence while waiting for the `limactl` child to exit.
    const SIGNAL_GUEST_PGID_POLL: Duration = Duration::from_millis(50);

    let guest_pgid = lima::guest_pgid_path(key);
    let mut child = lima::lima_shell_cmd(limactl_path, lima_home, instance)
        .args(signal.argv(&guest_pgid))
        .spawn()
        .map_err(Error::from)?;
    await_guest_kill(
        &mut child,
        &guest_pgid,
        SIGNAL_GUEST_PGID_TIMEOUT,
        SIGNAL_GUEST_PGID_POLL,
        Instant::now,
        std::thread::sleep,
    )
}

/// Sends `signal` to the guest process group of each key, best effort, for
/// node stop and daemon teardown. Returns `false` without signaling outside
/// macOS (the host process-group signal already reaches the shared-namespace
/// workload), when there are no keys, and when the Lima VM is not running (see
/// [`running_lima`]). Otherwise signals every key and returns `true`. Failures
/// are logged at debug level, never returned: a guest-signal problem must not
/// block a stop.
fn signal_guest_process_groups_best_effort(keys: &[String], signal: GuestSignal) -> bool {
    if !cfg!(target_os = "macos") || keys.is_empty() {
        return false;
    }
    let Some((limactl_path, lima_home)) = running_lima() else {
        return false;
    };
    for key in keys {
        if let Err(e) =
            signal_guest_pgid(&limactl_path, &lima_home, lima::LIMA_INSTANCE, key, signal)
        {
            tracing::debug!(
                "In-VM guest group {} failed for '{key}': {e}",
                signal.name()
            );
        }
    }
    true
}

/// Resolve a relative path to absolute by joining it onto the current working
/// directory; absolute paths are returned unchanged. Shared by `translate_path`
/// (which propagates a `current_dir()` failure) and [`resolve_absolute`] (which
/// falls back to the original path), so both normalize identically. That shared
/// normalization is load-bearing: `ensure_host_mounts` registers extra mounts via
/// `resolve_absolute` and `translate_path` later matches against them with
/// `starts_with`, so a divergence here would silently break mount matching.
fn to_absolute(path: &Path) -> std::io::Result<PathBuf> {
    if path.is_relative() {
        Ok(std::env::current_dir()?.join(path))
    } else {
        Ok(path.to_path_buf())
    }
}

/// The subset of `mount_src_paths` that has to be written into the Lima config
/// for the guest to see it.
///
/// `$HOME` is already auto-mounted, so paths under it need nothing. Host
/// runtime trees are never Lima's to carry: registering `/run/user` would write
/// it into the Lima YAML, restarting the VM to mount the Mac's copy (which does
/// not exist) over the guest's own runtime tmpfs, and would then whitelist it in
/// `extra_mounts` so `translate_path` waved it through. The filter lives here
/// rather than at the call sites because all of them (stack preflight, node
/// run, node build) funnel through the two methods that use it, which must
/// agree on what counts.
fn paths_lima_must_mount<'a>(mount_src_paths: &[&'a str]) -> Result<Vec<&'a str>> {
    let home = lima::home_dir_from_env()?;
    Ok(mount_src_paths
        .iter()
        .filter(|p| {
            let absolute = resolve_absolute(p);
            !absolute.starts_with(&home) && !crate::is_host_provided_mount_source(&absolute)
        })
        .copied()
        .collect())
}

/// Resolve a potentially relative path to an absolute one.
///
/// Falls back to the original path if `current_dir()` fails.
fn resolve_absolute(path: &str) -> PathBuf {
    to_absolute(Path::new(path)).unwrap_or_else(|_| PathBuf::from(path))
}

/// The subset of [`std::process::Child`] that [`await_guest_kill`] needs, behind a
/// trait so the bounded-wait decision logic can be unit-tested with a fake child
/// instead of a real `limactl` subprocess (mirroring the injected-closure pattern
/// of `lima::stop_instance_inner`).
pub(crate) trait GuestKillChild {
    /// Non-blocking check for the child's exit status.
    fn poll_exit(&mut self) -> Result<Option<ExitStatus>>;
    /// Kill the child and reap it (best effort), used when the wait times out.
    fn kill_and_reap(&mut self);
}

impl GuestKillChild for Child {
    fn poll_exit(&mut self) -> Result<Option<ExitStatus>> {
        self.try_wait().map_err(Error::from)
    }

    fn kill_and_reap(&mut self) {
        let _ = self.kill();
        let _ = self.wait();
    }
}

/// Wait for `child` to exit, bounded by `timeout`, polling every `poll_interval`.
///
/// Returns `Ok(Some(status))` when the child exits before the deadline, or
/// `Ok(None)` when the deadline elapses first (the child is killed and reaped
/// before returning). `clock` and `sleep` are injected so the decision logic is
/// unit-tested on a virtual clock with no real sleeping (production passes
/// `Instant::now` and `thread::sleep`). Shared by [`await_guest_kill`] and the
/// bounded VM-liveness probes in [`super::lima`], so every `limactl` invocation
/// on a stop/teardown path carries the same kill-on-deadline guarantee.
pub(crate) fn wait_for_child_bounded(
    child: &mut impl GuestKillChild,
    timeout: Duration,
    poll_interval: Duration,
    mut clock: impl FnMut() -> Instant,
    mut sleep: impl FnMut(Duration),
) -> Result<Option<ExitStatus>> {
    let deadline = clock() + timeout;
    loop {
        if let Some(status) = child.poll_exit()? {
            return Ok(Some(status));
        }
        if clock() >= deadline {
            child.kill_and_reap();
            return Ok(None);
        }
        sleep(poll_interval);
    }
}

/// Wait for the guest-kill `limactl` child to exit, bounded by `timeout`.
///
/// A clean exit returns `Ok(())`; a non-zero exit returns the limactl-failure
/// error; a timeout kills and reaps the child and returns the timeout error. The
/// bounded-wait mechanics live in [`wait_for_child_bounded`]; this only maps its
/// outcome to the guest-kill result.
pub(crate) fn await_guest_kill(
    child: &mut impl GuestKillChild,
    guest_pgid: &Path,
    timeout: Duration,
    poll_interval: Duration,
    clock: impl FnMut() -> Instant,
    sleep: impl FnMut(Duration),
) -> Result<()> {
    match wait_for_child_bounded(child, timeout, poll_interval, clock, sleep)? {
        Some(status) if status.success() => Ok(()),
        Some(status) => Err(Error::LimaInstanceError(format!(
            "failed to kill guest process group (pgid file {}): limactl exited with {}",
            guest_pgid.display(),
            status
        ))),
        None => Err(Error::LimaInstanceError(format!(
            "timed out after {timeout:?} killing guest process group (pgid file {})",
            guest_pgid.display()
        ))),
    }
}

// ---------------------------------------------------------------------------
// ApptainerCommand builder
// ---------------------------------------------------------------------------

/// Bind mount specification (path translation deferred to spawn/output).
#[derive(Debug)]
struct BindMount {
    src: String,
    dest: Option<String>,
    opts: Option<String>,
}

/// The kind of apptainer subcommand being built.
#[derive(Debug)]
enum CommandKind {
    /// `apptainer run <image> [container-args...]`
    Run { image: String, args: Vec<String> },
    /// `apptainer exec <container> <command> [cmd-args...]`
    Exec { container: String, cmd: Vec<String> },
    /// `apptainer build <output> <def_file>`
    Build { output: String, def_file: String },
}

impl CommandKind {
    /// Whether apptainer may fetch an image from a registry to run this
    /// command: a build always may (its def file can bootstrap from one), a
    /// run or exec only when its image is a URI rather than a local file.
    fn may_contact_registry(&self) -> bool {
        match self {
            Self::Build { .. } => true,
            Self::Run { image, .. } => is_uri(image),
            Self::Exec { container, .. } => is_uri(container),
        }
    }

    /// The image that the command runs: a run and an exec run one. Apptainer
    /// then mounts the squashfs of the image and binds paths of the host
    /// into its container. A build runs none: it unpacks its base image, and
    /// a bind whose source is absent does not stop it.
    fn image_to_run(&self) -> Option<&str> {
        match self {
            Self::Run { image, .. } => Some(image),
            Self::Exec { container, .. } => Some(container),
            Self::Build { .. } => None,
        }
    }
}

/// Builder for an apptainer command with optional flags.
///
/// Created via [`Apptainer::run()`], [`Apptainer::exec()`],
/// or [`Apptainer::build()`]. Flags are accumulated with chained
/// method calls, then the command is executed with [`.spawn()`](Self::spawn)
/// or [`.output()`](Self::output).
///
/// All flag methods return `Self` for clean chaining. Path translation errors
/// (e.g. bind mount paths outside `$HOME` on macOS) are deferred to the terminal
/// methods (`.spawn()` / `.output()`).
///
/// # Example
/// ```no_run
/// # let facade = containers::Apptainer::new()?;
/// // Mount multiple devices and set environment variables
/// let mut child = facade.run("image.sif")
///     .bind("/dev/ttyUSB0", None, None)
///     .bind("/dev/can0", None, None)
///     .apptainer_env("ROS_DOMAIN_ID", "42")
///     .spawn()?;
///
/// // Variable number of devices at runtime
/// let devices = vec!["/dev/ttyUSB0", "/dev/can0"];
/// let mut cmd = facade.run("image.sif");
/// for dev in &devices {
///     cmd = cmd.bind(dev, None, None);
/// }
/// let mut child = cmd.spawn()?;
/// # Ok::<(), containers::Error>(())
/// ```
pub struct ApptainerCommand<'a> {
    facade: &'a Apptainer,
    kind: CommandKind,
    flags: Vec<String>,
    bind_mounts: Vec<BindMount>,
    /// Variables forwarded into the container via the `APPTAINERENV_` prefix.
    /// See [`ApptainerCommand::apptainer_env`].
    apptainer_env: Vec<(String, String)>,
    lima_shell_extra_args: Vec<String>,
    /// When set, run the guest command (Lima only) as a process-group leader that
    /// records its PGID to this guest-native path, so
    /// [`Apptainer::kill_guest_process_group`] can SIGKILL the whole guest group on
    /// cancel/teardown. Resolved from a key via [`lima::guest_pgid_path`].
    /// Meaningful for `build` (cancel an in-flight `--force` supersede), an
    /// `exec` that runs after a build (stop it with the build), and `run`
    /// (force-stop the in-VM workload on daemon teardown).
    cancel_pgid_path: Option<PathBuf>,
    /// Host-side working directory for the apptainer process. See
    /// [`ApptainerCommand::working_dir`].
    working_dir: Option<PathBuf>,
    /// The scratch directory of this command alone. See
    /// [`ApptainerCommand::scratch_dir`].
    scratch_dir: Option<PathBuf>,
}

/// Shows the command. A variable that goes into the container can hold a
/// secret, so the variables are shown by name.
impl fmt::Debug for ApptainerCommand<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let env_names: Vec<&str> = self
            .apptainer_env
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        formatter
            .debug_struct("ApptainerCommand")
            .field("kind", &self.kind)
            .field("flags", &self.flags)
            .field("bind_mounts", &self.bind_mounts)
            .field("apptainer_env", &env_names)
            .field("lima_shell_extra_args", &self.lima_shell_extra_args)
            .field("cancel_pgid_path", &self.cancel_pgid_path)
            .field("working_dir", &self.working_dir)
            .field("scratch_dir", &self.scratch_dir)
            .finish_non_exhaustive()
    }
}

impl<'a> ApptainerCommand<'a> {
    /// A command of `kind` that starts with `flags` and none of the optional
    /// settings the builder methods add.
    fn new(facade: &'a Apptainer, kind: CommandKind, flags: Vec<String>) -> Self {
        Self {
            facade,
            kind,
            flags,
            bind_mounts: Vec::new(),
            apptainer_env: Vec::new(),
            lima_shell_extra_args: Vec::new(),
            cancel_pgid_path: None,
            working_dir: None,
            scratch_dir: None,
        }
    }

    // -----------------------------------------------------------------------
    // Named flag methods
    // -----------------------------------------------------------------------

    /// Add a `--bind src[:dest[:opts]]` mount.
    ///
    /// The host-side `src` path is automatically translated for Lima on macOS
    /// when the command is executed. If `dest` is `None`, the container-side
    /// path mirrors the host path. Optional `opts` (e.g. `"ro"`, `"rw"`) are
    /// appended after the destination.
    #[must_use]
    pub fn bind(mut self, src: &str, dest: Option<&str>, opts: Option<&str>) -> Self {
        self.bind_mounts.push(BindMount {
            src: src.to_string(),
            dest: dest.map(ToString::to_string),
            opts: opts.map(ToString::to_string),
        });
        self
    }

    /// Forward an environment variable into the container by setting
    /// `APPTAINERENV_{key}` in the apptainer process environment.
    ///
    /// This is how every variable reaches a node: the prefixed form carries a
    /// value whole, where apptainer's `--env` flag reads its argument as a
    /// comma-separated list of pairs and splits a value at every comma, each
    /// fragment becoming a variable of its own. It also reaches a build's
    /// `%post` scriptlet, which `apptainer build` offers no `--env` flag for.
    /// The native backend sets it on the spawned process. The Lima backend
    /// writes `{key}={value}` lines to the standard input of the guest
    /// command, whose shell exports each one before it execs apptainer: host
    /// process environment does not cross `limactl shell`, and a value on a
    /// command line shows in the process list. Under Lima, a key or a value
    /// that would break a line fails the terminal method.
    #[must_use]
    pub fn apptainer_env(mut self, key: &str, value: &str) -> Self {
        self.apptainer_env
            .push((key.to_string(), value.to_string()));
        self
    }

    /// Run with `--cleanenv`: the container does NOT inherit the host (daemon)
    /// process environment. Only the explicit `--env` vars set on this command
    /// and the image's own `%environment` are visible inside.
    ///
    /// Two reasons a spawned node wants this. First, hygiene and security: the
    /// daemon's environment can hold secrets (ssh-agent sockets, tokens) and
    /// host-specific noise that have no business inside a node. Second,
    /// robustness: without it, apptainer folds the inherited environment into a
    /// generated `/.inject-apptainer-env.sh` that the container sources at
    /// startup, and a single host var whose name is not a shell identifier (for
    /// example a bash exported function `BASH_FUNC_x%%`) makes that `source`
    /// abort with "invalid var name", silently dropping every later var,
    /// including `PEPPY_RUNTIME_CONFIG`. The node then falls back to its
    /// standalone defaults instead of the daemon-provided parameters. Passing
    /// the node's environment explicitly as `APPTAINERENV_` variables (which
    /// still apply under `--cleanenv`) keeps the curated set while removing
    /// both hazards.
    #[must_use]
    pub fn clean_env(mut self) -> Self {
        self.flags.push("--cleanenv".to_string());
        self
    }

    /// Add extra arguments passed to `limactl shell` (before the `--` separator).
    ///
    /// These are only effective when running under the Lima backend (macOS).
    /// On Linux (native backend) they are silently ignored.
    #[must_use]
    pub fn lima_shell_extra_args(mut self, args: &[String]) -> Self {
        self.lima_shell_extra_args.extend(args.iter().cloned());
        self
    }

    /// Make the guest command a process-group leader that records its PGID to a
    /// guest-native file keyed by `key`, so [`Apptainer::kill_guest_process_group`]
    /// (called with the same key) can SIGKILL the whole guest group (apptainer and
    /// its children) on cancellation/teardown. `key` must be unique and
    /// filesystem-safe: the working-dir basename for a build (and for an `exec`
    /// that runs after it), the instance id for a run.
    ///
    /// Only effective under the Lima backend (macOS), and used by `build` (cancel
    /// an in-flight `--force` supersede), an `exec` that runs after a build (stop
    /// it with the build), and `run` (force-stop the in-VM workload on daemon
    /// teardown). On the native backend (Linux) the host process-group
    /// SIGKILL already covers the whole tree in the shared namespace, so this is
    /// ignored.
    #[must_use]
    pub fn cancel_pgid(mut self, key: &str) -> Self {
        self.cancel_pgid_path = Some(lima::guest_pgid_path(key));
        self
    }

    /// Run the apptainer process from `dir` (a host-side path), so relative
    /// paths (chiefly a build def's `%files` sources like the generated
    /// `%files . /opt/{name}`) resolve against it.
    ///
    /// On the native backend (Linux) this is applied as the child's
    /// `current_dir`. Under Lima (macOS) the path is translated to its
    /// guest-visible form and entered by an explicit `cd` inside the guest
    /// wrapper that ABORTS the command if the directory is not accessible.
    /// Callers must use this instead of setting `current_dir` on the returned
    /// [`Command`]: `limactl shell`'s own host-cwd propagation canonicalizes
    /// the path (`/var/folders/…` → `/private/var/…`), misses the literal
    /// Lima mount location in the guest, and falls back to the guest home
    /// directory WITHOUT failing, so a build's `%files .` would copy the
    /// user's entire `$HOME` into the image.
    #[must_use]
    pub fn working_dir(mut self, dir: &Path) -> Self {
        self.working_dir = Some(dir.to_path_buf());
        self
    }

    /// Give the apptainer process `dir` (a host-side directory that exists)
    /// for the temporary files of this command, in place of the scratch
    /// directory that the commands of the facade share. Apptainer unpacks
    /// there an image that it does not mount.
    ///
    /// Apptainer removes its temporary files when the command ends, and a
    /// command that is killed leaves them. With a directory of its own, the
    /// caller that kills the command removes what it left (see
    /// [`remove_scratch_dir`](super::command_scratch::remove_scratch_dir)).
    ///
    /// The Lima backend ignores it: its commands run in the guest, whose
    /// temporary files are on the disk of the guest.
    #[must_use]
    pub fn scratch_dir(mut self, dir: &Path) -> Self {
        self.scratch_dir = Some(dir.to_path_buf());
        self
    }

    // -----------------------------------------------------------------------
    // Generic flag / args
    // -----------------------------------------------------------------------

    /// Add a raw flag not covered by the named methods.
    ///
    /// For flags that take a value, call this twice:
    /// `.raw_flag("--hostname").raw_flag("robot")`.
    ///
    /// A raw flag of a `run` or an `exec` names no path of the host: the
    /// command gives each path of the host to the container with
    /// [`Self::bind`], whose sources the choice of how apptainer gives the
    /// container the files of its image reads. A node cannot give such a
    /// flag (see `config::node::ApptainerRunArgs`).
    #[must_use]
    pub fn raw_flag(mut self, flag: &str) -> Self {
        self.flags.push(flag.to_string());
        self
    }

    /// Append arguments after the positional args.
    ///
    /// For `run`: these become container arguments passed to the runscript.
    /// For `exec`: these are appended to the command.
    #[must_use]
    pub fn args(mut self, args: &[&str]) -> Self {
        match &mut self.kind {
            CommandKind::Run { args: a, .. } => {
                a.extend(args.iter().map(ToString::to_string));
            }
            CommandKind::Exec { cmd: c, .. } => {
                c.extend(args.iter().map(ToString::to_string));
            }
            CommandKind::Build { .. } => {
                debug_assert!(false, "args() is not applicable to build commands");
            }
        }
        self
    }

    // -----------------------------------------------------------------------
    // Terminal methods
    // -----------------------------------------------------------------------

    /// Spawn the command, returning a handle to the child process.
    ///
    /// Stdout and stderr are inherited (not piped), so build/run progress
    /// output flows directly to the terminal. Stdin is the null device, or
    /// under Lima with an environment, the pipe that carries it.
    pub fn spawn(self) -> Result<Child> {
        let mut cmd = self.assemble_command()?;
        cmd.spawn().map_err(Error::from)
    }

    /// Assemble the fully-configured [`Command`] (subcommand + flags + binds +
    /// positional args, wrapped in `limactl shell` under Lima) shared by the
    /// terminal methods. The cancel-PGID path is already guest-native, so it is
    /// passed straight through to wrap the Lima build as a process-group leader.
    ///
    /// A command that can reach a registry also gets `APPTAINER_AUTH_FILE`
    /// pointed at the sanitized registry auth file on the native backend, so
    /// it fails here, before spawning, when the user's auth file cannot be
    /// read or parsed.
    ///
    /// A command that passes `--nv` first gets the shared libraries of the
    /// host's NVIDIA L4T container manifest into the `--nv` library list (see
    /// [`l4t_manifest`]), so it also fails here when the
    /// manifest cannot be read or the list cannot be written.
    ///
    /// A command that runs an image fails here when it needs a user
    /// namespace and root cannot reach one of its paths from that namespace
    /// (see the `root_user_namespace` module).
    ///
    /// A build fails here when the machine does not have a program of the
    /// distribution that it runs (see [`Apptainer::missing_build_programs`]).
    fn assemble_command(&self) -> Result<Command> {
        #[cfg(target_os = "linux")]
        self.refuse_a_build_without_its_programs()?;
        if passes_nv(&self.flags) {
            self.facade.prepare_nv_library_list()?;
        }
        let args = self.build_args()?;
        let str_args: Vec<&str> = args.iter().map(String::as_str).collect();
        // The pgid path comes from `lima::guest_pgid_path`, i.e. it is already a
        // guest-side path, so it must NOT go through `translate_path` (which
        // would reject `/tmp/...` as outside `$HOME`).
        let mut cmd = self.facade.command(
            &str_args,
            &self.lima_shell_extra_args,
            self.cancel_pgid_path.as_deref(),
            self.working_dir.as_deref(),
            self.scratch_dir.as_deref(),
            &self.apptainer_env,
        )?;
        if self.kind.may_contact_registry()
            && let Some(auth_file) = self.facade.prepare_registry_auth_file()?
        {
            cmd.env(APPTAINER_AUTH_FILE_ENV, auth_file);
        }
        Ok(cmd)
    }

    /// Whether apptainer unpacks the image of this command and runs the
    /// container from the copy (see the `image_files` module). The
    /// extraction comes before the start of the container, so the command
    /// then takes the time that `unsquashfs` needs for the image more than a
    /// command that mounts it. `false` for a build, which runs no image, and
    /// on a host that is not Linux.
    #[must_use]
    pub fn unpacks_its_image(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            if let (
                Some(image),
                Backend::Native {
                    unpacked_images, ..
                },
            ) = (self.kind.image_to_run(), &self.facade.backend)
            {
                let image_command = self.facade.image_command(image, self);
                return unpacked_images.flag_for(&image_command).is_some();
            }
        }
        false
    }

    /// Refuses a build on a machine without a program of the distribution
    /// that the build runs. A `run` and an `exec` run none of them.
    #[cfg(target_os = "linux")]
    fn refuse_a_build_without_its_programs(&self) -> Result<()> {
        if !matches!(self.kind, CommandKind::Build { .. }) {
            return Ok(());
        }
        match self.facade.missing_build_programs() {
            Some(refusal) => Err(Error::ConfigurationError(refusal)),
            None => Ok(()),
        }
    }

    /// Build the fully-configured [`Command`] without spawning it.
    ///
    /// This is useful when callers need to customize stdio piping (e.g., for
    /// async output capture via `tokio::process::Command`) or add additional
    /// process-level configuration before spawning.
    ///
    /// The standard input of the returned command is set, and a caller must
    /// not replace it: the null device, or under Lima with an environment,
    /// the pipe that carries that environment to the guest. Stdout and stderr
    /// default to `Inherit`.
    pub fn into_std_command(self) -> Result<Command> {
        self.assemble_command()
    }

    /// Run the command to completion and return its captured output.
    ///
    /// Stdout and stderr are piped (captured).
    pub fn output(self) -> Result<Output> {
        let mut cmd = self.assemble_command()?;
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd.output().map_err(Error::from)
    }

    // -----------------------------------------------------------------------
    // Internal
    // -----------------------------------------------------------------------

    /// Assemble the full argument vector:
    /// `[subcommand, ...host flags, ...flags, ...binds, ...positional]`.
    /// The host flags are those of [`Apptainer::flags_to_run_an_image`], for
    /// a command that runs an image.
    ///
    /// Path translation for bind mounts and positional args happens here.
    pub(crate) fn build_args(&self) -> Result<Vec<String>> {
        let mut args = Vec::new();

        // 1. Subcommand
        args.push(
            match &self.kind {
                CommandKind::Run { .. } => "run",
                CommandKind::Exec { .. } => "exec",
                CommandKind::Build { .. } => "build",
            }
            .to_string(),
        );

        // 2. What this host needs to run an image
        if let Some(image) = self.kind.image_to_run() {
            args.extend(self.facade.flags_to_run_an_image(image, self)?);
        }

        // 3. Accumulated flags (no translation needed)
        args.extend(self.flags.iter().cloned());

        // 4. Bind mounts (translate src paths for Lima)
        for bind in &self.bind_mounts {
            args.push("--bind".to_string());
            let translated_src = self.facade.translate_arg(&bind.src)?;
            // The spec's own separators, which it gives no way to escape.
            for (field, value) in [
                ("the source", Some(&translated_src)),
                ("the destination", bind.dest.as_ref()),
            ] {
                let Some(value) = value else { continue };
                if let Some(delimiter) = value.chars().find(|c| matches!(c, ':' | ',')) {
                    return Err(Error::BindPathHoldsDelimiter {
                        field,
                        spec: value.clone(),
                        delimiter,
                    });
                }
            }
            match (&bind.dest, &bind.opts) {
                (Some(dest), Some(opts)) => args.push(format!("{translated_src}:{dest}:{opts}")),
                (Some(dest), None) => args.push(format!("{translated_src}:{dest}")),
                // Options ride after a destination, so a mirrored bind that
                // carries options writes its source out as the destination.
                (None, Some(opts)) => {
                    args.push(format!("{translated_src}:{translated_src}:{opts}"));
                }
                (None, None) => args.push(translated_src),
            }
        }

        // 5. Positional args (with path translation)
        match &self.kind {
            CommandKind::Run { image, args: extra } => {
                args.push(self.facade.translate_arg(image)?);
                args.extend(extra.iter().cloned());
            }
            CommandKind::Exec { container, cmd } => {
                args.push(self.facade.translate_arg(container)?);
                args.extend(cmd.iter().cloned());
            }
            CommandKind::Build { output, def_file } => {
                args.push(
                    self.facade
                        .translate_path(Path::new(output))?
                        .to_string_lossy()
                        .into_owned(),
                );
                args.push(
                    self.facade
                        .translate_path(Path::new(def_file))?
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }

        Ok(args)
    }
}
