// The `build_honez` feature compiles the external honezd daemon from source.
// Everything in this file is gated on that feature, so the common client,
// library and node builds (which only need `honez` or `router`) run an empty
// `main()`. The same feature turns on the `build-helpers` build-dependency
// that this step calls (see Cargo.toml).
#[cfg(feature = "build_honez")]
mod honez_build {
    use std::env;
    use std::path::Path;

    use build_helpers::{CrateSource, GitCommit, Lockfile};

    /// The commit of the honez repository that `lockfiles` lock the `honez`
    /// library to. Each of them that has `honez` must lock the same commit, so
    /// that honezd and the sessions of each build run one honez.
    fn locked_honez_commit(manifest_dir: &Path, lockfiles: &[Lockfile]) -> GitCommit {
        assert!(
            !lockfiles.is_empty(),
            "Cannot build honezd: no Cargo.lock in {} or above it, up to the root of its git \
             checkout (the first directory with a `.git` entry), locks pmi from its path. The \
             `build_honez` feature builds honezd in a workspace of the peppy repository, which \
             builds pmi from its path.",
            manifest_dir.display()
        );
        build_helpers::agreed_locked_git_commit(lockfiles, "honez").unwrap_or_else(|err| {
            panic!(
                "Cannot build honezd from the `honez` package of the lockfiles of the workspaces \
                 that build pmi: {err}. pmi takes honez from a git repository, and honezd is \
                 built from the commit that the lockfiles hold: run `cargo update -p honez` in \
                 each workspace that holds a different one."
            )
        })
    }

    pub(crate) fn run() {
        // Compile the honez router from source, from the commit of the `honez`
        // library of this build, cached per machine/commit/target like the
        // other build tools, instead of fetching a separate prebuilt binary.
        println!("cargo::rerun-if-changed=build.rs");
        println!("cargo::rerun-if-changed=Cargo.toml");

        let manifest_dir = env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set");
        let manifest_dir = Path::new(&manifest_dir);
        let package = env::var("CARGO_PKG_NAME").expect("CARGO_PKG_NAME not set");
        // A build of the `peppy` workspace reads pmi under `peppy-shared`,
        // which has its own lockfile: the nearest lockfile is then not the
        // lockfile of the build, so each lockfile that builds pmi counts.
        let lockfiles = build_helpers::lockfiles_building_path_package(manifest_dir, &package);
        // The commit is read from the lockfiles, so rebuild honezd when one of
        // them changes too, not only when build.rs or Cargo.toml change.
        for lockfile in &lockfiles {
            println!("cargo::rerun-if-changed={}", lockfile.path.display());
        }
        let honez = locked_honez_commit(manifest_dir, &lockfiles);

        let target = env::var("TARGET").expect("TARGET not set");
        let cache_dir = build_helpers::cache_dir("honez");

        let out_dir = env::var("OUT_DIR").unwrap();
        let honez_binary_path = format!("{out_dir}/honezd");

        let source = CrateSource::Git(honez.clone());
        match build_helpers::cargo_install_binary("honezd", &source, &target, &cache_dir) {
            Some(compiled) => {
                build_helpers::copy_if_changed(&compiled, honez_binary_path.as_ref());
            }
            None => panic!(
                "Failed to compile honezd of {} at {} for target '{target}'. \
                 Build honezd from source with \
                 `cargo build --release --locked --target {target} -p honezd` \
                 from a checkout of that commit, then place the built binary next to peppy.",
                honez.repository, honez.commit
            ),
        }

        // Ensure the binary is executable (std::fs::copy preserves the
        // source's mode, but the cache may predate the executable bit).
        build_helpers::set_executable(Path::new(&honez_binary_path));

        println!("cargo::rustc-env=HONEZD_BINARY_PATH={honez_binary_path}");
    }
}

fn main() {
    #[cfg(feature = "build_honez")]
    honez_build::run();
}
