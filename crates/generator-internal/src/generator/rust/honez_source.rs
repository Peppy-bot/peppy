//! The honez that a node of a release of peppy builds with.
//!
//! The crates that `peppy node init` and `peppy node sync` vendor into a node
//! take honez from the git repository [`REPOSITORY`]. Their manifests name its
//! branch `main`, and the lockfiles of this repository hold the commit that
//! this peppy and the honezd it bundles are built from: [`COMMIT`].
//!
//! A release of peppy puts the tag `peppy-release/<version>` on that commit
//! in the honez repository when it publishes
//! (`scripts/functions/release_honez.py`), and nobody moves a tag of a
//! release. A release build gives a node that tag in place of the branch
//! ([`ReleasedHonez::name_in`]), so the node builds with the honez of its
//! peppy however far the branch went since.
//!
//! The same build names the tag in the lockfile of a node that holds the
//! commit ([`ReleasedHonez::name_in_lockfile_of`]). Cargo fetches the commit
//! that a lockfile holds for the reference of the manifest, and not the
//! reference: the node builds while the tag is not there, as the nodes of
//! the tests that a release passes before it publishes. A lockfile that
//! holds another commit stays as it is, and cargo resolves the tag for it:
//! the packages of another commit can have other versions, which cargo
//! refuses under the commit of the release.
//!
//! A build that is no release leaves the branch in the manifests, and the
//! lockfile of the node to cargo.

use core_node_api::encoding::{PEPPY_RELEASE_TAG_PREFIX, PeppyBuild};
use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use toml_edit::{DocumentMut, Item, TableLike, value};

/// The repository that this peppy takes honez from, as its lockfiles name it.
const REPOSITORY: &str = env!("PEPPY_HONEZ_REPOSITORY");
/// The commit of [`REPOSITORY`] that this peppy is built from.
const COMMIT: &str = env!("PEPPY_HONEZ_COMMIT");

/// The dependency tables of a manifest that a build of a node reads.
const DEPENDENCY_TABLES: [&str; 2] = ["dependencies", "build-dependencies"];

/// The first version of a `Cargo.lock` that writes the reference of a git
/// source as the query of a URL, percent-encoded. An earlier version writes
/// the reference as the manifest has it.
const FIRST_LOCKFILE_VERSION_THAT_ENCODES: u32 = 4;

/// The honez of a release build of peppy: the tag that the release puts on
/// the commit it is built from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ReleasedHonez {
    repository: &'static str,
    commit: &'static str,
    tag: String,
}

impl ReleasedHonez {
    /// The honez of this peppy when it is a release build.
    pub(super) fn of_this_build() -> Option<Self> {
        Self::of(&daemon_config::consts::peppy_build())
    }

    fn of(build: &PeppyBuild) -> Option<Self> {
        match build {
            PeppyBuild::Release(version) => Some(Self {
                repository: REPOSITORY,
                commit: COMMIT,
                tag: format!("{PEPPY_RELEASE_TAG_PREFIX}{version}"),
            }),
            PeppyBuild::Unreleased => None,
        }
    }

    /// The tag, `peppy-release/<version>`.
    pub(super) fn tag(&self) -> &str {
        &self.tag
    }

    /// Makes each dependency of `manifest` on the honez repository name the
    /// tag, in place of its branch.
    pub(super) fn name_in(&self, manifest: &mut DocumentMut) {
        for_each_dependency_table(manifest, |dependencies| {
            for (_name, dependency) in dependencies.iter_mut() {
                let Some(table) = dependency.as_table_like_mut() else {
                    continue;
                };
                if table.get("git").and_then(Item::as_str) != Some(self.repository) {
                    continue;
                }
                table.remove("branch");
                table.remove("rev");
                table.insert("tag", value(self.tag.as_str()));
                if let Some(inline) = dependency.as_inline_table_mut() {
                    inline.fmt();
                }
            }
        });
    }

    /// Names the tag in the `Cargo.lock` of the node at `node_dir`, when it
    /// holds the commit. A node without a lockfile gets none: its first
    /// build resolves the tag.
    pub(super) fn name_in_lockfile_of(&self, node_dir: &Path) -> io::Result<()> {
        let path = node_dir.join("Cargo.lock");
        if !path.is_file() {
            return Ok(());
        }
        let lockfile = std::fs::read_to_string(&path)?;
        match self.named_in_lockfile(&lockfile) {
            Some(named) => std::fs::write(&path, named),
            None => Ok(()),
        }
    }

    /// The `Cargo.lock` text `lockfile` with its packages of the honez
    /// repository under the tag. `None` when the lockfile names the tag
    /// already, or holds anything but the commit as its one source of the
    /// repository: no package, another commit, or two sources, where a node
    /// that also takes honez by a reference of its own has one set of
    /// packages for each.
    fn named_in_lockfile(&self, lockfile: &str) -> Option<String> {
        let held: BTreeSet<&str> = lockfile
            .lines()
            .filter_map(|line| self.locked_source_of_line(line))
            .collect();
        let mut held = held.into_iter();
        let (Some(held), None) = (held.next(), held.next()) else {
            return None;
        };
        let (_, commit) = held.rsplit_once('#')?;
        if commit != self.commit {
            return None;
        }
        let named = self.locked_source(encodes_references(lockfile));
        (held != named).then(|| lockfile.replace(held, &named))
    }

    /// The source of a package of the honez repository that `line` of a
    /// `Cargo.lock` gives: `source = "git+<repository>?<reference>#<commit>"`.
    fn locked_source_of_line<'a>(&self, line: &'a str) -> Option<&'a str> {
        let source = line.strip_prefix("source = \"")?.strip_suffix('"')?;
        let repository = source.strip_prefix("git+")?.split(['?', '#']).next()?;
        (repository == self.repository).then_some(source)
    }

    /// The source that a `Cargo.lock` holds for the commit under the tag.
    /// The `/` of the tag is its one character that the query of a URL
    /// encodes: the others are letters, digits, `-` and `.`.
    fn locked_source(&self, encodes_references: bool) -> String {
        let tag = if encodes_references {
            self.tag.replace('/', "%2F")
        } else {
            self.tag.clone()
        };
        format!("git+{}?tag={tag}#{}", self.repository, self.commit)
    }
}

/// Whether the `Cargo.lock` text `lockfile` percent-encodes the reference of
/// a git source: its `version`, which cargo writes above the packages, says
/// so.
fn encodes_references(lockfile: &str) -> bool {
    lockfile
        .lines()
        .take_while(|line| *line != "[[package]]")
        .find_map(|line| line.strip_prefix("version = ")?.trim().parse::<u32>().ok())
        .is_some_and(|version| version >= FIRST_LOCKFILE_VERSION_THAT_ENCODES)
}

/// Calls `apply` on each dependency table of `manifest`: the tables of
/// [`DEPENDENCY_TABLES`], and those of each target.
fn for_each_dependency_table(
    manifest: &mut DocumentMut,
    mut apply: impl FnMut(&mut dyn TableLike),
) {
    for kind in DEPENDENCY_TABLES {
        if let Some(dependencies) = manifest.get_mut(kind).and_then(Item::as_table_like_mut) {
            apply(dependencies);
        }
    }
    let Some(targets) = manifest.get_mut("target").and_then(Item::as_table_like_mut) else {
        return;
    };
    for (_target, tables) in targets.iter_mut() {
        for kind in DEPENDENCY_TABLES {
            if let Some(dependencies) = tables.get_mut(kind).and_then(Item::as_table_like_mut) {
                apply(dependencies);
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    const TESTED_COMMIT: &str = "c82665ce3a738e5ccf889242d1887b3bd3d77ab9";
    const OTHER_COMMIT: &str = "7aaadb41dec13aa02fa8027aaa03978beb618d54";
    const HONEZ: &str = "https://github.com/Peppy-bot/honez";

    /// The honez of the release `version` of a peppy built from
    /// `TESTED_COMMIT`.
    fn released(version: &str) -> ReleasedHonez {
        ReleasedHonez {
            repository: HONEZ,
            commit: TESTED_COMMIT,
            tag: format!("peppy-release/{version}"),
        }
    }

    /// The honez of the release `version` of this build of peppy.
    pub(in crate::generator::rust) fn released_from_this_build(version: &str) -> ReleasedHonez {
        ReleasedHonez::of(&PeppyBuild::Release(version.to_owned())).expect("a release has a honez")
    }

    #[test]
    fn a_release_names_its_tag_on_the_commit_of_this_build() {
        assert_eq!(
            ReleasedHonez::of(&PeppyBuild::Release("v0.43.0".to_owned())),
            Some(ReleasedHonez {
                repository: REPOSITORY,
                commit: COMMIT,
                tag: "peppy-release/v0.43.0".to_owned(),
            })
        );
        assert_eq!(REPOSITORY, HONEZ);
        assert_eq!(COMMIT.len(), 40);
        assert!(COMMIT.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    #[test]
    fn a_build_that_is_no_release_has_no_released_honez() {
        assert_eq!(ReleasedHonez::of(&PeppyBuild::Unreleased), None);
    }

    fn named(manifest: &str) -> String {
        let mut manifest: DocumentMut = manifest.parse().expect("a manifest");
        released("v0.43.0").name_in(&mut manifest);
        manifest.to_string()
    }

    #[test]
    fn each_dependency_on_the_honez_repository_names_the_tag_in_place_of_its_branch() {
        let manifest = named(
            r#"[dependencies]
honez = { git = "https://github.com/Peppy-bot/honez", branch = "main", optional = true }
serde = "1"

[dependencies.honez-ext]
git = "https://github.com/Peppy-bot/honez"
branch = "main"
features = ["unstable"]

[build-dependencies]
honez-keyexpr = { git = "https://github.com/Peppy-bot/honez", rev = "abc" }

[target.'cfg(unix)'.dependencies]
honez-util = { git = "https://github.com/Peppy-bot/honez", branch = "main" }
"#,
        );
        assert_eq!(
            manifest,
            r#"[dependencies]
honez = { git = "https://github.com/Peppy-bot/honez", optional = true, tag = "peppy-release/v0.43.0" }
serde = "1"

[dependencies.honez-ext]
git = "https://github.com/Peppy-bot/honez"
features = ["unstable"]
tag = "peppy-release/v0.43.0"

[build-dependencies]
honez-keyexpr = { git = "https://github.com/Peppy-bot/honez", tag = "peppy-release/v0.43.0" }

[target.'cfg(unix)'.dependencies]
honez-util = { git = "https://github.com/Peppy-bot/honez", tag = "peppy-release/v0.43.0" }
"#
        );
    }

    #[test]
    fn a_dependency_on_another_source_keeps_its_reference() {
        let manifest = r#"[dependencies]
zenoh = { git = "https://github.com/eclipse-zenoh/zenoh", branch = "main" }
honez = "1.10.2"
pmi = { path = "../peppy-messaging-interface" }
"#;
        assert_eq!(named(manifest), manifest);
    }

    /// A lockfile of `version` with two packages of the honez repository at
    /// `source`, and one package of a registry.
    fn lockfile(version: Option<u32>, source: &str) -> String {
        let version = version.map_or_else(String::new, |version| format!("version = {version}\n"));
        format!(
            r#"# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
{version}
[[package]]
name = "honez"
version = "1.10.2"
source = "{source}"
dependencies = [
 "honez-keyexpr",
 "serde",
]

[[package]]
name = "honez-keyexpr"
version = "1.10.2"
source = "{source}"

[[package]]
name = "serde"
version = "1.0.230"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "0000000000000000000000000000000000000000000000000000000000000000"
"#
        )
    }

    fn of_the_branch(commit: &str) -> String {
        format!("git+{HONEZ}?branch=main#{commit}")
    }

    #[test]
    fn a_lockfile_that_holds_the_commit_names_the_tag() {
        let named = format!("git+{HONEZ}?tag=peppy-release%2Fv0.43.0#{TESTED_COMMIT}");
        for held in [
            of_the_branch(TESTED_COMMIT),
            format!("git+{HONEZ}?tag=1.10.2-5#{TESTED_COMMIT}"),
            format!("git+{HONEZ}?tag=peppy-release%2Fv0.42.0#{TESTED_COMMIT}"),
            format!("git+{HONEZ}#{TESTED_COMMIT}"),
        ] {
            assert_eq!(
                released("v0.43.0").named_in_lockfile(&lockfile(Some(4), &held)),
                Some(lockfile(Some(4), &named)),
                "{held}"
            );
        }
    }

    /// The packages of another commit can have other versions than those of
    /// the commit of the release, and cargo refuses a lockfile that holds a
    /// version that the commit does not have. Cargo resolves the tag of the
    /// manifests for such a lockfile.
    #[test]
    fn a_lockfile_that_holds_another_commit_stays_as_it_is() {
        for held in [
            of_the_branch(OTHER_COMMIT),
            format!("git+{HONEZ}?tag=peppy-release%2Fv0.42.0#{OTHER_COMMIT}"),
            format!("git+{HONEZ}?tag=peppy-release%2Fv0.43.0#{OTHER_COMMIT}"),
            format!("git+{HONEZ}#{OTHER_COMMIT}"),
        ] {
            assert_eq!(
                released("v0.43.0").named_in_lockfile(&lockfile(Some(4), &held)),
                None,
                "{held}"
            );
        }
    }

    #[test]
    fn a_lockfile_that_names_the_tag_stays_as_it_is() {
        let named = format!("git+{HONEZ}?tag=peppy-release%2Fv0.43.0#{TESTED_COMMIT}");
        assert_eq!(
            released("v0.43.0").named_in_lockfile(&lockfile(Some(4), &named)),
            None
        );
    }

    #[test]
    fn a_lockfile_before_version_4_holds_the_tag_as_the_manifest_writes_it() {
        let named = format!("git+{HONEZ}?tag=peppy-release/v0.43.0#{TESTED_COMMIT}");
        for version in [None, Some(3)] {
            assert_eq!(
                released("v0.43.0")
                    .named_in_lockfile(&lockfile(version, &of_the_branch(TESTED_COMMIT))),
                Some(lockfile(version, &named)),
                "{version:?}"
            );
        }
    }

    #[test]
    fn a_reference_to_a_honez_package_in_a_dependency_list_follows_its_source() {
        let held = of_the_branch(TESTED_COMMIT);
        let listed = format!(
            "{}\n[[package]]\nname = \"node\"\nversion = \"0.1.0\"\ndependencies = [\n \"honez 1.10.2 ({held})\",\n]\n",
            lockfile(Some(4), &held)
        );
        let named = released("v0.43.0")
            .named_in_lockfile(&listed)
            .expect("the lockfile holds the commit under the branch");
        assert!(
            named.contains(&format!(
                " \"honez 1.10.2 (git+{HONEZ}?tag=peppy-release%2Fv0.43.0#{TESTED_COMMIT})\",\n"
            )),
            "{named}"
        );
        assert!(!named.contains("?branch=main#"), "{named}");
    }

    #[test]
    fn a_lockfile_without_a_package_of_the_honez_repository_stays_as_it_is() {
        let other = lockfile(
            Some(4),
            "git+https://github.com/eclipse-zenoh/zenoh?branch=main#7aaadb41dec13aa02fa8027aaa03978beb618d54",
        );
        assert_eq!(released("v0.43.0").named_in_lockfile(&other), None);
        assert_eq!(released("v0.43.0").named_in_lockfile(""), None);
    }

    #[test]
    fn a_lockfile_with_two_sources_of_the_honez_repository_stays_as_it_is() {
        let two = format!(
            "{}\n[[package]]\nname = \"honez-util\"\nversion = \"1.10.2\"\nsource = \"{}\"\n",
            lockfile(Some(4), &of_the_branch(TESTED_COMMIT)),
            format_args!("git+{HONEZ}?tag=1.10.2-5#{OTHER_COMMIT}")
        );
        assert_eq!(released("v0.43.0").named_in_lockfile(&two), None);
    }

    #[test]
    fn only_a_version_from_4_above_the_packages_encodes_references() {
        assert!(encodes_references("version = 4\n\n[[package]]\n"));
        assert!(encodes_references("version = 5\n"));
        assert!(!encodes_references("version = 3\n\n[[package]]\n"));
        assert!(!encodes_references(
            "[[package]]\nname = \"a\"\nversion = 4\n"
        ));
        assert!(!encodes_references(
            "[[package]]\nname = \"a\"\nversion = \"4\"\n"
        ));
        assert!(!encodes_references(""));
    }

    #[test]
    fn the_lockfile_of_a_node_names_the_tag_where_the_node_has_one() {
        let node = tempfile::tempdir().expect("a node directory");
        let honez = released("v0.43.0");

        honez
            .name_in_lockfile_of(node.path())
            .expect("a node with no lockfile");
        assert!(!node.path().join("Cargo.lock").exists());

        std::fs::write(
            node.path().join("Cargo.lock"),
            lockfile(Some(4), &of_the_branch(TESTED_COMMIT)),
        )
        .expect("write the lockfile");
        honez
            .name_in_lockfile_of(node.path())
            .expect("a node with a lockfile");
        assert_eq!(
            std::fs::read_to_string(node.path().join("Cargo.lock")).expect("read the lockfile"),
            lockfile(
                Some(4),
                &format!("git+{HONEZ}?tag=peppy-release%2Fv0.43.0#{TESTED_COMMIT}")
            )
        );
    }

    /// Cargo runs offline, with the packages that the build of this workspace
    /// fetched: the commit of honez is among them, and no tag is.
    #[test]
    fn cargo_resolves_a_node_from_the_commit_of_its_lockfile_without_the_tag() {
        let node = tempfile::tempdir().expect("a node directory");
        let honez = released_from_this_build("v0.0.0");
        let mut manifest: DocumentMut = format!(
            "[package]\nname = \"node\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
             [dependencies]\nhonez-keyexpr = {{ git = \"{REPOSITORY}\", branch = \"main\" }}\n"
        )
        .parse()
        .expect("a manifest");
        honez.name_in(&mut manifest);
        std::fs::write(node.path().join("Cargo.toml"), manifest.to_string())
            .expect("write the manifest");
        std::fs::create_dir(node.path().join("src")).expect("create src");
        std::fs::write(node.path().join("src/lib.rs"), "").expect("write the library");
        config_test_support::seed_workspace_lockfile(
            Path::new(env!("CARGO_MANIFEST_DIR")),
            node.path(),
        );
        honez
            .name_in_lockfile_of(node.path())
            .expect("name the tag in the lockfile");

        let tree = std::process::Command::new("cargo")
            .arg("tree")
            .env("CARGO_NET_OFFLINE", "true")
            .current_dir(node.path())
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run cargo tree");

        assert!(
            tree.status.success(),
            "cargo tree failed:\n{}",
            String::from_utf8_lossy(&tree.stderr)
        );
        let resolved =
            std::fs::read_to_string(node.path().join("Cargo.lock")).expect("read the lockfile");
        let named = format!("source = \"git+{REPOSITORY}?tag=peppy-release%2Fv0.0.0#{COMMIT}\"");
        assert!(resolved.contains(&named), "{resolved}");
        assert!(!resolved.contains("?branch=main#"), "{resolved}");
    }
}
