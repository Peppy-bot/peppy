use std::path::{Path, PathBuf};

/// Gives `project_dir` a copy of the `Cargo.lock` of the workspace of
/// `manifest_dir` (the nearest one in `manifest_dir` or above it) when the
/// project has none. Pass `Path::new(env!("CARGO_MANIFEST_DIR"))` of the
/// calling crate.
///
/// A test builds the node it generates offline (`CARGO_NET_OFFLINE`), against
/// the packages that the build of its workspace fetched. The shared crates take
/// zenoh from a branch of a git repository, and a `--locked` build fetches only
/// the commit that its lockfile holds, not the branch: with no lockfile, cargo
/// cannot resolve the branch offline. With the lockfile of the workspace, the
/// node resolves each package that the workspace locked to the same version or
/// commit, which the workspace build fetched.
pub fn seed_workspace_lockfile(manifest_dir: &Path, project_dir: &Path) {
    let project_lockfile = project_dir.join("Cargo.lock");
    if project_lockfile.exists() {
        return;
    }
    let workspace_lockfile = nearest_lockfile(manifest_dir)
        .unwrap_or_else(|| panic!("no Cargo.lock in {} or above it", manifest_dir.display()));
    std::fs::copy(&workspace_lockfile, &project_lockfile).unwrap_or_else(|error| {
        panic!(
            "copy {} to {}: {error}",
            workspace_lockfile.display(),
            project_lockfile.display()
        )
    });
}

fn nearest_lockfile(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .map(|ancestor| ancestor.join("Cargo.lock"))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of its own under the system temp dir, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("config-test-support-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create the scratch dir");
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A workspace with a lockfile at its root and a crate two levels below.
    fn workspace(scratch: &Scratch) -> PathBuf {
        let root = scratch.0.join("workspace");
        let manifest_dir = root.join("crates").join("member");
        std::fs::create_dir_all(&manifest_dir).expect("create the member");
        std::fs::write(root.join("Cargo.lock"), "workspace lock").expect("write the lock");
        manifest_dir
    }

    fn project(scratch: &Scratch) -> PathBuf {
        let dir = scratch.0.join("generated_node");
        std::fs::create_dir_all(&dir).expect("create the project");
        dir
    }

    #[test]
    fn a_project_without_a_lockfile_gets_the_nearest_lockfile_of_the_workspace() {
        let scratch = Scratch::new("seed");
        let manifest_dir = workspace(&scratch);
        let project_dir = project(&scratch);

        seed_workspace_lockfile(&manifest_dir, &project_dir);

        assert_eq!(
            std::fs::read_to_string(project_dir.join("Cargo.lock")).expect("read the copy"),
            "workspace lock"
        );
    }

    #[test]
    fn a_project_with_a_lockfile_keeps_it() {
        let scratch = Scratch::new("keep");
        let manifest_dir = workspace(&scratch);
        let project_dir = project(&scratch);
        std::fs::write(project_dir.join("Cargo.lock"), "project lock").expect("write the lock");

        seed_workspace_lockfile(&manifest_dir, &project_dir);

        assert_eq!(
            std::fs::read_to_string(project_dir.join("Cargo.lock")).expect("read the lock"),
            "project lock"
        );
    }
}
