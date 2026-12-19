//! Cargo/build-environment helpers: target triples, env embedding, and
//! locating or compiling tool binaries.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::command::run_command_streaming;
use crate::fs::{CleanupDir, acquire_file_lock};

/// Returns the Rust target triple for the current build.
///
/// Must be called from a build script. It reads the `TARGET` environment
/// variable, which cargo only sets while running `build.rs`. The read
/// `expect()`s on purpose: the variable's absence means the function was
/// called outside that context, which is a programming error rather than a
/// recoverable runtime condition.
pub fn build_target_triple() -> String {
    std::env::var("TARGET")
        .expect("TARGET not set; build_target_triple must be called from a build script")
}

/// Embed the `PEPPY_GIT_TAG` environment variable into the binary at compile time.
///
/// If `PEPPY_GIT_TAG` is set and non-empty (by `build_release.sh`), emits a
/// `cargo::rustc-env` directive so the crate can read it via `env!()`.
/// Also registers `cargo::rerun-if-env-changed` so cargo rebuilds when the
/// variable changes.
pub fn embed_git_tag() {
    let tag = std::env::var("PEPPY_GIT_TAG").ok();
    for line in git_tag_directives(tag.as_deref()) {
        println!("{line}");
    }
}

/// Cargo directives emitted by [`embed_git_tag`], in emission order.
fn git_tag_directives(tag: Option<&str>) -> Vec<String> {
    let mut directives = Vec::new();
    if let Some(tag) = tag
        && !tag.is_empty()
    {
        directives.push(format!("cargo::rustc-env=PEPPY_GIT_TAG={tag}"));
    }
    directives.push("cargo::rerun-if-env-changed=PEPPY_GIT_TAG".to_string());
    directives
}

/// Platforms for which peppy ships a Cap'n Proto compiler.
///
/// Private on purpose: build scripts never pick a platform themselves. They
/// call [`host_capnp_for_execution`] to run the compiler and
/// [`bundled_capnp_for_embedding`] to ship it inside the artifact, and each
/// of those resolves the platform the only way that is correct for its use.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CapnpPlatform {
    LinuxX86_64,
    LinuxAarch64,
    MacosAarch64,
}

impl CapnpPlatform {
    /// Returns the platform on which the build script itself is running.
    fn current_host() -> Option<Self> {
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") => Some(Self::LinuxX86_64),
            ("linux", "aarch64") => Some(Self::LinuxAarch64),
            ("macos", "aarch64") => Some(Self::MacosAarch64),
            _ => None,
        }
    }

    fn binary_name(self) -> &'static str {
        match self {
            Self::LinuxX86_64 => "capnp_linux_x86_64",
            Self::LinuxAarch64 => "capnp_linux_aarch64",
            Self::MacosAarch64 => "capnp_macos_aarch64",
        }
    }
}

/// Error returned when a Rust target triple has no bundled Cap'n Proto binary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnsupportedCapnpTarget {
    target: String,
}

impl UnsupportedCapnpTarget {
    pub fn target(&self) -> &str {
        &self.target
    }
}

impl fmt::Display for UnsupportedCapnpTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "unsupported Cap'n Proto target {:?}; supported targets: \
             x86_64-unknown-linux-gnu, aarch64-unknown-linux-gnu, \
             aarch64-apple-darwin",
            self.target
        )
    }
}

impl std::error::Error for UnsupportedCapnpTarget {}

impl TryFrom<&str> for CapnpPlatform {
    type Error = UnsupportedCapnpTarget;

    fn try_from(target: &str) -> Result<Self, Self::Error> {
        match target {
            "x86_64-unknown-linux-gnu" => Ok(Self::LinuxX86_64),
            "aarch64-unknown-linux-gnu" => Ok(Self::LinuxAarch64),
            "aarch64-apple-darwin" => Ok(Self::MacosAarch64),
            _ => Err(UnsupportedCapnpTarget {
                target: target.to_string(),
            }),
        }
    }
}

/// The tools dir holding the bundled Cap'n Proto compilers:
/// `peppy-config-model/tools` inside [`peppy_shared_dir`].
fn bundled_tools_dir() -> PathBuf {
    peppy_shared_dir().join(CONFIG_MODEL_CRATE).join("tools")
}

/// Path to the bundled Cap'n Proto compiler that runs on the machine
/// executing the current build script.
///
/// Schema compilation always goes through this function: the generated Rust
/// source is identical for every cargo target, so the compiler is picked by
/// build host, never by target triple. On a cross-compile the target's
/// binary cannot execute on the build machine; [`bundled_capnp_for_embedding`]
/// serves the one consumer that ships the target's binary inside the
/// artifact instead of running it.
///
/// Emits a `cargo::rerun-if-changed` directive for the binary so a compiler
/// update triggers fresh code generation. Panics when the host platform has no
/// bundled compiler or `bundled_tools_dir` does not hold it, because a build
/// script cannot recover from either.
pub fn host_capnp_for_execution() -> PathBuf {
    let platform = CapnpPlatform::current_host().unwrap_or_else(|| {
        panic!(
            "no bundled capnp compiler runs on build host {}/{}; supported hosts: \
             linux/x86_64, linux/aarch64, macos/aarch64",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    });
    let binary_path = existing_bundled_capnp(platform);
    println!("cargo::rerun-if-changed={}", binary_path.display());
    binary_path
}

/// Path to the bundled Cap'n Proto compiler built for `target`, for embedding
/// into the compiled artifact.
///
/// The returned binary is payload, not a tool: on a cross-compile it does not
/// run on the build machine, so it must never be executed by a build script.
/// Build scripts that run the compiler use [`host_capnp_for_execution`].
/// Returns [`UnsupportedCapnpTarget`] when `target` has no bundled compiler,
/// and panics when the target is supported but the binary file is absent from
/// `bundled_tools_dir`, because that means the checkout itself is broken.
pub fn bundled_capnp_for_embedding(target: &str) -> Result<PathBuf, UnsupportedCapnpTarget> {
    let platform = CapnpPlatform::try_from(target)?;
    Ok(existing_bundled_capnp(platform))
}

/// Path to the bundled compiler for `platform`, which must exist: every
/// supported platform ships its binary in [`bundled_tools_dir`], so a missing
/// file means the tree itself is broken.
fn existing_bundled_capnp(platform: CapnpPlatform) -> PathBuf {
    let binary_path = bundled_tools_dir().join(platform.binary_name());
    assert!(
        binary_path.exists(),
        "bundled capnp binary missing at {}; add it to \
         peppy-shared/peppy-config-model/tools/",
        binary_path.display()
    );
    binary_path
}

/// Crate whose presence marks a directory as `peppy-shared`: every layout of
/// the shared crates keeps it, because it carries the bundled tools.
const CONFIG_MODEL_CRATE: &str = "peppy-config-model";

/// Where the `peppy` workspace keeps `peppy-shared`, relative to its root.
const PEPPY_SHARED_IN_WORKSPACE: &str = "peppy-shared";

/// Locate the `peppy-shared` directory: the one holding every shared crate
/// (`peppylib-rs`, `peppy-config-model`, `core-node-api`,
/// `peppy-messaging-interface`, `peppylib-py`, ...).
///
/// The directory is found when the calling build script or test runs, by
/// walking up from the `CARGO_MANIFEST_DIR` cargo sets for that run (see
/// `find_peppy_shared_dir`). It is never baked in at compile time: cargo
/// reuses a compiled `build-helpers` across every checkout that shares a
/// target directory, so a compile-time path would name whichever checkout
/// compiled the crate instead of the one being built.
///
/// Consumers such as `generator`'s build script use this to find the shared
/// crate source trees they embed, giving one source of truth instead of a
/// relative path duplicated at every call site. Panics when
/// `CARGO_MANIFEST_DIR` is unset or no `peppy-shared` directory is reachable
/// from it, because a build script cannot recover from either.
pub fn peppy_shared_dir() -> PathBuf {
    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect(
        "CARGO_MANIFEST_DIR not set; peppy_shared_dir must be called from a build script or test",
    ));
    // Deployed flat-cache layouts reach crates through symlinks, so the walk
    // starts from the real location of the manifest dir.
    let manifest_dir = manifest_dir.canonicalize().unwrap_or(manifest_dir);
    find_peppy_shared_dir(&manifest_dir).unwrap_or_else(|| {
        panic!(
            "no peppy-shared directory reachable from {}: no ancestor holds \
             {CONFIG_MODEL_CRATE} or {PEPPY_SHARED_IN_WORKSPACE}/{CONFIG_MODEL_CRATE}",
            manifest_dir.display()
        )
    })
}

/// Finds the `peppy-shared` directory nearest to `start`, walking up through
/// its ancestors. Each ancestor is checked two ways:
///   - It holds the shared crates itself. This covers a crate inside
///     `peppy-shared`, whether in a working checkout or in the whole-repository
///     checkout cargo makes for a git dependency (as `platform-backend` pulls
///     `core-node-api`), and deployed flat-cache layouts that copy each crate
///     next to `peppy-config-model` under a directory of any name.
///   - It is the `peppy` workspace root, which keeps the tree at
///     `peppy-shared`. This covers the workspace crates outside the tree, such
///     as `crates/encoding-internal`.
fn find_peppy_shared_dir(start: &Path) -> Option<PathBuf> {
    start.ancestors().find_map(|ancestor| {
        [
            ancestor.to_path_buf(),
            ancestor.join(PEPPY_SHARED_IN_WORKSPACE),
        ]
        .into_iter()
        .find(|candidate| candidate.join(CONFIG_MODEL_CRATE).is_dir())
    })
}

/// One commit of a git repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCommit {
    /// The URL that cargo fetches the repository from.
    pub repository: String,
    /// The full hash of the commit.
    pub commit: String,
}

/// Where [`cargo_install_binary`] takes the crate of a binary from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CrateSource {
    /// A version of the crate on crates.io.
    Registry { version: String },
    /// A commit of a git repository that holds the crate. The install uses the
    /// `Cargo.lock` of that commit (`--locked`), so the binary has the
    /// dependencies that the repository tested.
    Git(GitCommit),
}

impl CrateSource {
    /// What tells two builds of a binary apart: the version or the commit. It
    /// is part of the cache key, so each source has its own cached binary.
    fn build_id(&self) -> &str {
        match self {
            Self::Registry { version } => version,
            Self::Git(git) => &git.commit,
        }
    }

    /// The arguments of `cargo install` that select the crate `name`.
    fn install_args(&self, name: &str) -> Vec<String> {
        match self {
            Self::Registry { version } => vec![format!("{name}@{version}")],
            Self::Git(git) => vec![
                "--git".to_string(),
                git.repository.clone(),
                "--rev".to_string(),
                git.commit.clone(),
                "--locked".to_string(),
                name.to_string(),
            ],
        }
    }
}

/// Why [`locked_git_commit`] found no git commit for a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockedSourceError {
    /// The lockfile has no package of that name.
    Missing,
    /// The lockfile has more than one package of that name.
    Ambiguous { count: usize },
    /// The package does not come from a git repository: it comes from a
    /// registry (`source` names it) or from a path (no `source`).
    NotGit { source: Option<String> },
    /// The `source` of the package is not `git+<repository>[?<query>]#<commit>`.
    Malformed { source: String },
}

impl fmt::Display for LockedSourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => write!(f, "the lockfile has no such package"),
            Self::Ambiguous { count } => {
                write!(f, "the lockfile has {count} packages of that name")
            }
            Self::NotGit {
                source: Some(source),
            } => {
                write!(
                    f,
                    "the package comes from `{source}`, not from a git repository"
                )
            }
            Self::NotGit { source: None } => {
                write!(
                    f,
                    "the package comes from a path, not from a git repository"
                )
            }
            Self::Malformed { source } => write!(
                f,
                "the source `{source}` is not `git+<repository>[?<query>]#<commit>`"
            ),
        }
    }
}

impl std::error::Error for LockedSourceError {}

/// The git commit that the `Cargo.lock` text `lockfile` resolves `package` to.
///
/// Cargo writes a git package as `source = "git+<repository>?branch=<name>#<commit>"`
/// (the query names the reference of the manifest and is absent for the
/// default branch). The commit after `#` is the one that the lockfile pins.
pub fn locked_git_commit(lockfile: &str, package: &str) -> Result<GitCommit, LockedSourceError> {
    let sources: Vec<Option<&str>> = locked_packages(lockfile)
        .filter(|locked| locked.name == package)
        .map(|locked| locked.source)
        .collect();
    let source = match sources.as_slice() {
        [] => return Err(LockedSourceError::Missing),
        [source] => *source,
        _ => {
            return Err(LockedSourceError::Ambiguous {
                count: sources.len(),
            });
        }
    };
    let Some(git) = source.and_then(|source| source.strip_prefix("git+")) else {
        return Err(LockedSourceError::NotGit {
            source: source.map(str::to_string),
        });
    };
    let malformed = || LockedSourceError::Malformed {
        source: format!("git+{git}"),
    };
    let (location, commit) = git.split_once('#').ok_or_else(malformed)?;
    let repository = location.split_once('?').map_or(location, |(url, _)| url);
    if repository.is_empty() || !is_full_commit_hash(commit) {
        return Err(malformed());
    }
    Ok(GitCommit {
        repository: repository.to_string(),
        commit: commit.to_string(),
    })
}

/// A `Cargo.lock` file and its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lockfile {
    pub path: PathBuf,
    pub text: String,
}

/// Why [`agreed_locked_git_commit`] found no single git commit for a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockedCommitsError {
    /// No lockfile has the package.
    Missing,
    /// The lockfile at `path` has the package, but no git commit for it.
    Source {
        path: PathBuf,
        error: LockedSourceError,
    },
    /// The lockfiles that have the package lock it to different commits.
    Disagree { commits: Vec<(PathBuf, GitCommit)> },
}

impl fmt::Display for LockedCommitsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => write!(f, "no lockfile has the package"),
            Self::Source { path, error } => write!(f, "{}: {error}", path.display()),
            Self::Disagree { commits } => {
                let each: Vec<String> = commits
                    .iter()
                    .map(|(path, git)| {
                        format!("{} has {}@{}", path.display(), git.repository, git.commit)
                    })
                    .collect();
                write!(
                    f,
                    "the lockfiles lock the package to different commits: {}",
                    each.join("; ")
                )
            }
        }
    }
}

impl std::error::Error for LockedCommitsError {}

/// The git commit that every lockfile of `lockfiles` that has `package` locks
/// it to. A lockfile without the package does not count.
///
/// A crate can be read by more than one workspace: a build of the `peppy`
/// workspace compiles `pmi` from `peppy-shared`, which has a lockfile of its
/// own, so the lockfile nearest to the crate is not always the lockfile of the
/// build. Requiring the lockfiles to agree makes the commit the same for each
/// build.
pub fn agreed_locked_git_commit(
    lockfiles: &[Lockfile],
    package: &str,
) -> Result<GitCommit, LockedCommitsError> {
    let mut commits = Vec::new();
    for lockfile in lockfiles {
        match locked_git_commit(&lockfile.text, package) {
            Ok(git) => commits.push((lockfile.path.clone(), git)),
            Err(LockedSourceError::Missing) => {}
            Err(error) => {
                return Err(LockedCommitsError::Source {
                    path: lockfile.path.clone(),
                    error,
                });
            }
        }
    }
    let Some((_, first)) = commits.first() else {
        return Err(LockedCommitsError::Missing);
    };
    if commits.iter().any(|(_, git)| git != first) {
        return Err(LockedCommitsError::Disagree { commits });
    }
    Ok(first.clone())
}

/// The lockfile of each workspace in `start_dir` or above it that builds the
/// path package `package`, nearest first. Pass the directory of the package.
///
/// Cargo locks a package that a workspace builds from its path with no
/// `source`, and a package from a registry or a git repository with its
/// source. So a `Cargo.lock` above a crate is the lockfile of a build of that
/// crate only when it locks the crate with no source: the lockfile of another
/// project in a directory above the checkout does not count.
///
/// The walk ends at the root of the checkout of the package, the first
/// directory that has a `.git` entry (a directory in a clone, a file in a
/// worktree). A lockfile above it belongs to another checkout, also when that
/// checkout has a package of the same name: a worktree in the main checkout
/// of the same repository. Without a `.git` entry, the walk goes up to `/`.
///
/// A path that is not a file does not count. A file that this process cannot
/// read as text does not count either: cargo, which runs as the same user,
/// cannot read it, so it is the lockfile of no build of this user.
pub fn lockfiles_building_path_package(start_dir: &Path, package: &str) -> Vec<Lockfile> {
    let mut lockfiles = Vec::new();
    for dir in start_dir.ancestors() {
        let path = dir.join("Cargo.lock");
        if path.is_file()
            && let Ok(text) = std::fs::read_to_string(&path)
            && locks_path_package(&text, package)
        {
            lockfiles.push(Lockfile { path, text });
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    lockfiles
}

/// Whether the `Cargo.lock` text `lockfile` locks `package` with no `source`,
/// that is, from a path of its workspace.
fn locks_path_package(lockfile: &str, package: &str) -> bool {
    locked_packages(lockfile).any(|locked| locked.name == package && locked.source.is_none())
}

/// The `name` and the `source` of a `[[package]]` table of a `Cargo.lock`.
struct LockedPackage<'a> {
    name: &'a str,
    source: Option<&'a str>,
}

/// Each `[[package]]` table of the `Cargo.lock` text `lockfile`. Cargo writes
/// one `key = "value"` line for each string key of a package, so a line reader
/// gets the two keys without a TOML parser.
fn locked_packages(lockfile: &str) -> impl Iterator<Item = LockedPackage<'_>> {
    lockfile.split("[[package]]").skip(1).filter_map(|table| {
        let table = table.split("\n[").next().unwrap_or(table);
        Some(LockedPackage {
            name: string_key(table, "name")?,
            source: string_key(table, "source"),
        })
    })
}

/// The value of the line `key = "<value>"` of a lockfile table.
fn string_key<'a>(table: &'a str, key: &str) -> Option<&'a str> {
    table.lines().find_map(|line| {
        let (line_key, value) = line.split_once(" = ")?;
        (line_key.trim() == key).then_some(())?;
        value.trim().strip_prefix('"')?.strip_suffix('"')
    })
}

/// A SHA-1 commit hash in full: 40 lowercase hexadecimal digits, as cargo
/// writes it.
fn is_full_commit_hash(commit: &str) -> bool {
    commit.len() == 40
        && commit
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Compile a Rust binary with `cargo install`, with cross-compilation support,
/// from crates.io or from a commit of a git repository (see [`CrateSource`]).
///
/// Returns `Some(path)` to the cached binary on success, `None` on failure.
/// Uses a separate `CARGO_TARGET_DIR` to avoid lock conflicts with the outer
/// cargo build. Concurrent installs of the same tool sharing a `cache_dir`
/// (for example, two worktrees building at once) are serialized with a file
/// lock (acquisition blocks until the lock is free and panics if the lock
/// cannot be taken), and the cached binary is published with an atomic
/// rename so a concurrent reader can never observe a partially written file.
pub fn cargo_install_binary(
    name: &str,
    source: &CrateSource,
    target: &str,
    cache_dir: &Path,
) -> Option<PathBuf> {
    // Cargo sets $CARGO to the exact cargo that launched this build script. Run
    // the nested install with that same binary so it matches the outer build's
    // toolchain instead of whatever cargo happens to come first on PATH.
    let cargo_program = std::env::var_os("CARGO").map(PathBuf::from);
    let cargo_program = cargo_program.as_deref().unwrap_or(Path::new("cargo"));
    cargo_install_binary_with(cargo_program, name, source, target, cache_dir)
}

/// Implementation of [`cargo_install_binary`] with the cargo executable made
/// explicit, so tests can substitute a fixture script.
fn cargo_install_binary_with(
    cargo_program: &Path,
    name: &str,
    source: &CrateSource,
    target: &str,
    cache_dir: &Path,
) -> Option<PathBuf> {
    fn use_cached(name: &str, cached_binary: PathBuf) -> PathBuf {
        crate::progress!("Using cached {name} binary from {cached_binary:?}");
        cached_binary
    }

    let build_id = source.build_id();
    let cached_binary = cache_dir.join(format!("{name}-{build_id}-{target}"));

    if cached_binary.exists() {
        return Some(use_cached(name, cached_binary));
    }

    // Serialize concurrent installs sharing this cache dir, then re-check:
    // another process may have populated the cache while we waited. The lock
    // is keyed by name alone because the install/build temp dirs below are
    // shared by all versions and targets of the tool.
    let _lock = acquire_file_lock(&cache_dir.join(format!("{name}.lock")));
    if cached_binary.exists() {
        return Some(use_cached(name, cached_binary));
    }

    crate::progress!(
        "Compiling {name} {build_id} from source for {target} (this may take several minutes)..."
    );

    let install_root = cache_dir.join(format!("{name}-install-tmp"));
    let cargo_target_dir = cache_dir.join(format!("cargo-build-{name}"));

    // Clean up any previous partial install
    let _ = std::fs::remove_dir_all(&install_root);
    let _ = std::fs::create_dir_all(&install_root);
    let _ = std::fs::create_dir_all(&cargo_target_dir);

    // Guards ensure temp directories are cleaned up on all exit paths.
    let _install_guard = CleanupDir(install_root.clone());
    let _target_guard = CleanupDir(cargo_target_dir.clone());

    let mut cmd = Command::new(cargo_program);
    cmd.arg("install")
        .args(source.install_args(name))
        .args(["--target", target, "--root"])
        .arg(&install_root)
        .env("CARGO_TARGET_DIR", &cargo_target_dir);

    let label = format!("cargo-install-{name}");
    let output = run_command_streaming(&mut cmd, &label);
    if !output.success {
        return None;
    }

    let built_binary = install_root.join("bin").join(name);
    if !built_binary.exists() {
        println!(
            "cargo::warning=cargo install succeeded but binary not found at {}",
            built_binary.display()
        );
        return None;
    }

    // Publish atomically: stage next to the cache key, then rename onto it,
    // so the lock-free fast path above never observes a torn binary. The
    // fixed staging name cannot collide, because staging only happens under
    // the lock, and a leftover from a killed build is truncated by the copy.
    let staged = cache_dir.join(format!("{name}-{build_id}-{target}.tmp"));
    let published = std::fs::copy(&built_binary, &staged)
        .and_then(|_| std::fs::rename(&staged, &cached_binary));
    if let Err(e) = published {
        let _ = std::fs::remove_file(&staged);
        println!("cargo::warning=Failed to cache compiled {name} binary: {e}");
        return None;
    }

    crate::progress!("Successfully compiled and cached {name} {build_id} for {target}");
    Some(cached_binary)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RERUN_DIRECTIVE: &str = "cargo::rerun-if-env-changed=PEPPY_GIT_TAG";
    const SUPPORTED_CAPNP_PLATFORMS: [CapnpPlatform; 3] = [
        CapnpPlatform::LinuxX86_64,
        CapnpPlatform::LinuxAarch64,
        CapnpPlatform::MacosAarch64,
    ];

    #[test]
    fn git_tag_directives_emits_rustc_env_then_rerun_for_nonempty_tag() {
        assert_eq!(
            git_tag_directives(Some("v1.2.3")),
            ["cargo::rustc-env=PEPPY_GIT_TAG=v1.2.3", RERUN_DIRECTIVE]
        );
    }

    #[test]
    fn git_tag_directives_emits_only_rerun_when_tag_unset() {
        assert_eq!(git_tag_directives(None), [RERUN_DIRECTIVE]);
    }

    #[test]
    fn git_tag_directives_emits_only_rerun_when_tag_empty() {
        assert_eq!(git_tag_directives(Some("")), [RERUN_DIRECTIVE]);
    }

    /// Creates every directory of `relative_dirs` under `root`.
    fn create_dirs(root: &Path, relative_dirs: &[&str]) {
        for relative_dir in relative_dirs {
            std::fs::create_dir_all(root.join(relative_dir)).expect("create layout dir");
        }
    }

    /// Lays out a `peppy` workspace under `root`: the shared tree plus one
    /// workspace crate outside it.
    fn create_workspace(root: &Path) {
        create_dirs(
            root,
            &[
                "crates/encoding-internal",
                "peppy-shared/peppy-config-model",
                "peppy-shared/core-node-api",
            ],
        );
    }

    #[test]
    fn find_peppy_shared_dir_resolves_a_crate_inside_the_tree() {
        let root = tempfile::tempdir().expect("temp dir");
        create_workspace(root.path());
        let shared = root.path().join("peppy-shared");
        assert_eq!(
            find_peppy_shared_dir(&shared.join("core-node-api")),
            Some(shared)
        );
    }

    #[test]
    fn find_peppy_shared_dir_resolves_a_workspace_crate_outside_the_tree() {
        let root = tempfile::tempdir().expect("temp dir");
        create_workspace(root.path());
        assert_eq!(
            find_peppy_shared_dir(&root.path().join("crates/encoding-internal")),
            Some(root.path().join("peppy-shared"))
        );
    }

    #[test]
    fn find_peppy_shared_dir_resolves_a_flat_cache_under_any_dir_name() {
        let root = tempfile::tempdir().expect("temp dir");
        create_dirs(
            root.path(),
            &["libs-cache/peppy-config-model", "libs-cache/core-node-api"],
        );
        assert_eq!(
            find_peppy_shared_dir(&root.path().join("libs-cache/core-node-api")),
            Some(root.path().join("libs-cache"))
        );
    }

    #[test]
    fn find_peppy_shared_dir_keeps_each_checkout_on_its_own_tree() {
        // Two checkouts of the same workspace share one compiled build-helpers
        // when they share a target dir, so the answer must follow the start dir.
        let first = tempfile::tempdir().expect("temp dir");
        let second = tempfile::tempdir().expect("temp dir");
        create_workspace(first.path());
        create_workspace(second.path());
        for checkout in [first.path(), second.path()] {
            assert_eq!(
                find_peppy_shared_dir(&checkout.join("crates/encoding-internal")),
                Some(checkout.join("peppy-shared"))
            );
        }
    }

    #[test]
    fn find_peppy_shared_dir_prefers_the_nearest_tree() {
        let root = tempfile::tempdir().expect("temp dir");
        create_workspace(root.path());
        create_dirs(
            root.path(),
            &["libs-cache/peppy-config-model", "libs-cache/core-node-api"],
        );
        assert_eq!(
            find_peppy_shared_dir(&root.path().join("libs-cache/core-node-api")),
            Some(root.path().join("libs-cache"))
        );
    }

    #[test]
    fn find_peppy_shared_dir_ignores_a_marker_that_is_not_a_directory() {
        let root = tempfile::tempdir().expect("temp dir");
        create_dirs(root.path(), &["libs-cache/core-node-api"]);
        std::fs::write(root.path().join("libs-cache/peppy-config-model"), b"")
            .expect("create marker file");
        assert_eq!(
            find_peppy_shared_dir(&root.path().join("libs-cache/core-node-api")),
            None
        );
    }

    #[test]
    fn find_peppy_shared_dir_returns_none_when_no_tree_is_reachable() {
        let root = tempfile::tempdir().expect("temp dir");
        create_dirs(root.path(), &["crates/encoding-internal"]);
        assert_eq!(
            find_peppy_shared_dir(&root.path().join("crates/encoding-internal")),
            None
        );
    }

    #[test]
    fn host_capnp_for_execution_returns_the_host_platform_binary() {
        let host_platform = CapnpPlatform::current_host().expect("supported build host");
        let path = host_capnp_for_execution();
        assert!(path.exists(), "{} should exist", path.display());
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some(host_platform.binary_name())
        );
    }

    #[test]
    fn bundled_capnp_for_embedding_resolves_every_supported_target() {
        for target in [
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-gnu",
            "aarch64-apple-darwin",
        ] {
            let path = bundled_capnp_for_embedding(target).expect(target);
            assert!(path.exists(), "{} should exist", path.display());
        }
    }

    #[test]
    fn bundled_capnp_for_embedding_rejects_unsupported_target() {
        let error = bundled_capnp_for_embedding("x86_64-pc-windows-msvc").expect_err("windows");
        assert_eq!(error.target(), "x86_64-pc-windows-msvc");
    }

    #[test]
    fn capnp_platform_parses_every_supported_target() {
        for (target, expected) in [
            ("x86_64-unknown-linux-gnu", CapnpPlatform::LinuxX86_64),
            ("aarch64-unknown-linux-gnu", CapnpPlatform::LinuxAarch64),
            ("aarch64-apple-darwin", CapnpPlatform::MacosAarch64),
        ] {
            assert_eq!(CapnpPlatform::try_from(target), Ok(expected), "{target}");
        }
    }

    #[test]
    fn capnp_platform_rejects_unsupported_or_malformed_targets() {
        for target in [
            "",
            "x86_64-pc-windows-msvc",
            "x86_64-apple-darwin",
            "arm-unknown-linux-gnueabihf",
            "linux-x86_64",
        ] {
            let error = CapnpPlatform::try_from(target).expect_err(target);
            assert_eq!(error.target(), target);
        }
    }

    #[test]
    fn bundled_tools_dir_holds_every_supported_platform_binary() {
        for platform in SUPPORTED_CAPNP_PLATFORMS {
            assert!(
                bundled_tools_dir().join(platform.binary_name()).exists(),
                "expected a bundled capnp binary for {platform:?}"
            );
        }
    }

    #[test]
    fn bundled_capnp_binaries_are_version_1_5_0() {
        const EXPECTED_VERSION: &[u8] = b"Cap'n Proto version 1.5.0";

        for platform in SUPPORTED_CAPNP_PLATFORMS {
            let path = bundled_tools_dir().join(platform.binary_name());
            let binary = std::fs::read(&path).expect("read bundled capnp binary");
            assert!(
                binary
                    .windows(EXPECTED_VERSION.len())
                    .any(|window| window == EXPECTED_VERSION),
                "{} does not contain the expected Cap'n Proto version",
                path.display()
            );
        }
    }

    #[test]
    fn peppy_shared_dir_contains_sibling_crates() {
        // The locator must point at the real `peppy-shared` dir: the place that
        // holds this crate alongside its siblings. Assert via crates that always
        // exist so consumers (e.g. generator) can rely on joining a sibling name.
        let shared = peppy_shared_dir();
        for sibling in ["build-helpers", "peppy-config-model", "peppylib-rs"] {
            assert!(
                shared.join(sibling).is_dir(),
                "peppy_shared_dir() should contain {sibling}, got {}",
                shared.display()
            );
        }
    }

    #[test]
    fn cargo_install_binary_returns_cached_binary_without_installing() {
        let dir = tempfile::tempdir().expect("temp dir");
        // Pre-populating the `{name}-{version}-{target}` cache key must
        // short-circuit the install; this pins the filename contract that
        // peppy-messaging-interface and generator-internal build scripts rely on. The
        // missing cargo program makes a fast-path regression fail fast
        // instead of invoking the real cargo against the network.
        let cached = dir.path().join("mytool-1.0.0-x86_64-unknown-linux-gnu");
        std::fs::write(&cached, b"cached").expect("pre-populate cache");
        assert_eq!(
            cargo_install_binary_with(
                &dir.path().join("no-such-cargo"),
                "mytool",
                &registry("1.0.0"),
                "x86_64-unknown-linux-gnu",
                dir.path()
            ),
            Some(cached)
        );
    }

    #[test]
    fn a_git_source_has_a_cached_binary_for_each_commit() {
        let dir = tempfile::tempdir().expect("temp dir");
        let cached = dir
            .path()
            .join(format!("mytool-{COMMIT}-x86_64-unknown-linux-gnu"));
        std::fs::write(&cached, b"cached").expect("pre-populate cache");
        assert_eq!(
            cargo_install_binary_with(
                &dir.path().join("no-such-cargo"),
                "mytool",
                &git_source(),
                "x86_64-unknown-linux-gnu",
                dir.path()
            ),
            Some(cached)
        );
    }

    const REPOSITORY: &str = "https://github.com/example/mytool";
    const COMMIT: &str = "2e802a3c18d1713e97e95e02c7723885bd4de1d4";

    fn registry(version: &str) -> CrateSource {
        CrateSource::Registry {
            version: version.to_string(),
        }
    }

    fn git_source() -> CrateSource {
        CrateSource::Git(GitCommit {
            repository: REPOSITORY.to_string(),
            commit: COMMIT.to_string(),
        })
    }

    /// Writes an executable shell script that stands in for `cargo` so the
    /// install paths can be tested without network access or PATH mutation.
    ///
    /// The script is written by a child shell rather than `std::fs::write`:
    /// a write fd opened in this multithreaded test process leaks into
    /// children forked concurrently by other tests, and exec'ing a file
    /// somebody still holds open for writing fails with ETXTBSY.
    #[cfg(unix)]
    fn write_fake_cargo(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("fake-cargo");
        let status = Command::new("sh")
            .args(["-c", r#"printf '%s' "$1" > "$2" && chmod 755 "$2""#, "sh"])
            .arg(format!("#!/bin/sh\n{body}\n"))
            .arg(&path)
            .status()
            .expect("write fixture script");
        assert!(status.success(), "fixture script write failed");
        path
    }

    #[cfg(unix)]
    fn temp_cache_dir(dir: &Path) -> PathBuf {
        let cache = dir.join("cache");
        std::fs::create_dir_all(&cache).expect("create cache dir");
        cache
    }

    /// The body of a fake `cargo` whose `install` succeeds: it writes
    /// `bin/mytool` under the `--root` it is given.
    const FAKE_INSTALL: &str = r#"root=""
while [ $# -gt 0 ]; do
  if [ "$1" = "--root" ]; then root="$2"; shift; fi
  shift
done
mkdir -p "$root/bin"
printf fake-binary > "$root/bin/mytool""#;

    #[cfg(unix)]
    #[test]
    fn cargo_install_binary_with_caches_built_binary_and_cleans_temp_dirs() {
        let dir = tempfile::tempdir().expect("temp dir");
        let script = write_fake_cargo(dir.path(), FAKE_INSTALL);
        let cache = temp_cache_dir(dir.path());

        let result =
            cargo_install_binary_with(&script, "mytool", &registry("1.0.0"), "test-target", &cache);

        let cached = cache.join("mytool-1.0.0-test-target");
        assert_eq!(result, Some(cached.clone()));
        assert_eq!(std::fs::read(&cached).expect("read cached"), b"fake-binary");
        assert!(!cache.join("mytool-install-tmp").exists());
        assert!(!cache.join("cargo-build-mytool").exists());
    }

    #[cfg(unix)]
    #[test]
    fn cargo_install_binary_with_returns_none_on_install_failure() {
        let dir = tempfile::tempdir().expect("temp dir");
        let script = write_fake_cargo(dir.path(), "exit 1");
        let cache = temp_cache_dir(dir.path());

        assert_eq!(
            cargo_install_binary_with(&script, "mytool", &registry("1.0.0"), "test-target", &cache),
            None
        );
        assert!(!cache.join("mytool-install-tmp").exists());
        assert!(!cache.join("cargo-build-mytool").exists());
    }

    /// The arguments that `cargo_install_binary_with` gives to a fake `cargo`
    /// ([`FAKE_INSTALL`]) that first writes them, one for each line, to
    /// `args.txt` next to it.
    #[cfg(unix)]
    fn install_args_of(source: &CrateSource) -> Vec<String> {
        let dir = tempfile::tempdir().expect("temp dir");
        let args_file = dir.path().join("args.txt");
        let script = write_fake_cargo(
            dir.path(),
            &format!(
                "printf '%s\\n' \"$@\" > '{}'\n{FAKE_INSTALL}",
                args_file.display()
            ),
        );
        let cache = temp_cache_dir(dir.path());
        cargo_install_binary_with(&script, "mytool", source, "test-target", &cache)
            .expect("the fake install succeeds");
        let args = std::fs::read_to_string(&args_file).expect("read the arguments");
        let install_root = cache.join("mytool-install-tmp");
        args.lines()
            .map(|arg| arg.replace(install_root.to_str().expect("UTF-8 path"), "<root>"))
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn a_registry_source_installs_the_version_of_crates_io() {
        assert_eq!(
            install_args_of(&registry("1.0.0")),
            [
                "install",
                "mytool@1.0.0",
                "--target",
                "test-target",
                "--root",
                "<root>"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_git_source_installs_the_commit_with_its_lockfile() {
        assert_eq!(
            install_args_of(&git_source()),
            [
                "install",
                "--git",
                REPOSITORY,
                "--rev",
                COMMIT,
                "--locked",
                "mytool",
                "--target",
                "test-target",
                "--root",
                "<root>",
            ]
        );
    }

    /// A lockfile as cargo writes it: a git package with the branch of its
    /// manifest, a package of the same repository whose name starts with the
    /// name of the first, a registry package and a path package.
    const LOCKFILE: &str = r#"# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 4

[[package]]
name = "mytool"
version = "1.10.2"
source = "git+https://github.com/example/mytool?branch=main#2e802a3c18d1713e97e95e02c7723885bd4de1d4"
dependencies = [
 "mytool-ext",
 "serde",
]

[[package]]
name = "mytool-ext"
version = "1.10.2"
source = "git+https://github.com/example/mytool#0123456789abcdef0123456789abcdef01234567"

[[package]]
name = "serde"
version = "1.0.228"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "9a8e94ea7f378bd32cbbd37198a4a91436180c5bb472411e48b5ec2e2124ae9e"

[[package]]
name = "local"
version = "0.1.0"
dependencies = [
 "mytool",
]
"#;

    #[test]
    fn the_locked_commit_of_a_git_package_drops_the_reference_of_the_manifest() {
        assert_eq!(
            locked_git_commit(LOCKFILE, "mytool"),
            Ok(GitCommit {
                repository: REPOSITORY.to_string(),
                commit: COMMIT.to_string(),
            })
        );
        assert_eq!(
            locked_git_commit(LOCKFILE, "mytool-ext"),
            Ok(GitCommit {
                repository: REPOSITORY.to_string(),
                commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
            })
        );
    }

    /// The shared crates name honez by a branch of its fork, and the crates
    /// of a node of a release by the tag of the release.
    #[test]
    fn the_locked_commit_of_a_package_named_by_a_reference_drops_the_reference() {
        for reference in ["branch=main", "tag=peppy-release%2Fv0.43.0"] {
            let lockfile = format!(
                "version = 4\n\n[[package]]\nname = \"mytool\"\nversion = \"1.10.2\"\n\
                 source = \"git+{REPOSITORY}?{reference}#{COMMIT}\"\n"
            );
            assert_eq!(
                locked_git_commit(&lockfile, "mytool"),
                Ok(GitCommit {
                    repository: REPOSITORY.to_string(),
                    commit: COMMIT.to_string(),
                }),
                "{reference}"
            );
        }
    }

    #[test]
    fn a_package_that_is_not_from_git_has_no_locked_commit() {
        assert_eq!(
            locked_git_commit(LOCKFILE, "serde"),
            Err(LockedSourceError::NotGit {
                source: Some("registry+https://github.com/rust-lang/crates.io-index".to_string()),
            })
        );
        assert_eq!(
            locked_git_commit(LOCKFILE, "local"),
            Err(LockedSourceError::NotGit { source: None })
        );
        assert_eq!(
            locked_git_commit(LOCKFILE, "absent"),
            Err(LockedSourceError::Missing)
        );
    }

    #[test]
    fn two_packages_of_one_name_have_no_locked_commit() {
        let lockfile = format!(
            "{LOCKFILE}\n[[package]]\nname = \"mytool\"\nversion = \"1.10.1\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
        );
        assert_eq!(
            locked_git_commit(&lockfile, "mytool"),
            Err(LockedSourceError::Ambiguous { count: 2 })
        );
    }

    #[test]
    fn a_git_source_without_a_full_commit_is_malformed() {
        for source in [
            "git+https://github.com/example/mytool?branch=main",
            "git+https://github.com/example/mytool#2e802a3c",
            "git+https://github.com/example/mytool#2E802A3C18D1713E97E95E02C7723885BD4DE1D4",
            "git+#2e802a3c18d1713e97e95e02c7723885bd4de1d4",
        ] {
            let lockfile = format!("[[package]]\nname = \"mytool\"\nsource = \"{source}\"\n");
            assert_eq!(
                locked_git_commit(&lockfile, "mytool"),
                Err(LockedSourceError::Malformed {
                    source: source.to_string()
                }),
                "{source}"
            );
        }
    }

    fn lockfile(path: &str, text: &str) -> Lockfile {
        Lockfile {
            path: PathBuf::from(path),
            text: text.to_string(),
        }
    }

    /// A lockfile that locks `mytool` to `commit` of [`REPOSITORY`].
    fn lockfile_at(path: &str, commit: &str) -> Lockfile {
        lockfile(
            path,
            &format!(
                "[[package]]\nname = \"mytool\"\nversion = \"1.10.2\"\n\
                 source = \"git+{REPOSITORY}?branch=main#{commit}\"\n"
            ),
        )
    }

    const OTHER_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn lockfiles_that_agree_give_their_commit_and_one_without_the_package_does_not_count() {
        let lockfiles = [
            lockfile_at("peppy-shared/Cargo.lock", COMMIT),
            lockfile("other/Cargo.lock", "[[package]]\nname = \"serde\"\n"),
            lockfile_at("Cargo.lock", COMMIT),
        ];
        assert_eq!(
            agreed_locked_git_commit(&lockfiles, "mytool"),
            Ok(GitCommit {
                repository: REPOSITORY.to_string(),
                commit: COMMIT.to_string(),
            })
        );
    }

    #[test]
    fn lockfiles_with_two_commits_disagree_and_name_each() {
        let lockfiles = [
            lockfile_at("peppy-shared/Cargo.lock", COMMIT),
            lockfile_at("Cargo.lock", OTHER_COMMIT),
        ];
        let git = |commit: &str| GitCommit {
            repository: REPOSITORY.to_string(),
            commit: commit.to_string(),
        };
        assert_eq!(
            agreed_locked_git_commit(&lockfiles, "mytool"),
            Err(LockedCommitsError::Disagree {
                commits: vec![
                    (PathBuf::from("peppy-shared/Cargo.lock"), git(COMMIT)),
                    (PathBuf::from("Cargo.lock"), git(OTHER_COMMIT)),
                ],
            })
        );
    }

    #[test]
    fn a_lockfile_with_the_package_from_a_registry_has_no_agreed_commit() {
        let lockfiles = [
            lockfile_at("peppy-shared/Cargo.lock", COMMIT),
            lockfile(
                "Cargo.lock",
                "[[package]]\nname = \"mytool\"\n\
                 source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
            ),
        ];
        assert_eq!(
            agreed_locked_git_commit(&lockfiles, "mytool"),
            Err(LockedCommitsError::Source {
                path: PathBuf::from("Cargo.lock"),
                error: LockedSourceError::NotGit {
                    source: Some(
                        "registry+https://github.com/rust-lang/crates.io-index".to_string()
                    ),
                },
            })
        );
    }

    #[test]
    fn no_lockfile_with_the_package_has_no_agreed_commit() {
        assert_eq!(
            agreed_locked_git_commit(&[lockfile("Cargo.lock", LOCKFILE)], "absent"),
            Err(LockedCommitsError::Missing)
        );
        assert_eq!(
            agreed_locked_git_commit(&[], "mytool"),
            Err(LockedCommitsError::Missing)
        );
    }

    /// A path package with a name that no lockfile outside a test has, so a
    /// `Cargo.lock` above the temporary directory of the host does not count.
    const PATH_PACKAGE: &str = "build-helpers-lockfile-walk-test";

    /// The text of a lockfile that locks [`PATH_PACKAGE`] with `source`, or
    /// with no source (from a path) when `source` is `None`.
    fn lockfile_with_path_package(source: Option<&str>) -> String {
        let source_line = source.map_or(String::new(), |source| format!("source = \"{source}\"\n"));
        format!(
            "version = 4\n\n[[package]]\nname = \"{PATH_PACKAGE}\"\nversion = \"0.1.0\"\n\
             {source_line}\n[[package]]\nname = \"serde\"\nversion = \"1.0.228\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
        )
    }

    /// Writes `text` to `dir/Cargo.lock`, and makes `dir` first.
    fn write_lockfile(dir: &Path, text: &str) -> PathBuf {
        std::fs::create_dir_all(dir).expect("create the lockfile dir");
        let path = dir.join("Cargo.lock");
        std::fs::write(&path, text).expect("write the lockfile");
        path
    }

    #[test]
    fn the_lockfiles_that_build_a_path_package_are_those_that_lock_it_with_no_source() {
        let root = tempfile::tempdir().expect("temp dir");
        let repository = root.path().join("repository");
        let shared = repository.join("shared");
        let package_dir = shared.join("package");
        std::fs::create_dir_all(&package_dir).expect("create the package dir");
        // Another project in a directory above the checkout.
        write_lockfile(root.path(), LOCKFILE);
        let repository_lockfile = write_lockfile(&repository, &lockfile_with_path_package(None));
        let shared_lockfile = write_lockfile(&shared, &lockfile_with_path_package(None));

        let paths: Vec<PathBuf> = lockfiles_building_path_package(&package_dir, PATH_PACKAGE)
            .into_iter()
            .map(|lockfile| lockfile.path)
            .collect();

        assert_eq!(paths, vec![shared_lockfile, repository_lockfile]);
    }

    #[test]
    fn the_walk_ends_at_the_root_of_the_checkout_of_the_package() {
        let root = tempfile::tempdir().expect("temp dir");
        // The main checkout of the repository, which builds the package from its
        // path too, around a worktree of the same repository.
        let main_checkout = root.path().join("main");
        std::fs::create_dir_all(main_checkout.join(".git")).expect("the git directory of a clone");
        write_lockfile(&main_checkout, &lockfile_with_path_package(None));
        let worktree = main_checkout.join(".worktrees").join("feature");
        let package_dir = worktree.join("package");
        std::fs::create_dir_all(&package_dir).expect("create the package dir");
        std::fs::write(
            worktree.join(".git"),
            "gitdir: ../../.git/worktrees/feature\n",
        )
        .expect("the git file of a worktree");
        let worktree_lockfile = write_lockfile(&worktree, &lockfile_with_path_package(None));

        let paths: Vec<PathBuf> = lockfiles_building_path_package(&package_dir, PATH_PACKAGE)
            .into_iter()
            .map(|lockfile| lockfile.path)
            .collect();

        assert_eq!(paths, vec![worktree_lockfile]);
    }

    #[test]
    fn a_lockfile_that_takes_the_package_from_git_or_a_registry_builds_another_copy() {
        let root = tempfile::tempdir().expect("temp dir");
        let package_dir = root.path().join("vendor").join("package");
        std::fs::create_dir_all(&package_dir).expect("create the package dir");
        write_lockfile(
            &root.path().join("vendor"),
            &lockfile_with_path_package(Some(&format!("git+{REPOSITORY}#{COMMIT}"))),
        );
        write_lockfile(
            root.path(),
            &lockfile_with_path_package(Some(
                "registry+https://github.com/rust-lang/crates.io-index",
            )),
        );

        assert_eq!(
            lockfiles_building_path_package(&package_dir, PATH_PACKAGE),
            Vec::new()
        );
    }

    #[test]
    fn a_directory_or_a_file_that_is_not_text_named_cargo_lock_does_not_count() {
        let root = tempfile::tempdir().expect("temp dir");
        let package_dir = root.path().join("text").join("package");
        std::fs::create_dir_all(package_dir.join("Cargo.lock")).expect("a directory named so");
        let text_dir = root.path().join("text");
        std::fs::write(text_dir.join("Cargo.lock"), [0xff, 0xfe, 0x00]).expect("write bytes");
        let lockfile = write_lockfile(root.path(), &lockfile_with_path_package(None));

        assert_eq!(
            lockfiles_building_path_package(&package_dir, PATH_PACKAGE),
            vec![Lockfile {
                path: lockfile,
                text: lockfile_with_path_package(None),
            }]
        );
    }
}
