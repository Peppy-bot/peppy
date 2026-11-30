// The `build_zenoh` feature compiles the external zenohd daemon from source.
// Everything in this file is gated on that feature, so the common client,
// library and node builds (which only need `zenoh` or `router`) run an empty
// `main()`. The same feature turns on the `build-helpers` build-dependency
// that this step calls (see Cargo.toml).
#[cfg(feature = "build_zenoh")]
mod zenoh_build {
    use std::env;
    use std::path::{Path, PathBuf};

    use build_helpers::{CrateSource, GitCommit, Lockfile};

    /// Each `Cargo.lock` in `start_dir` and above it, nearest first. A build of
    /// the `peppy` workspace reads pmi under `peppy-shared`, which has its own
    /// lockfile: the nearest lockfile is then not the lockfile of the build.
    fn lockfiles_above(start_dir: &Path) -> Vec<PathBuf> {
        start_dir
            .ancestors()
            .map(|dir| dir.join("Cargo.lock"))
            .filter(|candidate| candidate.exists())
            .collect()
    }

    /// The commit of the zenoh repository that the lockfiles above pmi lock
    /// the `zenoh` library to. Each of them that has `zenoh` must lock the
    /// same commit, so that zenohd and the sessions of each build run one zenoh.
    fn locked_zenoh_commit(lockfile_paths: &[PathBuf]) -> GitCommit {
        let lockfiles: Vec<Lockfile> = lockfile_paths
            .iter()
            .map(|path| Lockfile {
                path: path.clone(),
                text: std::fs::read_to_string(path)
                    .unwrap_or_else(|err| panic!("Failed to read {}: {err}", path.display())),
            })
            .collect();
        build_helpers::agreed_locked_git_commit(&lockfiles, "zenoh").unwrap_or_else(|err| {
            panic!(
                "Cannot build zenohd from the `zenoh` package of the lockfiles above pmi: {err}. \
                 pmi takes zenoh from a git repository, and zenohd is built from the commit \
                 that the lockfiles hold: run `cargo update -p zenoh` in each workspace that \
                 holds a different one."
            )
        })
    }

    pub(crate) fn run() {
        // Compile the zenoh router from source, from the commit of the `zenoh`
        // library of this build, cached per machine/commit/target like the
        // other build tools, instead of fetching a separate prebuilt binary.
        println!("cargo::rerun-if-changed=build.rs");
        println!("cargo::rerun-if-changed=Cargo.toml");

        let manifest_dir = env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set");
        let lockfile_paths = lockfiles_above(Path::new(&manifest_dir));
        // The commit is read from the lockfiles, so rebuild zenohd when one of
        // them changes too, not only when build.rs or Cargo.toml change.
        for path in &lockfile_paths {
            println!("cargo::rerun-if-changed={}", path.display());
        }
        let zenoh = locked_zenoh_commit(&lockfile_paths);

        let target = env::var("TARGET").expect("TARGET not set");
        let cache_dir = build_helpers::cache_dir("zenoh");

        let out_dir = env::var("OUT_DIR").unwrap();
        let zenoh_binary_path = format!("{out_dir}/zenohd");

        let source = CrateSource::Git(zenoh.clone());
        match build_helpers::cargo_install_binary("zenohd", &source, &target, &cache_dir) {
            Some(compiled) => {
                build_helpers::copy_if_changed(&compiled, zenoh_binary_path.as_ref());
            }
            None => panic!(
                "Failed to compile zenohd of {} at {} for target '{target}'. \
                 Build zenohd from source with \
                 `cargo build --release --locked --target {target} -p zenohd` \
                 from a checkout of that commit, then place the built binary next to peppy.",
                zenoh.repository, zenoh.commit
            ),
        }

        // Ensure the binary is executable (std::fs::copy preserves the
        // source's mode, but the cache may predate the executable bit).
        build_helpers::set_executable(Path::new(&zenoh_binary_path));

        println!("cargo::rustc-env=ZENOHD_BINARY_PATH={zenoh_binary_path}");
    }
}

fn main() {
    #[cfg(feature = "build_zenoh")]
    zenoh_build::run();
}
