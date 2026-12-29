mod add;
pub(crate) mod cache;
pub(crate) mod descriptions;
mod exclude;
pub(crate) mod index;
mod init;
mod list;
pub(crate) mod oci;
mod parallel;
mod refresh;
mod remove;
mod search;
pub(crate) mod status;

pub(crate) use add::listen_for_repo_add;
pub(crate) use exclude::listen_for_repo_exclude;
pub use init::{InitOutcome, ensure_default_repos};
pub(crate) use list::listen_for_repo_list;
pub(crate) use refresh::listen_for_repo_refresh;
pub(crate) use refresh::{
    VersionRefresh, failure_report, refresh_release_repositories_for_this_version,
};
pub(crate) use remove::listen_for_repo_remove;
pub use search::{
    Consumer, Implementer, IndexedNode, MatchedItem, Observer, Participant, PinStatus,
    PublishedDoc, SearchOutcome, SearchQuery, SearchReport, ShowOutcome, SlotPeers,
    search_repo_items, show_repo_items,
};

use crate::services::keyed_lock::KeyedLocks;
use crate::services::repo::cache::{EntryOrigin, NodeCacheEntry, UNOWNED_REPO_ID};
use crate::services::repo::exclude::ExclusionSet;
use crate::services::repo::refresh::read_or_create_repos;
use core_node_api::encoding::{
    ArtifactVersion, GitRepoRef, GitRepoRefError, OciRepository, OciRepositoryError, PeppyBuild,
    RepoSource,
};
use daemon_config::consts::{NoArtifactVersion, PeppyDirs, peppy_build};
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{debug, warn};

/// The file in `conf/` that lists the repositories peppy reads.
pub(crate) const REPOS_FILE: &str = "repositories.json5";

/// The file in `conf/` that lists the repositories and subtrees peppy skips.
pub(crate) const EXCLUDED_REPOS_FILE: &str = "excluded_repositories.json5";

/// Which content a peppy reads in a repository that holds the content of
/// several peppy versions.
#[derive(Debug, Clone)]
pub(crate) struct ContentVersion {
    /// What `@{peppy-release}` names in a git repository.
    pub(crate) build: PeppyBuild,
    /// The version of the artifacts it reads in an oci repository, or why it
    /// reads none.
    pub(crate) artifacts: Result<ArtifactVersion, NoArtifactVersion>,
}

/// `repository` for a count of one, `repositories` for any other count.
pub(crate) fn repository_noun(count: usize) -> &'static str {
    if count == 1 {
        "repository"
    } else {
        "repositories"
    }
}

/// Guards read-modify-write cycles on the `repositories.json5` and the
/// `excluded_repositories.json5` of `peppy_dirs` to prevent concurrent
/// corruption.
pub(crate) fn repos_file_lock(peppy_dirs: &PeppyDirs) -> Arc<Mutex<()>> {
    static LOCKS: KeyedLocks = KeyedLocks::new();
    LOCKS.lock_for(&peppy_dirs.root().to_string_lossy())
}

/// Serializes `process_refresh` + `write_all_caches` on the caches of
/// `peppy_dirs` so the user-facing `repo_refresh` action and the post-remove
/// refresh in `repo_remove` cannot race on nodes.json5. The `ActionState`
/// single-flight inside `repo_refresh` rejects concurrent *user* refreshes
/// with a friendly error; this mutex is the correctness backstop that also
/// covers the remove-triggered path.
pub(crate) fn refresh_lock(peppy_dirs: &PeppyDirs) -> Arc<Mutex<()>> {
    static LOCKS: KeyedLocks = KeyedLocks::new();
    LOCKS.lock_for(&peppy_dirs.root().to_string_lossy())
}

/// Serialize a `RepoSource` with an assigned id into a JSON object for
/// persisting in repositories.json5 / `excluded_repositories.json5`.
pub(crate) fn repo_source_to_json(id: u64, source: &RepoSource) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("id".to_string(), Value::Number(id.into()));
    match source {
        RepoSource::Fs(path) => {
            map.insert("type".to_string(), Value::String("fs".to_string()));
            map.insert(
                "path".to_string(),
                Value::String(path.to_string_lossy().into_owned()),
            );
        }
        RepoSource::Git { repo_url, repo_ref } => {
            map.insert("type".to_string(), Value::String("git".to_string()));
            map.insert("url".to_string(), Value::String(repo_url.clone()));
            if let Some(r) = repo_ref.configured() {
                map.insert("ref".to_string(), Value::String(r.to_owned()));
            }
        }
        RepoSource::Oci(repository) => {
            map.insert("type".to_string(), Value::String("oci".to_string()));
            map.insert("url".to_string(), Value::String(repository.to_string()));
        }
    }
    Value::Object(map)
}

/// Why an entry of `repositories.json5` or `excluded_repositories.json5`
/// describes no repository peppy can read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum RepoEntryError {
    /// No `type`, a `type` peppy does not know, or no field that type needs.
    #[error("unrecognized repository entry")]
    Unrecognized,
    /// A git entry whose `ref` peppy cannot read.
    #[error(transparent)]
    Ref(#[from] GitRepoRefError),
    /// An oci entry whose `url` names no OCI repository.
    #[error(transparent)]
    OciUrl(#[from] OciRepositoryError),
    /// An oci entry with a `ref`: the tags of an OCI repository name the
    /// peppy version and the platform of each artifact, so there is no ref
    /// to follow.
    #[error(
        "an oci repository entry has no `ref`: the tags of its artifacts name the peppy version \
         and the platform of each one"
    )]
    OciRef,
}

/// Parses one entry of `repositories.json5` or
/// `excluded_repositories.json5` into the source it describes.
///
/// The one place that reads an entry's fields: identity, attribution,
/// exclusion and every read of a repository work on the value it returns.
pub(crate) fn parse_repo_entry(entry: &Value) -> Result<RepoSource, RepoEntryError> {
    let field = |key: &str| {
        let v = entry.get(key)?;
        v.as_str()
    };
    match field("type").ok_or(RepoEntryError::Unrecognized)? {
        "fs" => {
            let path = field("path").ok_or(RepoEntryError::Unrecognized)?;
            Ok(RepoSource::Fs(PathBuf::from(path)))
        }
        "git" => {
            let url = field("url").ok_or(RepoEntryError::Unrecognized)?;
            let repo_ref = GitRepoRef::parse(field("ref").unwrap_or(""))?;
            Ok(RepoSource::Git {
                repo_url: url.to_owned(),
                repo_ref,
            })
        }
        "oci" => {
            if entry.get("ref").is_some() {
                return Err(RepoEntryError::OciRef);
            }
            let url = field("url").ok_or(RepoEntryError::Unrecognized)?;
            Ok(RepoSource::Oci(OciRepository::parse(url)?))
        }
        _ => Err(RepoEntryError::Unrecognized),
    }
}

/// The canonical identity string for a [`RepoSource`], used for duplicate
/// detection and exclusion matching. Lives here (the daemon) rather than in
/// `core-node-api`: the `Fs` arm canonicalizes against the real filesystem,
/// which a pure wire-codec crate should not do.
///
/// - `Fs`: canonicalized (absolute, symlink-resolved) when possible, so that
///   `./repo` and `/abs/path/to/repo` produce the same identity. Falls back to
///   the raw string when the path does not exist.
/// - `Git`: `repo_url@repo_ref` with the ref as configured when there is
///   one, otherwise just the url, so the same repo pinned to different refs
///   is not collapsed. An entry on `@{peppy-release}` is `<url>@@{peppy-release}`
///   whatever peppy version reads it, and it is a different repository from
///   an entry pinned to one release tag.
/// - `Oci`: the `oci://` URL in its normal form.
pub(crate) fn source_identity(source: &RepoSource) -> String {
    match source {
        RepoSource::Fs(path) => std::fs::canonicalize(path).map_or_else(
            |_| path.to_string_lossy().into_owned(),
            |p| p.to_string_lossy().into_owned(),
        ),
        RepoSource::Git { repo_url, repo_ref } => match repo_ref.configured() {
            Some(r) => format!("{repo_url}@{r}"),
            None => repo_url.clone(),
        },
        RepoSource::Oci(repository) => repository.to_string(),
    }
}

/// The `id` of one `repositories.json5` or `excluded_repositories.json5`
/// entry, `None` when it has none.
pub(crate) fn repo_entry_id(entry: &Value) -> Option<u64> {
    entry.get("id").and_then(Value::as_u64)
}

/// The identity of a persisted entry, `None` when the entry describes no
/// repository peppy can read (see [`parse_repo_entry`]).
pub(crate) fn entry_identity(entry: &Value) -> Option<String> {
    parse_repo_entry(entry)
        .ok()
        .map(|source| source_identity(&source))
}

/// Whether an entry of `entries` already describes the repository with
/// this `identity`: the duplicate rule of `repositories.json5` and
/// `excluded_repositories.json5`.
pub(crate) fn has_entry_with_identity(entries: &[Value], identity: &str) -> bool {
    entries
        .iter()
        .any(|entry| entry_identity(entry).is_some_and(|existing| existing == identity))
}

/// The configured repositories, resolved once so that attributing a whole
/// cache to them costs one pass over the list per entry rather than one
/// `canonicalize` per (entry, repository) pair.
///
/// The one definition of "this entry belongs to that repository", so
/// `repo_id` tagging at load time, retention of a failed repository's
/// previous entries, and `repo list` grouping cannot drift apart. Every
/// caller asks the same question of the same handful of repositories for
/// every entry it holds, which is why resolving them is worth doing up
/// front: `repo refresh` alone asks it four times per repository.
pub(crate) struct RepoOwners(Vec<(Option<u64>, RepoOwner)>);

/// One configured repository, in the form attribution needs it.
enum RepoOwner {
    /// A tree on this machine, rooted at a canonicalized path.
    ///
    /// Cache entries store their paths canonicalized, so on macOS an entry
    /// under a `/var/...` temp or symlinked directory is spelled
    /// `/private/var/...`. The root arrives from `repositories.json5`
    /// exactly as the user wrote it, so it is canonicalized here before any
    /// containment test; without that the two never share a prefix on such
    /// a directory and every entry looks unowned. A root that cannot be
    /// resolved (removed, or momentarily unreachable) keeps its written
    /// spelling, which still matches on platforms that do not put the tree
    /// behind a symlink.
    Fs { root: PathBuf },
    /// A remote, optionally pinned to a ref.
    Git {
        url: String,
        /// The ref as configured, whose [`GitRepoRef::configured`] form is
        /// what a cache entry records as its `repo_ref`. A repository on
        /// [`GitRepoRef::RemoteHead`] follows whatever branch it is given,
        /// and therefore matches any ref on its url.
        repo_ref: GitRepoRef,
    },
    /// An OCI repository.
    Oci { repository: OciRepository },
}

impl RepoOwners {
    /// Resolves the `repositories.json5` entries in `repos`. Entries that
    /// describe no repository this machine can read (see
    /// [`parse_repo_entry`]) are dropped, since nothing could ever attribute
    /// to them.
    pub(crate) fn new(repos: &[Value]) -> Self {
        Self(
            repos
                .iter()
                .filter_map(|repo| {
                    let owner = match parse_repo_entry(repo).ok()? {
                        RepoSource::Fs(path) => RepoOwner::Fs {
                            root: canonical_root(&path),
                        },
                        RepoSource::Git { repo_url, repo_ref } => RepoOwner::Git {
                            url: repo_url,
                            repo_ref,
                        },
                        RepoSource::Oci(repository) => RepoOwner::Oci { repository },
                    };
                    Some((repo_entry_id(repo), owner))
                })
                .collect(),
        )
    }

    /// Id of the repository that owns this cache entry: the first match in
    /// id order, which (since `repos` arrives sorted by id) is the
    /// highest-priority repository that could have produced it. `None` when
    /// no configured repository matches.
    ///
    /// Nested fs repositories can both contain an entry; first-match makes
    /// exactly one of them its owner, so retention and `repo_id` tagging
    /// never double-count.
    pub(crate) fn owner_of(&self, origin: &EntryOrigin) -> Option<u64> {
        self.0
            .iter()
            .find(|(_, owner)| owner.owns(origin))
            .and_then(|(id, _)| *id)
    }
}

impl RepoOwner {
    fn owns(&self, origin: &EntryOrigin) -> bool {
        match (self, origin) {
            (Self::Fs { root }, EntryOrigin::Fs { path }) => path.starts_with(root),
            (
                Self::Git { url, repo_ref },
                EntryOrigin::Git {
                    repo_url,
                    repo_ref: read_with_ref,
                    ..
                },
            ) => {
                // The ref check matters: without it, two entries for one url
                // on different refs both attribute to the lower id and read
                // as one repository claiming an identity twice.
                url == repo_url
                    && repo_ref
                        .configured()
                        .is_none_or(|pinned| read_with_ref.as_deref() == Some(pinned))
            }
            (Self::Oci { repository }, EntryOrigin::Oci { url, .. }) => repository == url,
            _ => false,
        }
    }
}

fn canonical_root(configured: &Path) -> PathBuf {
    std::fs::canonicalize(configured).unwrap_or_else(|_| configured.to_path_buf())
}

/// `id` narrowed to the wire's `u32`, or `None` when no cache entry can be
/// attributed to a repository with this id: above `u32`, or the id
/// reserved for unowned entries ([`UNOWNED_REPO_ID`]).
pub(crate) fn attributable_repo_id(id: u64) -> Option<u32> {
    u32::try_from(id).ok().filter(|id| *id != UNOWNED_REPO_ID)
}

/// One configured repository as `repo list` and a search show it.
pub(crate) struct ListedRepo {
    pub id: u32,
    /// [`RepoSource::display_label`] as this binary reads the source: the
    /// path of an fs repository, the url and ref of a git one, and for a git
    /// one on `@{peppy-release}` the ref it reads.
    pub label: String,
    pub source: RepoSource,
}

/// The configured repositories in id order, minus the excluded ones and
/// any whose id no cache entry can be attributed to (above the wire's
/// `u32`, or the id reserved for unowned entries). What `repo list` groups
/// nodes under and what a search attributes hits to, so the two cannot
/// disagree about which repositories exist.
pub(crate) fn listed_repositories(peppy_dirs: &PeppyDirs) -> crate::Result<Vec<ListedRepo>> {
    let repos = read_or_create_repos(peppy_dirs)?;
    let exclusions = ExclusionSet::load(peppy_dirs);
    let build = peppy_build();
    let mut listed = Vec::new();
    for entry in &repos {
        let source = match parse_repo_entry(entry) {
            Ok(source) => source,
            Err(e) => {
                warn!("Skipping repository entry {entry}: {e}");
                continue;
            }
        };

        let identity = source_identity(&source);
        if exclusions.is_excluded(&identity) {
            debug!("Excluding repository from list: {}", identity);
            continue;
        }

        let repo_id_u64 = repo_entry_id(entry).unwrap_or(0);
        let Some(id) = attributable_repo_id(repo_id_u64) else {
            warn!(
                "Skipping repository entry with id {} (not a repository id cache entries \
                 can be attributed to)",
                repo_id_u64
            );
            continue;
        };

        listed.push(ListedRepo {
            id,
            label: source.display_label(&build),
            source,
        });
    }
    Ok(listed)
}

/// A cached node under the repository that owns it.
pub(crate) struct AttributedNode<'a> {
    pub entry: &'a NodeCacheEntry,
    /// The lower-id repository that already provides this `name:tag`, so a
    /// plain lookup resolves there rather than here.
    pub shadowed_by: Option<&'a ListedRepo>,
}

/// One listed repository with the cached nodes it owns.
pub(crate) struct RepoNodes<'a> {
    pub repo: &'a ListedRepo,
    pub nodes: Vec<AttributedNode<'a>>,
}

/// Each listed repository with the cached nodes it owns, in the order
/// `repos` lists them (id order), each node in cache order. `shadowed_by`
/// names the earlier repository that already provides a node's `name:tag`.
///
/// The single definition of what `repo list` shows and what a search
/// filters. Ownership is the `repo_id` the cache load stamped on each
/// entry, so an entry no listed repository owns (its repository was removed
/// or excluded since the cache was written) appears under none.
pub(crate) fn nodes_by_repository<'a>(
    repos: &'a [ListedRepo],
    cached: &'a [NodeCacheEntry],
) -> Vec<RepoNodes<'a>> {
    let mut winners: HashMap<(&str, &str), &ListedRepo> = HashMap::new();
    let mut groups = Vec::with_capacity(repos.len());
    for repo in repos {
        let mut nodes = Vec::new();
        for entry in cached.iter().filter(|node| node.repo_id == repo.id) {
            let key = (entry.node_name.as_str(), entry.node_tag.as_str());
            let shadowed_by = match winners.entry(key) {
                Entry::Occupied(winner) => Some(*winner.get()),
                Entry::Vacant(vacant) => {
                    vacant.insert(repo);
                    None
                }
            };
            nodes.push(AttributedNode { entry, shadowed_by });
        }
        groups.push(RepoNodes { repo, nodes });
    }
    groups
}

/// Normalize a list of repo JSON entries: auto-assign missing `id` fields,
/// detect duplicate ids, sort by id, and write back if any ids were assigned.
pub(crate) fn normalize_repo_entries(
    repos: &mut [Value],
    file_path: &Path,
    desc: &str,
) -> crate::Result<()> {
    let mut max_id: u64 = repos.iter().filter_map(repo_entry_id).max().unwrap_or(0);

    let mut needs_write = false;
    for entry in repos.iter_mut() {
        if repo_entry_id(entry).is_none() {
            max_id += 1;
            if let Some(obj) = entry.as_object_mut() {
                obj.insert("id".to_string(), Value::Number(max_id.into()));
                needs_write = true;
            }
        }
    }

    // Detect duplicate ids; a user may manually edit the file and introduce collisions.
    let mut seen_ids = HashSet::new();
    for entry in repos.iter() {
        if let Some(id) = repo_entry_id(entry)
            && !seen_ids.insert(id)
        {
            let file = file_path.file_name().map_or_else(
                || file_path.to_string_lossy().into_owned(),
                |n| n.to_string_lossy().into_owned(),
            );
            return Err(crate::Error::DuplicateRepoId { id, file });
        }
    }

    if !repos.is_sorted_by_key(|e| repo_entry_id(e).unwrap_or(0)) {
        repos.sort_by_key(|e| repo_entry_id(e).unwrap_or(0));
        needs_write = true;
    }

    if needs_write {
        write_repo_entries(file_path, repos, desc)?;
    }

    Ok(())
}

/// Writes a user-editable repository list (`repositories.json5` or the
/// excluded list) to `file_path`. Every handler that rewrites one of these
/// files goes through here, so they all keep the same format. `desc` names
/// the list in the serialization error.
pub(crate) fn write_repo_entries(
    file_path: &Path,
    repos: &[Value],
    desc: &str,
) -> crate::Result<()> {
    let content = json5_pretty::to_string_pretty(repos)
        .map_err(|e| core_node_api::Error::Encoding(format!("failed to serialize {desc}: {e}")))?;
    std::fs::write(file_path, content)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ListedRepo, RepoEntryError, RepoOwners, listed_repositories, nodes_by_repository,
        normalize_repo_entries, parse_repo_entry, repo_entry_id, source_identity,
    };
    use crate::services::repo::cache::test_support::{node_entry, owned_by};
    use crate::services::repo::cache::{EntryOrigin, UNOWNED_REPO_ID, repositories_list_path};
    use core_node_api::encoding::{GitRepoRef, GitRepoRefError, PeppyBuild, ReadRef, RepoSource};
    use daemon_config::consts::PeppyDirs;
    use serde_json::Value;
    use std::assert_matches;
    use std::path::PathBuf;

    fn listed(id: u32, path: &str) -> ListedRepo {
        let source = RepoSource::Fs(PathBuf::from(path));
        ListedRepo {
            id,
            label: source.display_label(&PeppyBuild::Unreleased),
            source,
        }
    }

    /// The `(repo id, node name, shadowing repo id)` triples
    /// `nodes_by_repository` yields, in order, which is the whole of what a
    /// listing shows.
    fn attribution(
        repos: &[ListedRepo],
        cached: &[crate::services::repo::cache::NodeCacheEntry],
    ) -> Vec<(u32, String, Option<u32>)> {
        nodes_by_repository(repos, cached)
            .iter()
            .flat_map(|group| {
                group.nodes.iter().map(|node| {
                    (
                        group.repo.id,
                        node.entry.node_name.to_string(),
                        node.shadowed_by.map(|winner| winner.id),
                    )
                })
            })
            .collect()
    }

    /// An identity two repositories provide is shadowed in the higher-id
    /// one, whatever order the cache lists the entries in.
    #[test]
    fn a_higher_id_repository_is_shadowed_on_a_shared_identity() {
        let repos = [listed(1, "/top"), listed(2, "/hub")];
        let cached = [
            owned_by(
                node_entry(
                    "cam",
                    "v1",
                    EntryOrigin::Fs {
                        path: "/hub/cam/peppy.json5".into(),
                    },
                ),
                2,
            ),
            owned_by(
                node_entry(
                    "cam",
                    "v1",
                    EntryOrigin::Fs {
                        path: "/top/cam/peppy.json5".into(),
                    },
                ),
                1,
            ),
            owned_by(
                node_entry(
                    "lidar",
                    "v1",
                    EntryOrigin::Fs {
                        path: "/hub/lidar/peppy.json5".into(),
                    },
                ),
                2,
            ),
        ];

        assert_eq!(
            attribution(&repos, &cached),
            vec![
                (1, "cam".to_owned(), None),
                (2, "cam".to_owned(), Some(1)),
                (2, "lidar".to_owned(), None),
            ]
        );
    }

    #[test]
    fn an_oci_entry_parses_into_its_repository_and_writes_back_the_same() {
        let entry = serde_json::json!({
            "id": 900, "type": "oci", "url": "oci://ghcr.io/acme/peppy-nodes"
        });
        let source = parse_repo_entry(&entry).expect("an oci entry");
        let RepoSource::Oci(repository) = &source else {
            panic!("an oci source: {source:?}");
        };
        assert_eq!(repository.to_string(), "oci://ghcr.io/acme/peppy-nodes");
        assert_eq!(source_identity(&source), "oci://ghcr.io/acme/peppy-nodes");
        assert_eq!(super::repo_source_to_json(900, &source), entry);
    }

    #[test]
    fn an_oci_entry_with_a_ref_or_a_bad_url_is_a_parse_error() {
        let with_ref = serde_json::json!({
            "id": 900, "type": "oci", "url": "oci://ghcr.io/acme/nodes", "ref": "main"
        });
        assert_eq!(parse_repo_entry(&with_ref), Err(RepoEntryError::OciRef));
        assert!(
            RepoEntryError::OciRef.to_string().contains("no `ref`"),
            "{}",
            RepoEntryError::OciRef
        );
        let bad_url = serde_json::json!({"id": 900, "type": "oci", "url": "https://ghcr.io/x"});
        assert_matches!(parse_repo_entry(&bad_url), Err(RepoEntryError::OciUrl(_)));
        let no_url = serde_json::json!({"id": 900, "type": "oci"});
        assert_eq!(parse_repo_entry(&no_url), Err(RepoEntryError::Unrecognized));
    }

    /// An oci entry owns the cache entries of its own repository only.
    #[test]
    fn an_oci_repository_owns_the_entries_read_from_it() {
        use core_node_api::encoding::OciRepository;
        let repos = vec![
            serde_json::json!({"id": 900, "type": "oci", "url": "oci://ghcr.io/acme/nodes"}),
            serde_json::json!({"id": 901, "type": "oci", "url": "oci://ghcr.io/other/nodes"}),
        ];
        let owners = RepoOwners::new(&repos);
        let origin = |url: &str| EntryOrigin::Oci {
            url: OciRepository::parse(url).unwrap(),
            source_digest: core_node_api::encoding::OciDigest::from_sha256_hex(&"a".repeat(64))
                .unwrap(),
            platforms: Default::default(),
        };
        assert_eq!(
            owners.owner_of(&origin("oci://ghcr.io/acme/nodes")),
            Some(900)
        );
        assert_eq!(
            owners.owner_of(&origin("oci://ghcr.io/other/nodes")),
            Some(901)
        );
        assert_eq!(owners.owner_of(&origin("oci://ghcr.io/third/nodes")), None);
    }

    /// An entry no listed repository owns is shown under none: its
    /// repository was removed or excluded after the cache was written.
    #[test]
    fn an_unowned_entry_appears_under_no_repository() {
        let repos = [listed(1, "/hub")];
        let cached = [owned_by(
            node_entry(
                "ghost",
                "v1",
                EntryOrigin::Fs {
                    path: "/gone/ghost/peppy.json5".into(),
                },
            ),
            UNOWNED_REPO_ID,
        )];

        assert!(attribution(&repos, &cached).is_empty());
    }

    /// A repository that owns nothing is still listed: an empty group is
    /// the answer to "what does this repository provide".
    #[test]
    fn a_repository_with_no_nodes_is_still_listed() {
        let repos = [listed(1, "/empty")];
        let groups = nodes_by_repository(&repos, &[]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].repo.id, 1);
        assert!(groups[0].nodes.is_empty());
    }

    /// The configured repositories come back in id order, without the
    /// excluded ones and without an id cache entries cannot carry.
    #[test]
    fn listed_repositories_drop_excluded_and_unattributable_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let peppy_dirs = PeppyDirs::new(tmp.path());
        let kept = tmp.path().join("kept");
        let excluded = tmp.path().join("excluded");
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::create_dir_all(&excluded).unwrap();
        std::fs::create_dir_all(peppy_dirs.conf_dir()).unwrap();
        std::fs::write(
            repositories_list_path(&peppy_dirs),
            serde_json::to_string(&serde_json::json!([
                { "id": 7, "type": "fs", "path": kept.to_string_lossy() },
                { "id": 3, "type": "fs", "path": excluded.to_string_lossy() },
                { "id": u64::from(UNOWNED_REPO_ID), "type": "git", "url": "https://example.com/unowned.git" },
                { "id": u64::from(u32::MAX) + 1, "type": "git", "url": "https://example.com/wide.git" },
                { "id": 9, "type": "mystery" },
            ]))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            peppy_dirs.conf_dir().join("excluded_repositories.json5"),
            serde_json::to_string(&serde_json::json!([
                { "id": 1, "type": "fs", "path": excluded.to_string_lossy() },
            ]))
            .unwrap(),
        )
        .unwrap();

        let listed = listed_repositories(&peppy_dirs).expect("the configuration is readable");

        let ids: Vec<u32> = listed.iter().map(|repo| repo.id).collect();
        assert_eq!(ids, vec![7]);
        assert_eq!(listed[0].label, kept.to_string_lossy());
        assert_matches!(listed[0].source, RepoSource::Fs(_));
    }

    fn git_source(repo_ref: GitRepoRef) -> RepoSource {
        RepoSource::Git {
            repo_url: "https://github.com/org/repo".to_string(),
            repo_ref,
        }
    }

    #[test]
    fn identity_git_distinguishes_refs() {
        let a = git_source(GitRepoRef::Named("main".to_string()));
        let b = git_source(GitRepoRef::Named("dev".to_string()));
        assert_ne!(source_identity(&a), source_identity(&b));
        assert!(source_identity(&a).contains("main"));
        assert!(source_identity(&b).contains("dev"));
    }

    #[test]
    fn identity_git_without_ref_matches_url() {
        let src = git_source(GitRepoRef::RemoteHead);
        assert_eq!(source_identity(&src), "https://github.com/org/repo");
    }

    /// An entry on `@{peppy-release}` keeps one identity on every peppy
    /// version, and an entry pinned to one release tag is another
    /// repository.
    #[test]
    fn identity_git_on_the_peppy_release_is_the_keyword_not_a_tag() {
        let following = git_source(GitRepoRef::PeppyRelease);
        let pinned = git_source(GitRepoRef::Named("peppy-release/v0.31.2".to_owned()));
        assert_eq!(
            source_identity(&following),
            "https://github.com/org/repo@@{peppy-release}"
        );
        assert_ne!(source_identity(&following), source_identity(&pinned));
    }

    #[test]
    fn an_entry_parses_into_the_source_it_describes() {
        let entry = |value: Value| parse_repo_entry(&value);
        assert_eq!(
            entry(serde_json::json!({ "type": "git", "url": "https://github.com/org/repo" })),
            Ok(git_source(GitRepoRef::RemoteHead))
        );
        assert_eq!(
            entry(
                serde_json::json!({ "type": "git", "url": "https://github.com/org/repo", "ref": "" })
            ),
            Ok(git_source(GitRepoRef::RemoteHead)),
            "an empty ref is no ref"
        );
        assert_eq!(
            entry(serde_json::json!({
                "type": "git", "url": "https://github.com/org/repo", "ref": "@{peppy-release}"
            })),
            Ok(git_source(GitRepoRef::PeppyRelease))
        );
        assert_eq!(
            entry(serde_json::json!({
                "type": "git", "url": "https://github.com/org/repo", "ref": "peppy-release/v0.31.2"
            })),
            Ok(git_source(GitRepoRef::Named(
                "peppy-release/v0.31.2".to_owned()
            )))
        );
        assert_eq!(
            entry(serde_json::json!({ "type": "fs", "path": "/home/me/nodes" })),
            Ok(RepoSource::Fs(PathBuf::from("/home/me/nodes")))
        );
    }

    #[test]
    fn an_entry_peppy_cannot_read_is_refused_with_its_reason() {
        let entry = |value: Value| parse_repo_entry(&value);
        assert_eq!(
            entry(serde_json::json!({
                "type": "git", "url": "https://github.com/org/repo", "ref": "@{upstream}"
            })),
            Err(RepoEntryError::Ref(
                GitRepoRefError::NotThePeppyReleaseKeyword("@{upstream}".to_owned())
            ))
        );
        for unrecognized in [
            serde_json::json!({ "type": "mystery" }),
            serde_json::json!({ "url": "https://github.com/org/repo" }),
            serde_json::json!({ "type": "git" }),
            serde_json::json!({ "type": "fs" }),
        ] {
            assert_eq!(entry(unrecognized), Err(RepoEntryError::Unrecognized));
        }
    }

    #[test]
    fn identity_fs_canonicalizes_existing_path() {
        let tmp = tempfile::tempdir().unwrap();
        let canonical = std::fs::canonicalize(tmp.path()).unwrap();

        // Build a non-canonical spelling: `<canonical>/../<basename>`.
        let parent = canonical.parent().unwrap();
        let name = canonical.file_name().unwrap();
        let roundabout = parent
            .join("..")
            .join(parent.file_name().unwrap())
            .join(name);

        let raw = RepoSource::Fs(roundabout);
        let canon = RepoSource::Fs(canonical);
        assert_eq!(
            source_identity(&raw),
            source_identity(&canon),
            "canonicalization must collapse equivalent paths"
        );
    }

    #[test]
    fn identity_fs_nonexistent_falls_back_to_raw() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp
            .path()
            .join("definitely")
            .join("does-not-exist")
            .join("xyz");
        let src = RepoSource::Fs(missing.clone());
        assert_eq!(
            source_identity(&src),
            missing.to_string_lossy().into_owned()
        );
    }

    /// A git origin on the shared test url, configured on `repo_ref` and
    /// read at the same ref.
    fn git_origin(repo_ref: &str) -> EntryOrigin {
        EntryOrigin::Git {
            repo_url: "https://example.com/hub.git".to_owned(),
            repo_ref: Some(repo_ref.to_owned()),
            read_ref: Some(ReadRef::Named(repo_ref.to_owned())),
            commit: daemon_config::repository::GitCommit::parse(&"a".repeat(40)).unwrap(),
            path: daemon_config::repository::RepoRelativePath::parse("node/peppy.json5").unwrap(),
        }
    }

    fn fs_origin(path: impl Into<PathBuf>) -> EntryOrigin {
        EntryOrigin::Fs { path: path.into() }
    }

    fn git_repo(url: &str, git_ref: Option<&str>) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("type".into(), Value::String("git".into()));
        map.insert("url".into(), Value::String(url.into()));
        if let Some(r) = git_ref {
            map.insert("ref".into(), Value::String(r.into()));
        }
        Value::Object(map)
    }

    /// Whether `repo` alone owns `origin`, which is what every attribution
    /// rule below is really asking. The id is supplied here because
    /// `normalize_repo_entries` guarantees one by the time attribution runs.
    fn owns(repo: &Value, origin: &EntryOrigin) -> bool {
        let mut repo = repo.clone();
        repo["id"] = Value::from(1);
        RepoOwners::new(std::slice::from_ref(&repo)).owner_of(origin) == Some(1)
    }

    /// Two repositories on one url pinned to different refs are different
    /// repositories. Attributing by url alone would give both the lower
    /// id, which makes their entries look like one repository claiming an
    /// identity twice.
    #[test]
    fn git_attribution_distinguishes_pinned_refs() {
        let main = git_repo("https://example.com/hub.git", Some("main"));
        let dev = git_repo("https://example.com/hub.git", Some("dev"));

        assert!(owns(&main, &git_origin("main")));
        assert!(!owns(&main, &git_origin("dev")));
        assert!(owns(&dev, &git_origin("dev")));
    }

    /// A repository on `@{peppy-release}` and one pinned to a release tag on
    /// the same url are two repositories, and each owns only the entries it
    /// read, whatever ref the keyword resolved to.
    #[test]
    fn git_attribution_tells_the_peppy_release_from_a_pinned_release_tag() {
        let following = git_repo("https://example.com/hub.git", Some("@{peppy-release}"));
        let pinned = git_repo("https://example.com/hub.git", Some("peppy-release/v0.31.2"));
        let mut read_for_the_release = git_origin("@{peppy-release}");
        if let EntryOrigin::Git { read_ref, .. } = &mut read_for_the_release {
            *read_ref = Some(ReadRef::ReleaseTag("v0.31.2".to_owned()));
        }
        let read_for_the_pin = git_origin("peppy-release/v0.31.2");

        assert!(owns(&following, &read_for_the_release));
        assert!(!owns(&following, &read_for_the_pin));
        assert!(owns(&pinned, &read_for_the_pin));
        assert!(!owns(&pinned, &read_for_the_release));
    }

    /// An unpinned repository takes whatever branch was checked out, so
    /// it matches any resolved ref on its url.
    #[test]
    fn git_attribution_unpinned_repo_matches_any_ref() {
        let unpinned = git_repo("https://example.com/hub.git", None);

        assert!(owns(&unpinned, &git_origin("some-branch")));

        let EntryOrigin::Git {
            repo_ref,
            read_ref,
            commit,
            path,
            ..
        } = git_origin("main")
        else {
            unreachable!("git_origin builds a git origin")
        };
        let other = EntryOrigin::Git {
            repo_url: "https://example.com/other.git".to_owned(),
            repo_ref,
            read_ref,
            commit,
            path,
        };
        assert!(
            !owns(&unpinned, &other),
            "a different url is a different repository"
        );
    }

    /// An fs entry belongs to the repository whose directory contains it,
    /// and to no other.
    #[test]
    fn fs_attribution_matches_by_containment() {
        let repo = serde_json::json!({ "type": "fs", "path": "/home/user/workspace" });

        assert!(owns(
            &repo,
            &fs_origin("/home/user/workspace/arm/peppy.json5")
        ));
        assert!(!owns(
            &repo,
            &fs_origin("/home/user/elsewhere/arm/peppy.json5")
        ));
    }

    /// A repository configured through a symlinked root still owns the entries
    /// discovered under it. The walk stores canonicalized entry paths, so the
    /// configured root has to be canonicalized before the containment test or
    /// the two never share a prefix. macOS hits this because a `/var` temp dir
    /// is really `/private/var`; the test creates its own symlink so the case
    /// is exercised deterministically on every platform, not just where the
    /// host's tmpdir happens to be symlinked.
    #[cfg(unix)]
    #[test]
    fn fs_attribution_matches_through_a_symlinked_root() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let real_root = base.join("real");
        std::fs::create_dir_all(real_root.join("arm")).unwrap();

        let link_root = base.join("link");
        std::os::unix::fs::symlink(&real_root, &link_root).unwrap();

        // The entry path is canonical (what the walk emits); the configured
        // root is the symlink spelling (what the user wrote).
        let entry = real_root.join("arm/peppy.json5");
        let repo = serde_json::json!({ "type": "fs", "path": link_root.to_str().unwrap() });

        assert!(
            owns(&repo, &fs_origin(entry)),
            "an entry under the symlink target belongs to the repo configured by the symlink path"
        );
    }

    /// Source kinds never cross-attribute, even when the other fields
    /// would otherwise line up.
    #[test]
    fn attribution_requires_matching_source_kind() {
        let git = git_repo("https://example.com/hub.git", None);
        assert!(!owns(
            &git,
            &fs_origin("/home/user/workspace/arm/peppy.json5")
        ));

        let fs = serde_json::json!({ "type": "fs", "path": "/home/user/workspace" });
        assert!(!owns(&fs, &git_origin("main")));
    }

    /// The ids of `repos`, in order.
    fn ids_of(repos: &[Value]) -> Vec<Option<u64>> {
        repos.iter().map(repo_entry_id).collect()
    }

    /// A list whose entries all carry distinct ids but sit out of id order
    /// is sorted, and the sorted list is written back.
    #[test]
    fn normalize_sorts_and_rewrites_a_list_out_of_id_order() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("repositories.json5");
        let mut repos = vec![
            serde_json::json!({ "id": 2, "type": "fs", "path": "/b" }),
            serde_json::json!({ "id": 1, "type": "fs", "path": "/a" }),
        ];

        normalize_repo_entries(&mut repos, &path, "repositories").unwrap();

        assert_eq!(ids_of(&repos), vec![Some(1), Some(2)]);
        let written: Vec<Value> =
            json5::from_str(&std::fs::read_to_string(&path).expect("list is written")).unwrap();
        assert_eq!(ids_of(&written), vec![Some(1), Some(2)]);
    }

    /// A list already in id order with every id present needs no change,
    /// so nothing is written.
    #[test]
    fn normalize_leaves_a_sorted_list_unwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("repositories.json5");
        let mut repos = vec![
            serde_json::json!({ "id": 1, "type": "fs", "path": "/a" }),
            serde_json::json!({ "id": 2, "type": "fs", "path": "/b" }),
        ];

        normalize_repo_entries(&mut repos, &path, "repositories").unwrap();

        assert_eq!(ids_of(&repos), vec![Some(1), Some(2)]);
        assert!(!path.exists(), "a list that needs no change is not written");
    }
}
