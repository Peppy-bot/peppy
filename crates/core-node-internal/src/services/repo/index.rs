//! Discovering what a repository publishes, and recording it in the
//! repository's own index.
//!
//! Two directions, and they meet at the index. `peppy repo index` walks a
//! repository to produce its `peppy_repository.json5`, which states the
//! identities the repository publishes and where each is declared, and
//! [`read_published_items`] reads that statement back to build a machine's
//! caches. The walk is how a repository author states what is there; the
//! index is what every reader agrees on.
//!
//! A given identity reaches [`WalkResult::items`] at most once per walk, but
//! every claimant is recorded: an identity with several claimants comes back
//! in [`WalkResult::conflicts`] so generation refuses rather than silently
//! promoting one of two answers. The cross-repository merge, where several
//! repositories claiming one identity is a supported feature rather than a
//! conflict, happens in `refresh.rs`.

use crate::services::repo::cache::{
    ContractCacheEntry, DeclaredLinks, EntryOrigin, HardwareCacheEntry, LauncherCacheEntry,
    McpExposureCacheEntry, NodeCacheEntry, RepoItems,
};
use crate::services::repo::descriptions::CachedDescriptions;
use crate::services::repo::refresh::RepoReadFailure;
use config::consts::PAIRING_REPLACEMENT;
use config::node::NodeConfigParser;
use config::schema::{PAIRING_TAG, PeppySchema};
use config::{ConfigError, ParsingError};
use core_node_api::encoding::{ReadRef, RepoItemKind};
use daemon_config::hardware::RobotHardwareParser;
use daemon_config::launcher::PeppyLauncherParser;
use daemon_config::mcp_exposure::PeppyMcpExposureParser;
use daemon_config::repository::{
    DeclaredItem, GitCommit, ItemName, ItemTag, ManifestFingerprint, PeppyRepositoryIndexParser,
    RepoRelativePath, RepositoryIndex, has_tag,
};
use peppy_codec::contract::PeppyContractParser;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Directory names that are never descended into while looking for the
/// files that declare items.
pub(crate) const PRUNED_DIR_NAMES: &[&str] = &[
    ".git",
    ".peppy",
    "target",
    "node_modules",
    ".venv",
    "__pycache__",
];

/// One item found by walking a repository: the identity it declares and
/// where it is declared.
///
/// The input to index generation, and only that: what a machine caches is
/// built from what the repository's committed index declares, not from one
/// machine's reading of the tree. The fields are exactly what an index
/// entry states, so a walk cannot record provenance the index has no way
/// to publish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WalkedItem {
    pub kind: RepoItemKind,
    pub name: String,
    /// Empty for launchers, matching the identity key the caches use.
    pub tag: String,
    /// Relative to the root of the scanned tree.
    pub relative_path: String,
}

/// Items found by walking one repository's working tree.
#[derive(Default)]
pub(crate) struct WalkResult {
    pub items: Vec<WalkedItem>,
    /// Identities claimed by more than one manifest in this repository.
    /// Non-empty means the repository has no defensible answer for those
    /// identities, so the caller refuses it rather than picking one.
    pub conflicts: Vec<RepoConflict>,
    /// Non-empty means that the items of these paths are unknown, so
    /// generation refuses rather than leaving them out of the index.
    pub broken: Vec<BrokenPath>,
    /// Repository-relative paths of the documents that use pairings: the
    /// `pairing/v1` documents and the node manifests with a pairing section.
    /// Non-empty means the author has to rewrite them, so generation refuses
    /// rather than leaving their items out of the index.
    pub uses_pairings: Vec<String>,
}

/// A path that may declare items, and that the walk cannot read them from: a
/// document that does not parse as the kind its schema tag names, a `.json5`
/// file that is not valid JSON5 or UTF-8, or a file or a directory that cannot
/// be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokenPath {
    /// Repository-relative, and `.` for the root.
    pub path: String,
    /// Completes a sentence that starts with the path.
    pub reason: String,
}

impl std::fmt::Display for BrokenPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.path, self.reason)
    }
}

/// An identity claimed by several manifests inside one repository. There
/// is no priority rule that can settle this: the repository states two
/// different answers to the same question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoConflict {
    pub kind: RepoItemKind,
    pub name: String,
    /// Empty for untagged kinds (launchers and hardware).
    pub tag: String,
    /// Every claimant's path, sorted.
    pub paths: Vec<String>,
}

/// `name:tag`, or the bare name when the tag is empty. The empty string is
/// how the walk and caches spell an untagged identity (launchers and hardware), so this is
/// the single place that renders a `(name, tag)` pair as its label.
pub(super) fn format_identity(name: &str, tag: &str) -> String {
    if tag.is_empty() {
        name.to_owned()
    } else {
        format!("{name}:{tag}")
    }
}

impl RepoConflict {
    /// `name:tag` label, or the bare name for untagged kinds.
    fn display_id(&self) -> String {
        format_identity(&self.name, &self.tag)
    }
}

impl std::fmt::Display for RepoConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} manifests claim `{}`: {}",
            self.paths.len(),
            self.kind,
            self.display_id(),
            self.paths.join(", ")
        )
    }
}

/// Every path that claimed a given `(kind, name, tag)` during one
/// repository walk, in the order the walker met them. Recording all of them
/// (rather than remembering only that the identity was seen) is what lets a
/// conflict name both files instead of silently keeping one.
type ClaimMap = HashMap<(RepoItemKind, String, String), Vec<String>>;

/// Turns the claim map into the conflicts it holds: every identity with
/// more than one claimant. Sorted by kind, then identity, with sorted
/// paths, so the report never inherits the filesystem's walk order and
/// stays comparable between machines.
fn conflicts_from_claims(claims: ClaimMap) -> Vec<RepoConflict> {
    let mut conflicts: Vec<RepoConflict> = claims
        .into_iter()
        .filter(|(_, paths)| paths.len() > 1)
        .map(|((kind, name, tag), mut paths)| {
            paths.sort();
            RepoConflict {
                kind,
                name,
                tag,
                paths,
            }
        })
        .collect();
    conflicts.sort_by(|a, b| {
        (kind_rank(a.kind), &a.name, &a.tag).cmp(&(kind_rank(b.kind), &b.name, &b.tag))
    });
    conflicts
}

/// Kinds in the order `repo refresh` discovers them.
pub(crate) fn kind_rank(kind: RepoItemKind) -> u8 {
    match kind {
        RepoItemKind::Node => 0,
        RepoItemKind::Launcher => 1,
        RepoItemKind::Contract => 2,
        RepoItemKind::McpExposure => 3,
        RepoItemKind::Hardware => 4,
    }
}

/// One item a repository publishes, resolved against the tree it was read
/// from: the identity the index states, the fingerprint of the bytes that
/// declare it, where those bytes live, and what its document records
/// beyond its identity.
#[derive(Debug)]
pub(crate) struct PublishedItem {
    pub name: ItemName,
    /// `None` for a launcher and for hardware, the kinds without a tag.
    pub tag: Option<ItemTag>,
    pub sha256: ManifestFingerprint,
    pub origin: EntryOrigin,
    pub content: DeclaredContent,
}

/// What the parse of a document records beyond its identity, which its
/// kind decides: the contract links of a node, and the descriptions of every
/// kind but an MCP exposure, whose text is not a description.
#[derive(Debug)]
pub(crate) enum DeclaredContent {
    Node {
        links: DeclaredLinks,
        descriptions: CachedDescriptions,
    },
    Launcher {
        descriptions: CachedDescriptions,
    },
    Contract {
        descriptions: CachedDescriptions,
    },
    McpExposure,
    Hardware {
        descriptions: CachedDescriptions,
    },
}

impl DeclaredContent {
    /// The kind of the document that records this.
    pub(crate) fn kind(&self) -> RepoItemKind {
        match self {
            Self::Node { .. } => RepoItemKind::Node,
            Self::Launcher { .. } => RepoItemKind::Launcher,
            Self::Contract { .. } => RepoItemKind::Contract,
            Self::McpExposure => RepoItemKind::McpExposure,
            Self::Hardware { .. } => RepoItemKind::Hardware,
        }
    }
}

/// Where the tree being read came from, which is all that separates reading
/// a repository checked out on this machine from reading a clone of a
/// remote.
///
/// Held as data rather than passed as a closure that builds origins, so the
/// canonical root never leaves [`read_published_items`]: an fs origin is
/// absolute and canonical by construction instead of by every caller
/// remembering to resolve the root and join it back on.
pub(crate) enum ReadSource {
    /// A tree on this machine, read where it lies.
    Fs {
        /// Subtrees this machine will not answer for. A repository states
        /// one location per identity, so excluding part of the tree is a
        /// question about which of those locations to serve, and it is
        /// asked of the location the index declares rather than of a
        /// traversal.
        excluded: Vec<PathBuf>,
    },
    /// A clone of a remote, read at one commit.
    Git {
        repo_url: String,
        /// The ref the repository is configured to follow, as written,
        /// absent when it follows whatever the remote's default branch is.
        repo_ref: Option<String>,
        /// The git ref the clone was positioned on (see the `read_ref` of
        /// [`EntryOrigin::Git`]).
        read_ref: Option<ReadRef>,
        commit: GitCommit,
    },
}

impl ReadSource {
    /// The origin the caches record for an item declared at `path`, under a
    /// `root` that has already been canonicalized.
    fn origin_of(&self, root: &Path, path: &RepoRelativePath) -> EntryOrigin {
        match self {
            Self::Fs { .. } => EntryOrigin::Fs {
                path: root.join(path.as_path()),
            },
            Self::Git {
                repo_url,
                repo_ref,
                read_ref,
                commit,
            } => EntryOrigin::Git {
                repo_url: repo_url.clone(),
                repo_ref: repo_ref.clone(),
                read_ref: read_ref.clone(),
                commit: commit.clone(),
                path: path.clone(),
            },
        }
    }

    /// Whether this machine answers for the item declared at `origin`.
    ///
    /// Only a tree on this machine can have parts of it held back: a git
    /// origin names a path inside somebody else's repository, which this
    /// machine has no subtree opinion about.
    fn serves(&self, origin: &EntryOrigin) -> bool {
        match (self, origin) {
            (Self::Fs { excluded }, EntryOrigin::Fs { path }) => {
                !excluded.iter().any(|subtree| path.starts_with(subtree))
            }
            _ => true,
        }
    }
}

/// Reads what the repository at `root` publishes, and resolves every item
/// it declares against the tree.
///
/// The index is the only input. A repository states its own contents, so
/// every machine reading a given revision of it agrees on what is there and
/// where; a directory walk would instead produce one machine's reading of
/// the tree and present it as the repository's statement.
///
/// `source` is the one thing that differs between reading a checkout on
/// this machine and reading a clone of a remote; the origin each item
/// records is built from it here, against the root this function already
/// canonicalized.
///
/// Every declared item is resolved before anything is returned, so a
/// repository with three broken entries reports three rather than the first.
pub(crate) fn read_published_items(
    root: &Path,
    source: &ReadSource,
) -> Result<Vec<PublishedItem>, (RepoReadFailure, String)> {
    let unreachable = |detail: String| (RepoReadFailure::Unreachable, detail);
    let contradictory = |detail: String| (RepoReadFailure::Conflict, detail);

    let root = std::fs::canonicalize(root)
        .map_err(|e| unreachable(format!("{} cannot be read: {e}", root.display())))?;
    let index_file = daemon_config::consts::REPOSITORY_INDEX_FILE;
    if !root.join(index_file).exists() {
        // Nothing was read, rather than something read wrong: the
        // repository states nothing about what it holds.
        return Err(unreachable(format!(
            "{index_file} is missing from the repository root. A repository publishes what it \
             holds by committing that file; run `peppy repo index` in the repository and commit \
             the result"
        )));
    }

    let index = read_repository_index(&root).map_err(|e| contradictory(e.to_string()))?;
    let mut items = Vec::new();
    let mut problems = Vec::new();
    for item in index.declared_items() {
        // Asked before the file is opened: an item this machine does not
        // answer for is not read, not fingerprinted, and not reported on,
        // which is the whole point of naming a subtree it should stay out
        // of.
        let origin = source.origin_of(&root, item.path);
        if !source.serves(&origin) {
            continue;
        }
        match resolve_declared_item(&root, &item) {
            Ok(resolved) => items.push(PublishedItem {
                name: item.name.clone(),
                tag: item.tag.cloned(),
                sha256: ManifestFingerprint::of_bytes(&resolved.bytes),
                origin,
                content: resolved.content,
            }),
            Err(detail) => problems.push(format!("{item} points at {}, which {detail}", item.path)),
        }
    }

    if problems.is_empty() {
        return Ok(items);
    }
    Err(contradictory(problems.join("; ")))
}

/// Turns published items into the five cache-entry vectors.
///
/// The one place an identity crosses from what a repository declares into
/// what a machine caches, so the two cannot disagree about which field
/// holds what.
pub(crate) fn build_cache_entries(items: Vec<PublishedItem>) -> Result<RepoItems, String> {
    let mut built = RepoItems::default();
    for item in items {
        // A tag is present for exactly the three tagged kinds, because the
        // index nests those under one and the others one level less deep.
        // Spelling the mismatch out keeps the conversion total rather than
        // resting the invariant on a panic.
        let kind = item.content.kind();
        let tagged = |tag: Option<ItemTag>, name: &ItemName| {
            tag.ok_or_else(|| format!("{kind} `{name}` is indexed without a tag"))
        };
        match item.content {
            DeclaredContent::Node {
                links,
                descriptions,
            } => built.nodes.push(NodeCacheEntry {
                node_tag: tagged(item.tag, &item.name)?,
                node_name: item.name,
                sha256: item.sha256,
                origin: item.origin,
                links,
                descriptions,
                repo_id: 0,
            }),
            DeclaredContent::Launcher { descriptions } => {
                built.launchers.push(LauncherCacheEntry {
                    launcher_name: item.name,
                    sha256: item.sha256,
                    origin: item.origin,
                    descriptions,
                    repo_id: 0,
                });
            }
            DeclaredContent::Contract { descriptions } => {
                built.contracts.push(ContractCacheEntry {
                    tag: tagged(item.tag, &item.name)?,
                    contract_name: item.name,
                    sha256: item.sha256,
                    origin: item.origin,
                    descriptions,
                    repo_id: 0,
                });
            }
            DeclaredContent::McpExposure => built.mcp_exposures.push(McpExposureCacheEntry {
                tag: tagged(item.tag, &item.name)?,
                exposure_name: item.name,
                sha256: item.sha256,
                origin: item.origin,
                repo_id: 0,
            }),
            DeclaredContent::Hardware { descriptions } => {
                built.hardware.push(HardwareCacheEntry {
                    hardware_name: item.name,
                    sha256: item.sha256,
                    origin: item.origin,
                    descriptions,
                    repo_id: 0,
                });
            }
        }
    }
    Ok(built)
}

/// Why a repository's index could not be produced, read, or trusted.
#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    #[error("{path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("{0}")]
    Unreadable(String),
    /// One identity claimed by several manifests. There is no index that
    /// can state this repository's contents, so generation refuses rather
    /// than writing one of the two answers.
    #[error("{}", format_conflicts(.0))]
    ContestedIdentity(Vec<RepoConflict>),
    /// An item the index has no way to state, such as a tag the caches
    /// could never key on. Refused at generation rather than skipped: a
    /// silent skip would produce an index that `--check` calls correct
    /// while the item is invisible to peppy.
    #[error("{0}")]
    Unrepresentable(String),
    /// Paths whose items the index would leave out. All of them are refused at
    /// once, so that their author repairs them in one pass.
    #[error("{}", format_refused_paths(.uses_pairings, .broken))]
    RefusedPaths {
        uses_pairings: Vec<String>,
        broken: Vec<BrokenPath>,
    },
    /// A composed launcher that cannot deliver what it declares: a missing
    /// or malformed fragment, an option that does not provide its axis's
    /// interface, or a legal selection that does not flatten. Author-time,
    /// so `--check` refuses the commit that introduced it.
    #[error("{}", daemon_config::format_bulleted(.0))]
    CompositionFailed(Vec<String>),
}

fn format_conflicts(conflicts: &[RepoConflict]) -> String {
    conflicts
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

fn format_refused_paths(uses_pairings: &[String], broken: &[BrokenPath]) -> String {
    let mut refusals = Vec::new();
    if !uses_pairings.is_empty() {
        refusals.push(format!(
            "Peppy has no pairings, and these documents use them:{}\nFor each of them, {PAIRING_REPLACEMENT}",
            daemon_config::format_bulleted(uses_pairings)
        ));
    }
    if !broken.is_empty() {
        refusals.push(format!(
            "Peppy cannot index these paths:{}\nCorrect each of them, or exclude \
             it with a `.ignore` file if it is broken on purpose, such as a test fixture",
            daemon_config::format_bulleted(broken)
        ));
    }
    refusals.join("\n\n")
}

/// How a committed index differs from the repository it describes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexDrift {
    /// An item in the tree that the index does not publish. Left alone it
    /// would simply be invisible, which is why the check exists.
    Unlisted {
        kind: RepoItemKind,
        id: String,
        path: String,
    },
    /// An entry naming something that is not the item it was filed under:
    /// a missing file, a file of another kind, or one whose manifest
    /// declares a different identity.
    Unmatched {
        kind: RepoItemKind,
        id: String,
        path: String,
        detail: String,
    },
    /// The right identity, declared somewhere else than the index says.
    Moved {
        kind: RepoItemKind,
        id: String,
        listed: String,
        found: String,
    },
}

impl std::fmt::Display for IndexDrift {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unlisted { kind, id, path } => write!(
                f,
                "{path} declares {kind} `{id}`, which is not listed in {}",
                daemon_config::consts::REPOSITORY_INDEX_FILE
            ),
            Self::Unmatched {
                kind,
                id,
                path,
                detail,
            } => write!(f, "{kind} `{id}` points at {path}, which {detail}"),
            Self::Moved {
                kind,
                id,
                listed,
                found,
            } => write!(
                f,
                "{kind} `{id}` is listed at {listed} but is declared at {found}"
            ),
        }
    }
}

/// Walks `root` and produces the index it should contain.
pub(crate) fn generate_repository_index(root: &Path) -> Result<RepositoryIndex, IndexError> {
    let walked = walk_directory(root);
    if !walked.uses_pairings.is_empty() || !walked.broken.is_empty() {
        return Err(IndexError::RefusedPaths {
            uses_pairings: walked.uses_pairings,
            broken: walked.broken,
        });
    }
    if !walked.conflicts.is_empty() {
        return Err(IndexError::ContestedIdentity(walked.conflicts));
    }

    let mut index = RepositoryIndex::default();
    for item in walked.items {
        let declared = declare_walked_item(&mut index, &item);
        declared.map_err(|detail| {
            IndexError::Unrepresentable(format!("{}: {detail}", item.relative_path))
        })?;
    }
    Ok(index)
}

/// Records one walked item in `index`, converting the strings the walk
/// produced into the validated identity the index is keyed on.
fn declare_walked_item(index: &mut RepositoryIndex, item: &WalkedItem) -> Result<(), String> {
    let name = ItemName::parse(&item.name)?;
    let tag = has_tag(item.kind)
        .then(|| ItemTag::parse(&item.tag))
        .transpose()?;
    let path = RepoRelativePath::parse(&item.relative_path).map_err(|e| e.to_string())?;
    index.declare(item.kind, name, tag, path)
}

/// Publishes what `root` holds: generates its index and writes it, returning
/// the index so a caller can report what it declared.
///
/// The pair is what "publishing a repository" means, and every caller wants
/// both halves, so the pair is named once rather than spelled out at each
/// site with its own wording for the same two steps.
pub fn publish_repository_index(root: &Path) -> Result<RepositoryIndex, IndexError> {
    let index = generate_repository_index(root)?;
    write_repository_index(root, &index)?;
    Ok(index)
}

/// Writes `index` to `root`, replacing any existing one.
pub(crate) fn write_repository_index(
    root: &Path,
    index: &RepositoryIndex,
) -> Result<(), IndexError> {
    let path = root.join(daemon_config::consts::REPOSITORY_INDEX_FILE);
    let content = json5_pretty::to_string_pretty(index)
        .map_err(|e| IndexError::Unreadable(format!("failed to serialize the index: {e}")))?;
    config::atomic_write::publish_atomic(&path, |tmp| std::fs::write(tmp, format!("{content}\n")))
        .map_err(|source| IndexError::Io {
            path: path.display().to_string(),
            source,
        })?;
    Ok(())
}

/// Reads the index committed at `root`.
pub(crate) fn read_repository_index(root: &Path) -> Result<RepositoryIndex, IndexError> {
    let path = root.join(daemon_config::consts::REPOSITORY_INDEX_FILE);
    PeppyRepositoryIndexParser::from_path(&path).map_err(|e| IndexError::Unreadable(e.to_string()))
}

/// A declared item resolved against its tree: the bytes of the file that
/// declares it, and what the parse of those bytes recorded beyond the
/// identity.
pub(crate) struct ResolvedItem {
    pub bytes: Vec<u8>,
    pub content: DeclaredContent,
}

/// Resolves one declared item against the tree at `root`, returning the
/// bytes of the file that declares it and the links it declares.
///
/// `root` must already be canonical. The parse is not redundant with the
/// index: the index states where an item is, the manifest states what it
/// is. Without checking the two agree, a stale index would silently serve
/// the wrong identity and a repository could file a README under `nodes`.
pub(crate) fn resolve_declared_item(
    root: &Path,
    item: &DeclaredItem<'_>,
) -> Result<ResolvedItem, String> {
    let joined = root.join(item.path.as_path());
    // Canonicalizing is the only way to catch a target reached through a
    // symlink that leaves the tree: the walk never follows a symlinked
    // directory, but reading a symlinked file does follow it.
    let canonical = std::fs::canonicalize(&joined).map_err(|e| format!("cannot be read: {e}"))?;
    if !canonical.starts_with(root) {
        return Err(format!(
            "resolves to {}, which is outside the repository",
            canonical.display()
        ));
    }
    if !canonical.is_file() {
        return Err("is not a file".to_owned());
    }
    let bytes = std::fs::read(&canonical).map_err(|e| format!("cannot be read: {e}"))?;
    let content = std::str::from_utf8(&bytes).map_err(|e| format!("is not valid UTF-8: {e}"))?;

    let declared = declaration_of(item.kind, content, item.path.as_path())
        .map_err(|detail| format!("is not a {}: {detail}", item.kind))?;
    let expected_tag = item.tag.map_or_default(ItemTag::as_str);
    if declared.name != item.name.as_str() || declared.tag != expected_tag {
        let found = format_identity(&declared.name, &declared.tag);
        return Err(format!("declares `{found}`"));
    }

    Ok(ResolvedItem {
        bytes,
        content: declared.content,
    })
}

/// What a document declares when read as `kind`: its identity, and what
/// it records beyond it.
struct Declaration {
    name: String,
    /// Empty for a launcher and for hardware.
    tag: String,
    content: DeclaredContent,
}

/// Why a document does not declare an item of the kind it is read as.
#[derive(Debug, thiserror::Error)]
enum DeclarationError {
    /// A node manifest with a pairing section.
    #[error(transparent)]
    UsesPairings(ConfigError),
    #[error("{0}")]
    Unusable(String),
}

impl From<ConfigError> for DeclarationError {
    fn from(error: ConfigError) -> Self {
        match error {
            ConfigError::Parsing(ParsingError::PairingSection { .. }) => Self::UsesPairings(error),
            other => Self::Unusable(other.to_string()),
        }
    }
}

/// The declaration a document makes when read as `kind`: its `(name, tag)`,
/// with an empty tag for a kind that has none, plus what it records beyond
/// them.
///
/// The single place that maps a kind to its parser and pulls the declaration
/// out. Both the walk (discovering items) and [`resolve_declared_item`]
/// (verifying a listed path still declares what it was filed under) go
/// through it, so the two ways of learning what a file declares cannot
/// disagree. `Err` carries why the file is not a usable `kind`: it does not
/// parse as one, carries a `peppy_schema` that is not this kind's, or (for a
/// launcher or hardware) has no usable file stem to take a name from.
fn declaration_of(
    kind: RepoItemKind,
    content: &str,
    path: &Path,
) -> Result<Declaration, DeclarationError> {
    match kind {
        RepoItemKind::Node => {
            let parsed = NodeConfigParser::from_content(content)?;
            Ok(Declaration {
                name: parsed.manifest.name.as_str().to_owned(),
                tag: parsed.manifest.tag.clone(),
                content: DeclaredContent::Node {
                    links: DeclaredLinks::from(&parsed.manifest),
                    descriptions: CachedDescriptions::of_document(&parsed.manifest.description),
                },
            })
        }
        RepoItemKind::Launcher => {
            let parsed = PeppyLauncherParser::from_content(content)
                .map_err(|e| DeclarationError::Unusable(e.to_string()))?;
            if parsed.peppy_schema != PeppySchema::LauncherV1 {
                return Err(DeclarationError::Unusable("wrong schema tag".to_owned()));
            }
            // This matches `resolve_launcher_path`, which appends `.json5` to
            // a bare name when looking up a launcher file.
            Ok(Declaration {
                name: file_stem_name(path)?,
                tag: String::new(),
                content: DeclaredContent::Launcher {
                    descriptions: CachedDescriptions::of_document(&parsed.description),
                },
            })
        }
        RepoItemKind::Contract => {
            let parsed = PeppyContractParser::from_content(content)
                .map_err(|e| DeclarationError::Unusable(e.to_string()))?;
            Ok(Declaration {
                name: parsed.manifest.name.as_str().to_owned(),
                tag: parsed.manifest.tag.clone(),
                content: DeclaredContent::Contract {
                    descriptions: CachedDescriptions::of_contract(&parsed),
                },
            })
        }
        RepoItemKind::McpExposure => {
            let parsed = PeppyMcpExposureParser::from_content(content)
                .map_err(|e| DeclarationError::Unusable(e.to_string()))?;
            Ok(Declaration {
                name: parsed.manifest.name.as_str().to_owned(),
                tag: parsed.manifest.tag.clone(),
                content: DeclaredContent::McpExposure,
            })
        }
        RepoItemKind::Hardware => {
            let parsed = RobotHardwareParser::from_content(content)
                .map_err(|e| DeclarationError::Unusable(e.to_string()))?;
            Ok(Declaration {
                name: file_stem_name(path)?,
                tag: String::new(),
                content: DeclaredContent::Hardware {
                    descriptions: CachedDescriptions::of_document(&parsed.description),
                },
            })
        }
    }
}

/// The name of a document that states none: its file name without `.json5`.
fn file_stem_name(path: &Path) -> Result<String, DeclarationError> {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| DeclarationError::Unusable("has no usable file stem".to_owned()))
}

/// Verifies the index committed at `root` against the repository itself.
///
/// Three steps, and all three are load-bearing. Parsing refuses a
/// duplicated identity and a path that leaves the tree. Resolving proves
/// every listed path is a real file inside the tree declaring what it was
/// filed under, which is what catches a symlinked file pointing outside:
/// the walk collects it and regeneration reproduces it, so comparing alone
/// would pass while `repo refresh` refused the repository. Comparing
/// against a fresh walk is what catches an item nobody listed.
///
/// An empty result means the index matches the repository.
pub fn check_repository_index(root: &Path) -> Result<Vec<IndexDrift>, IndexError> {
    let root = std::fs::canonicalize(root).map_err(|source| IndexError::Io {
        path: root.display().to_string(),
        source,
    })?;
    let generated = generate_repository_index(&root)?;
    let committed = read_repository_index(&root)?;

    let listed_paths: HashMap<(&str, String), &str> = committed
        .declared_items()
        .map(|item| {
            (
                (item.kind.as_str(), identity_label(&item)),
                item.path.as_str(),
            )
        })
        .collect();

    let mut drifts = Vec::new();
    let mut moved_identities = HashSet::new();
    for item in generated.declared_items() {
        let id = identity_label(&item);
        let found = item.path.as_str().to_owned();
        match listed_paths.get(&(item.kind.as_str(), id.clone())) {
            None => drifts.push(IndexDrift::Unlisted {
                kind: item.kind,
                id,
                path: found,
            }),
            Some(listed) if **listed != found => {
                moved_identities.insert((item.kind.as_str(), id.clone()));
                drifts.push(IndexDrift::Moved {
                    kind: item.kind,
                    id,
                    listed: (*listed).to_owned(),
                    found,
                });
            }
            Some(_) => {}
        }
    }

    for item in committed.declared_items() {
        let id = identity_label(&item);
        // An identity found somewhere else is already reported as moved,
        // and the stale path failing to resolve is the same fact told
        // twice.
        if moved_identities.contains(&(item.kind.as_str(), id.clone())) {
            continue;
        }
        if let Err(detail) = resolve_declared_item(&root, &item) {
            drifts.push(IndexDrift::Unmatched {
                kind: item.kind,
                id,
                path: item.path.as_str().to_owned(),
                detail,
            });
        }
    }

    check_compositions(&root, &generated)?;

    // Sorted by rendered text so the report is reproducible in a test and
    // comparable between two machines.
    drifts.sort_by_key(ToString::to_string);
    Ok(drifts)
}

/// The composition checks on every composed launcher the repository lists,
/// delegated whole to `daemon_config::launcher::check_composition`: every
/// referenced fragment exists and parses, every option provides its axis's
/// interface ids, every adjustment target is defined somewhere, and every
/// legal selection flattens into a valid flat launcher.
///
/// All of this is launcher-local (no node manifests, no daemon), which is
/// what lets it run on a contributor's branch: the commit that adds an
/// option whose shape contradicts an existing adjustment is the commit whose
/// check fails, rather than the first launch that selects it.
fn check_compositions(root: &Path, generated: &RepositoryIndex) -> Result<(), IndexError> {
    let mut problems = Vec::new();
    for item in generated
        .declared_items()
        .filter(|item| item.kind == RepoItemKind::Launcher)
    {
        let launcher_file = root.join(item.path.as_str());
        let parsed = match PeppyLauncherParser::from_path(&launcher_file) {
            Ok(parsed) => parsed,
            Err(e) => {
                problems.push(format!("{} is not a valid launcher: {e}", item.path));
                continue;
            }
        };
        if parsed.components.is_empty() {
            continue;
        }
        problems.extend(daemon_config::launcher::check_composition(
            &parsed,
            &launcher_file,
        ));
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(IndexError::CompositionFailed(problems))
    }
}

fn identity_label(item: &DeclaredItem<'_>) -> String {
    format_identity(item.name.as_str(), item.tag.map_or_default(ItemTag::as_str))
}

/// Walk a repository's working tree for the files that declare items.
///
/// Each `.json5` file is read once and dispatched by the `peppy_schema` value
/// its body declares. A node manifest is required to declare `node/v1`, so the
/// filename carries no special meaning here: a node in `peppy.json5` and a node
/// in any other `.json5` are both found by the same schema dispatch.
pub(crate) fn walk_directory(root: &Path) -> WalkResult {
    // Walked from its canonical form, the same root that
    // `read_published_items` and `check_repository_index` resolve the
    // index's entries against.
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let walker = ignore::WalkBuilder::new(&root)
        .hidden(true)
        // What a repository publishes must not depend on the machine doing
        // the reading. A developer's global gitignore or a clone's
        // `.git/info/exclude` are machine-local, so they are ignored here
        // while the repository's own `.gitignore` and `.ignore` still
        // apply. Without this, one contributor's git config could change
        // the index they generate and commit.
        .git_global(false)
        .git_exclude(false)
        .filter_entry(move |entry| {
            if !entry.file_type().is_some_and(|ft| ft.is_dir()) {
                return true;
            }
            if entry.depth() == 0 {
                return true;
            }
            let name = entry.file_name().to_string_lossy();
            !PRUNED_DIR_NAMES.iter().any(|pruned| name == *pruned)
        })
        .build();

    let index_path = root.join(daemon_config::consts::REPOSITORY_INDEX_FILE);
    let mut claims = ClaimMap::new();
    let mut found = WalkResult::default();

    for entry in walker {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                found.broken.extend(unread_directory(&error, &root));
                continue;
            }
        };
        let path = entry.path();
        // The index is the output of the walk, so one that is broken, such as
        // one with the markers of a merge conflict, never prevents the run
        // that writes it again.
        if !has_json5_extension(path) || path.is_dir() || path == index_path {
            continue;
        }
        let relative_path = relative_to(&root, path);
        if let Err(reason) = collect_document(path, &relative_path, &mut claims, &mut found) {
            found.broken.push(BrokenPath {
                path: relative_path,
                reason,
            });
        }
    }

    found.conflicts = conflicts_from_claims(claims);
    found.uses_pairings.sort();
    found.broken.sort_by(|a, b| a.path.cmp(&b.path));
    found
}

/// `path` relative to `root`, and `.` for the root itself.
fn relative_to(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(relative) if relative.as_os_str().is_empty() => ".".to_owned(),
        Ok(relative) => relative.to_string_lossy().into_owned(),
        Err(_) => path.to_string_lossy().into_owned(),
    }
}

/// The directory that `error` says the walk could not read, or `None` for an
/// error of an ignore file, which has no depth and hides no item. The walk
/// reads the ignore files above the root too, and those belong to the machine
/// and not to the repository.
fn unread_directory(error: &ignore::Error, root: &Path) -> Option<BrokenPath> {
    error.depth()?;
    let path = match error {
        ignore::Error::WithPath { path, .. } => path,
        _ => root,
    };
    let cause = error
        .io_error()
        .map_or_else(|| error.to_string(), |e| e.kind().to_string());
    Some(BrokenPath {
        path: relative_to(root, path),
        reason: format!("cannot be read: {cause}"),
    })
}

/// The kind of item a document of `schema` declares, or `None` for a
/// schema that declares no item.
fn declared_item_kind(schema: PeppySchema) -> Option<RepoItemKind> {
    match schema {
        PeppySchema::NodeV1 => Some(RepoItemKind::Node),
        PeppySchema::LauncherV1 => Some(RepoItemKind::Launcher),
        PeppySchema::ContractV1 => Some(RepoItemKind::Contract),
        PeppySchema::McpExposureV1 => Some(RepoItemKind::McpExposure),
        PeppySchema::HardwareV1 => Some(RepoItemKind::Hardware),
        // The repository's own index declares no item. It is the output of
        // the walk, not an input to it.
        //
        // A fragment file declares no item either: it is a piece of the
        // launcher whose option references it. The walk recognizes the tag
        // so a fragment is never mistaken for an unrecognized schema; the
        // composition checks in `check_repository_index` read and validate
        // the fragments each launcher references.
        PeppySchema::RepositoryV1 | PeppySchema::LauncherFragmentV1 => None,
    }
}

fn has_json5_extension(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "json5")
}

/// The `peppy_schema` that a document declares, `None` when it declares none,
/// or why nobody can tell.
fn declared_schema_tag(content: &str) -> Result<Option<String>, String> {
    let document: Value =
        json5::from_str(content).map_err(|e| format!("is not valid JSON5: {e}"))?;
    match document.get("peppy_schema") {
        None => Ok(None),
        Some(Value::String(tag)) => Ok(Some(tag.clone())),
        Some(_) => Err("declares a `peppy_schema` that is not a string".to_owned()),
    }
}

/// Reads one discovered `.json5` and, when it declares an item, records the
/// claim and pushes the item. `Err` completes a sentence that starts with the
/// path, and says why nobody can tell which item the file declares.
///
/// Every claimant is recorded in `claims`, including the second and later ones
/// that are not pushed to `found.items`; the caller turns identities with several
/// claimants into [`RepoConflict`]s and refuses the whole repository. Which
/// claimant reaches the items is walk-order dependent and deliberately not relied
/// upon.
///
/// A repository is free to hold `.json5` files that declare nothing: an empty
/// file, a document without a schema tag, and a document whose tag names no kind
/// of item are skipped. A document that uses pairings goes to
/// `found.uses_pairings`.
fn collect_document(
    path: &Path,
    relative_path: &str,
    claims: &mut ClaimMap,
    found: &mut WalkResult,
) -> Result<(), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("cannot be read: {e}"))?;
    let content = std::str::from_utf8(&bytes).map_err(|e| format!("is not valid UTF-8: {e}"))?;
    if content.trim().is_empty() {
        return Ok(());
    }
    let Some(tag) = declared_schema_tag(content)? else {
        return Ok(());
    };
    if tag == PAIRING_TAG {
        found.uses_pairings.push(relative_path.to_owned());
        return Ok(());
    }
    let Some(kind) = PeppySchema::from_tag(&tag).and_then(declared_item_kind) else {
        return Ok(());
    };
    // The walk records where an identity is declared and nothing else, so
    // a node's links are not carried into the index.
    let Declaration { name, tag, .. } = match declaration_of(kind, content, path) {
        Ok(declaration) => declaration,
        Err(DeclarationError::UsesPairings(_)) => {
            found.uses_pairings.push(relative_path.to_owned());
            return Ok(());
        }
        Err(DeclarationError::Unusable(reason)) => {
            return Err(format!("is not a valid {kind}: {reason}"));
        }
    };

    let claimants = claims.entry((kind, name.clone(), tag.clone())).or_default();
    claimants.push(relative_path.to_owned());
    if claimants.len() == 1 {
        found.items.push(WalkedItem {
            kind,
            name,
            tag,
            relative_path: relative_path.to_owned(),
        });
    }
    Ok(())
}

/// Writers of the minimal valid manifest of each kind, for tests that build
/// a repository on disk.
#[cfg(test)]
pub(crate) mod test_support {
    use config::consts::NODE_CONFIG_FILE;
    use std::path::Path;

    /// Helper: write a minimal valid node manifest under `dir`.
    pub(crate) fn write_node_json5(dir: &Path, name: &str, tag: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join(NODE_CONFIG_FILE),
            format!(
                r#"{{
  peppy_schema: "node/v1",
  manifest: {{ name: "{name}", tag: "{tag}", description: ["A test node."] }},
  interfaces: {{}},
  execution: {{ language: "rust", build_cmd: ["true"], run_cmd: ["true"] }},
}}"#
            ),
        )
        .unwrap();
    }

    /// Helper: write a `.json5` launcher file at `path` (any name accepted).
    pub(crate) fn write_launcher_json5(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(
            path,
            r#"{
  peppy_schema: "launcher/v1",
  description: ["A test launcher."],
  deployments: []
}"#,
        )
        .unwrap();
    }

    /// Helper: write a minimal valid contract manifest at `path`, returning
    /// the bytes written.
    pub(crate) fn write_contract_json5(path: &Path, name: &str, tag: &str) -> Vec<u8> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let body = format!(
            r#"{{
  peppy_schema: "contract/v1",
  manifest: {{ name: "{name}", tag: "{tag}", description: ["A test contract."] }},
  interfaces: {{}}
}}"#
        );
        std::fs::write(path, &body).unwrap();
        body.into_bytes()
    }

    /// Helper: write a minimal valid MCP exposure manifest at `path`. The
    /// sha256 pin only has to be well-formed here: the walk extracts the
    /// identity and never resolves the pinned contract.
    pub(crate) fn write_mcp_exposure_json5(path: &Path, name: &str, tag: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(
            path,
            format!(
                r#"{{
  peppy_schema: "mcp_exposure/v1",
  manifest: {{ name: "{name}", tag: "{tag}" }},
  server: {{ title: "Test surface" }},
  targets: {{
    camera: {{
      contract: {{
        name: "rgb_camera",
        tag: "v1",
        sha256: "9f2c9f2c9f2c9f2c9f2c9f2c9f2c9f2c9f2c9f2c9f2c9f2c9f2c9f2c9f2c9f2c",
      }},
      services: [
        {{
          member: "video_stream_info",
          tool: "camera.info",
          description: "Report stream parameters.",
          operation: "read_only",
          deadline_ms: 2000,
        }}
      ],
    }},
  }},
}}"#
            ),
        )
        .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use config::consts::NODE_CONFIG_FILE;
    use config::fingerprint::fingerprint_for_bytes;
    use std::assert_matches;

    /// Writes `content` at `path`, and the directories above it.
    fn write_file(path: &Path, content: impl AsRef<[u8]>) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn assert_declares_nothing(repo: &Path) {
        let walked = walk_directory(repo);
        assert_eq!(walked.items, vec![]);
        assert_eq!(walked.broken, vec![]);
        assert_eq!(walked.uses_pairings, Vec::<String>::new());
    }

    /// The identities the walk found, of one kind, as `name:tag` labels.
    fn found(walked: &WalkResult, kind: RepoItemKind) -> Vec<String> {
        walked
            .items
            .iter()
            .filter(|item| item.kind == kind)
            .map(|item| format_identity(&item.name, &item.tag))
            .collect()
    }

    /// The walk dispatches `.json5` files by `peppy_schema`: a node
    /// manifest, a launcher, a contract and an MCP exposure coexisting in the
    /// same repository each land under the matching kind.
    #[test]
    fn walk_directory_dispatches_by_schema() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("mixed");
        write_node_json5(&repo.join("nodes/my_sensor"), "my_sensor", "v1");
        write_launcher_json5(&repo.join("teleop.json5"));
        write_contract_json5(
            &repo.join("interfaces/uvc_camera.json5"),
            "uvc_camera",
            "v1",
        );
        write_mcp_exposure_json5(
            &repo.join("exposures/camera_surface.json5"),
            "camera_surface",
            "v1",
        );

        let walked = walk_directory(&repo);

        assert_eq!(found(&walked, RepoItemKind::Node), vec!["my_sensor:v1"]);
        assert_eq!(found(&walked, RepoItemKind::Launcher), vec!["teleop"]);
        assert_eq!(
            found(&walked, RepoItemKind::Contract),
            vec!["uvc_camera:v1"]
        );
        assert_eq!(
            found(&walked, RepoItemKind::McpExposure),
            vec!["camera_surface:v1"]
        );
        assert!(walked.conflicts.is_empty(), "nothing claimed twice");
    }

    /// One exposure identity claimed by two files is a conflict, exactly as
    /// for every other tagged kind.
    #[test]
    fn walk_directory_refuses_an_exposure_identity_claimed_twice() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        write_mcp_exposure_json5(&repo.join("a/surface.json5"), "camera_surface", "v1");
        write_mcp_exposure_json5(&repo.join("b/surface.json5"), "camera_surface", "v1");

        let walked = walk_directory(&repo);

        assert_eq!(walked.conflicts.len(), 1);
        let conflict = walked.conflicts[0].to_string();
        assert!(conflict.contains("camera_surface"), "{conflict}");
        assert!(conflict.contains("mcp_exposure"), "{conflict}");
    }

    /// Every item records where it was found, relative to the scanned
    /// root, which is what an index entry states.
    #[test]
    fn walk_directory_records_repository_relative_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        write_node_json5(&repo.join("nodes/my_sensor"), "my_sensor", "v1");

        let walked = walk_directory(&repo);

        let item = &walked.items[0];
        assert_eq!(item.relative_path, "nodes/my_sensor/peppy.json5");
    }

    /// The repository's own index declares no item. It is the output of
    /// this walk, not an input to it.
    #[test]
    fn walk_directory_skips_the_repository_index_itself() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        write_node_json5(&repo.join("a"), "a", "v1");
        std::fs::write(
            repo.join(daemon_config::consts::REPOSITORY_INDEX_FILE),
            r#"{ peppy_schema: "repository/v1", nodes: { "a": { "v1": { path: "a/peppy.json5" } } } }"#,
        )
        .unwrap();

        let walked = walk_directory(&repo);

        assert_eq!(found(&walked, RepoItemKind::Node), vec!["a:v1"]);
        assert_eq!(walked.items.len(), 1, "the index is not an item");
    }

    /// Build artifacts and vendored trees are never descended into, so a
    /// manifest under one of them is not published.
    #[test]
    fn walk_directory_skips_pruned_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        write_node_json5(&repo.join("real"), "real", "v1");
        for pruned in PRUNED_DIR_NAMES {
            write_node_json5(&repo.join(pruned).join("buried"), "buried", "v1");
        }

        let walked = walk_directory(&repo);

        assert_eq!(found(&walked, RepoItemKind::Node), vec!["real:v1"]);
    }

    /// The motivating case: one repository declaring one node identity
    /// twice. Both claimants are named, so the report points at the two
    /// files to look at rather than silently keeping whichever the
    /// filesystem happened to yield first.
    #[test]
    fn walk_directory_reports_node_claimed_twice() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("nodes-hub");
        write_node_json5(&repo.join("uvc_recon/rust"), "uvc_recon", "v1");
        write_node_json5(&repo.join("uvc_recon/python"), "uvc_recon", "v1");

        let walked = walk_directory(&repo);

        assert_eq!(walked.conflicts.len(), 1, "one contested identity");
        let conflict = &walked.conflicts[0];
        assert_eq!(conflict.kind, RepoItemKind::Node);
        assert_eq!(conflict.name, "uvc_recon");
        assert_eq!(conflict.tag, "v1");
        assert_eq!(
            conflict.paths,
            vec![
                "uvc_recon/python/peppy.json5".to_owned(),
                "uvc_recon/rust/peppy.json5".to_owned()
            ],
            "both claimants named, by repository-relative path"
        );
        // Only one claimant reaches the item vector; which one is walk
        // order and deliberately not asserted.
        assert_eq!(walked.items.len(), 1);
    }

    /// Launchers are keyed by file stem, so two identically named
    /// launcher files in one repository contest the same identity even
    /// though they live in different directories.
    #[test]
    fn walk_directory_reports_launcher_stem_claimed_twice() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("launchers-hub");
        write_launcher_json5(&repo.join("sim/bringup.json5"));
        write_launcher_json5(&repo.join("real/bringup.json5"));

        let walked = walk_directory(&repo);

        assert_eq!(walked.conflicts.len(), 1);
        assert_eq!(walked.conflicts[0].kind, RepoItemKind::Launcher);
        assert_eq!(walked.conflicts[0].name, "bringup");
        assert_eq!(walked.conflicts[0].tag, "", "launchers carry no tag");
        assert_eq!(walked.conflicts[0].paths.len(), 2);
    }

    /// Contracts are contested the same way as nodes, so a duplicate of either
    /// is caught rather than silently resolved.
    #[test]
    fn walk_directory_reports_a_contract_and_a_node_claimed_twice() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("contracts-hub");
        write_contract_json5(&repo.join("a/rgb.json5"), "rgb_camera", "v1");
        write_contract_json5(&repo.join("b/rgb.json5"), "rgb_camera", "v1");
        write_node_json5(&repo.join("a/camera"), "camera", "v1");
        write_node_json5(&repo.join("b/camera"), "camera", "v1");

        let walked = walk_directory(&repo);

        let kinds: Vec<RepoItemKind> = walked.conflicts.iter().map(|c| c.kind).collect();
        assert_eq!(
            kinds,
            vec![RepoItemKind::Node, RepoItemKind::Contract],
            "one conflict per kind, grouped by kind"
        );
        assert_eq!(walked.conflicts[0].name, "camera");
        assert_eq!(walked.conflicts[1].name, "rgb_camera");
    }

    /// The report is ordered by identity with sorted paths, so it is
    /// reproducible in a test and comparable between two machines whose
    /// filesystems hand back directories in different orders.
    #[test]
    fn walk_directory_conflicts_are_ordered_independently_of_walk_order() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        for dir in ["zzz", "aaa", "mmm"] {
            write_node_json5(&repo.join(dir), "beta", "v1");
        }
        write_node_json5(&repo.join("one"), "alpha", "v1");
        write_node_json5(&repo.join("two"), "alpha", "v1");

        let walked = walk_directory(&repo);

        let names: Vec<&str> = walked.conflicts.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "beta"], "sorted by identity");

        let beta_paths = &walked.conflicts[1].paths;
        assert_eq!(beta_paths.len(), 3, "every claimant is named, not just two");
        let mut sorted = beta_paths.clone();
        sorted.sort();
        assert_eq!(beta_paths, &sorted, "paths sorted");
    }

    /// Same name under different tags is two identities, not a conflict.
    /// This is the guard against the check firing on ordinary versioning.
    #[test]
    fn walk_directory_same_name_different_tags_is_not_a_conflict() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        write_node_json5(&repo.join("v1"), "my_sensor", "v1");
        write_node_json5(&repo.join("v2"), "my_sensor", "v2");

        let walked = walk_directory(&repo);

        assert!(walked.conflicts.is_empty(), "{:?}", walked.conflicts);
        let mut identities = found(&walked, RepoItemKind::Node);
        identities.sort();
        assert_eq!(identities, vec!["my_sensor:v1", "my_sensor:v2"]);
    }

    /// Reading a repository yields the identity the index states, the
    /// fingerprint of the bytes that declare it, and where those bytes are.
    /// A git origin carries the commit, which is the whole point: it is
    /// what lets another machine read the same tree.
    #[test]
    fn read_published_items_records_the_identity_and_where_it_lives() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        write_node_json5(&repo.join("nodes/a"), "a", "v1");
        let index = generate_repository_index(&repo).expect("index the repository");
        write_repository_index(&repo, &index).expect("write the index");

        let commit = GitCommit::parse(&"a".repeat(40)).unwrap();
        let git = read_published_items(
            &repo,
            &ReadSource::Git {
                repo_url: "https://example.invalid/hub".to_owned(),
                repo_ref: Some("main".to_owned()),
                read_ref: Some(ReadRef::Named("main".to_owned())),
                commit: commit.clone(),
            },
        )
        .expect("read the published items");
        let entries = build_cache_entries(git).expect("build cache entries");
        assert_eq!(entries.nodes.len(), 1);
        assert_eq!(entries.nodes[0].origin.path_str(), "nodes/a/peppy.json5");
        assert_eq!(entries.nodes[0].origin.commit(), Some(&commit));

        let manifest = repo.join("nodes/a").join(NODE_CONFIG_FILE);
        assert_eq!(
            entries.nodes[0].sha256,
            ManifestFingerprint::of_bytes(&std::fs::read(&manifest).unwrap()),
            "the fingerprint is of the bytes that declare the node"
        );

        let fs = read_published_items(
            &repo,
            &ReadSource::Fs {
                excluded: Vec::new(),
            },
        )
        .expect("read the published items");
        let entries = build_cache_entries(fs).expect("build cache entries");
        let path_str = entries.nodes[0].origin.path_str();
        let path = Path::new(path_str.as_ref());
        assert!(path.is_absolute());
        assert!(
            path.starts_with(std::fs::canonicalize(&repo).unwrap()),
            "an fs origin is joined onto the canonical root, so attribution \
             and exclusion can compare it against one"
        );
    }

    /// Reading a repository records the contract links each node manifest
    /// declares, exactly as the manifest spells them, so a
    /// search over the cache answers without re-reading the manifest.
    #[test]
    fn read_published_items_records_the_links_each_node_declares() {
        use crate::services::repo::cache::test_support::{consumes, implements};
        use config::node::Cardinality;

        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let pin = "c".repeat(64);
        std::fs::create_dir_all(repo.join("nodes/linked")).unwrap();
        std::fs::write(
            repo.join("nodes/linked").join(NODE_CONFIG_FILE),
            format!(
                r#"{{
  peppy_schema: "node/v1",
  manifest: {{
    name: "linked",
    tag: "v1",
    description: ["A test node."],
    implements: [{{ name: "rgb_camera", tag: "v1", link_id: "camera", sha256: "{pin}" }}],
    depends_on: {{
      contracts: [{{ name: "depth", tag: "v2", link_id: "depth_in", cardinality: "zero_or_one" }}],
    }},
  }},
  interfaces: {{ topics: {{ consumes: [{{ link_id: "depth_in", name: "frames" }}] }} }},
  execution: {{ language: "rust", build_cmd: ["true"], run_cmd: ["true"] }},
}}"#
            ),
        )
        .unwrap();
        write_node_json5(&repo.join("nodes/plain"), "plain", "v1");
        let index = generate_repository_index(&repo).expect("index the repository");
        write_repository_index(&repo, &index).expect("write the index");

        let items = read_published_items(
            &repo,
            &ReadSource::Fs {
                excluded: Vec::new(),
            },
        )
        .expect("read the published items");
        let entries = build_cache_entries(items).expect("build cache entries");
        let node = |name: &str| {
            entries
                .nodes
                .iter()
                .find(|n| n.node_name.as_str() == name)
                .unwrap_or_else(|| panic!("{name} is cached"))
        };

        assert_eq!(
            node("linked").links,
            DeclaredLinks {
                implements: vec![implements("rgb_camera", "v1", "camera", Some(&pin))],
                contracts: vec![consumes(
                    "depth",
                    "v2",
                    "depth_in",
                    Cardinality::ZeroOrOne,
                    None
                )],
            }
        );
        assert_eq!(node("plain").links, DeclaredLinks::default());
    }

    /// A repository with no index publishes nothing, and the refusal names
    /// the file and how to produce it. There is no walk to fall back to:
    /// what a machine caches is what the repository stated, or nothing.
    #[test]
    fn read_published_items_refuses_a_repository_with_no_index() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        write_node_json5(&repo.join("nodes/a"), "a", "v1");

        let (kind, detail) = read_published_items(
            &repo,
            &ReadSource::Fs {
                excluded: Vec::new(),
            },
        )
        .expect_err("an unpublished repository contributes nothing");
        assert_eq!(
            kind,
            RepoReadFailure::Unreachable,
            "nothing was read, which is not the same as reading something wrong"
        );
        assert!(
            detail.contains(daemon_config::consts::REPOSITORY_INDEX_FILE),
            "got: {detail}"
        );
        assert!(detail.contains("peppy repo index"), "got: {detail}");
    }

    /// An index entry naming a file that is not there names the item and
    /// the path, rather than dropping it and leaving the identity to
    /// resolve as "not found" somewhere much later.
    #[test]
    fn read_published_items_names_an_entry_whose_file_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        write_node_json5(&repo.join("nodes/a"), "a", "v1");
        let index = generate_repository_index(&repo).expect("index the repository");
        write_repository_index(&repo, &index).expect("write the index");
        std::fs::remove_file(repo.join("nodes/a").join(NODE_CONFIG_FILE)).unwrap();

        let (kind, detail) = read_published_items(
            &repo,
            &ReadSource::Fs {
                excluded: Vec::new(),
            },
        )
        .expect_err("a listed path that is not there is a refusal");
        assert_eq!(
            kind,
            RepoReadFailure::Conflict,
            "the index states something the tree does not hold"
        );
        assert!(detail.contains("a:v1"), "got: {detail}");
        assert!(detail.contains("nodes/a/peppy.json5"), "got: {detail}");
    }

    /// A schema tag the walk does not recognize is skipped, not refused, so
    /// a repository can hold a document of a schema this peppy does not
    /// know without failing its walk.
    #[test]
    fn an_unrecognized_schema_tag_is_skipped_rather_than_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        write_file(
            &repo.join("later.json5"),
            r#"{ peppy_schema: "repository/v99" }"#,
        );

        assert_declares_nothing(repo);
    }

    /// A repository is free to hold `.json5` files that declare no item, and
    /// a directory whose name ends in `.json5` is not a file.
    #[test]
    fn a_file_that_declares_no_item_is_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        write_file(&repo.join("settings.json5"), "{ unrelated: true }");
        write_file(
            &repo.join("list.json5"),
            "['node/v1', +0x1F, Infinity, 1e400]",
        );
        write_file(&repo.join("empty.json5"), "");
        write_file(&repo.join("blank.json5"), " \n\t\n");
        write_file(
            &repo.join("fragment.json5"),
            r#"{ peppy_schema: "launcher_fragment/v1", unknown_field: 1 }"#,
        );
        write_file(&repo.join("directory.json5/readme.md"), "not JSON5");

        assert_declares_nothing(repo);
    }

    /// An author who keeps a broken document on purpose, such as a test
    /// fixture, takes it out of the walk.
    #[test]
    fn a_broken_file_outside_the_walk_is_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        write_file(&repo.join(".ignore"), "fixtures/\n");
        write_file(&repo.join("fixtures/broken.json5"), "{ broken");
        write_file(&repo.join(".hidden/broken.json5"), "{ broken");
        write_file(&repo.join("target/broken.json5"), "{ broken");

        assert_declares_nothing(repo);
    }

    /// The walk reads the ignore files above the root, and a mistake in one of
    /// them is not a mistake of the repository.
    #[test]
    fn a_broken_ignore_file_above_the_repository_is_not_refused() {
        let tmp = tempfile::tempdir().unwrap();
        write_file(&tmp.path().join(".ignore"), "{unclosed\n");
        let repo = tmp.path().join("hub");
        write_node_json5(&repo.join("nodes/a"), "a", "v1");

        let walked = walk_directory(&repo);

        assert_eq!(walked.broken, vec![]);
        assert_eq!(found(&walked, RepoItemKind::Node), vec!["a:v1"]);
    }

    /// A repository with every kind is indexed exactly once per identity,
    /// in a deterministic order.
    #[test]
    fn generate_finds_every_kind() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("hub");
        write_node_json5(&repo.join("nodes/my_sensor"), "my_sensor", "v1");
        write_node_json5(&repo.join("nodes/my_sensor_v2"), "my_sensor", "v2");
        write_launcher_json5(&repo.join("teleop.json5"));
        write_contract_json5(&repo.join("interfaces/rgb.json5"), "rgb_camera", "v1");
        write_mcp_exposure_json5(&repo.join("exposures/surface.json5"), "surface", "v1");

        let index = generate_repository_index(&repo).expect("generates");

        let declared: Vec<String> = index
            .declared_items()
            .map(|item| format!("{item} -> {}", item.path))
            .collect();
        assert_eq!(
            declared,
            vec![
                "node `my_sensor:v1` -> nodes/my_sensor/peppy.json5",
                "node `my_sensor:v2` -> nodes/my_sensor_v2/peppy.json5",
                "launcher `teleop` -> teleop.json5",
                "contract `rgb_camera:v1` -> interfaces/rgb.json5",
                "mcp_exposure `surface:v1` -> exposures/surface.json5",
            ]
        );
    }

    /// The same tree yields the same index regardless of the order its
    /// files were created in, so a generated index is comparable between
    /// machines rather than a record of one filesystem's walk order.
    #[test]
    fn generate_is_deterministic_across_creation_order() {
        let render = |order: [&str; 4]| {
            let tmp = tempfile::tempdir().unwrap();
            let repo = tmp.path().join("hub");
            for name in order {
                write_node_json5(&repo.join(name), name, "v1");
            }
            let index = generate_repository_index(&repo).expect("generates");
            json5_pretty::to_string_pretty(&index).expect("serializes")
        };
        assert_eq!(
            render(["zulu", "alpha", "mike", "bravo"]),
            render(["bravo", "mike", "alpha", "zulu"])
        );
    }

    /// Generation refuses a repository that claims one identity twice and
    /// names both files, so the author sees which two claims collide.
    #[test]
    fn generate_fails_naming_both_paths_on_a_duplicate() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("hub");
        write_node_json5(&repo.join("uvc/rust"), "uvc", "v1");
        write_node_json5(&repo.join("uvc/python"), "uvc", "v1");

        let err = generate_repository_index(&repo).expect_err("a contested identity is refused");

        assert_matches!(err, IndexError::ContestedIdentity(_));
        let message = err.to_string();
        assert!(message.contains("uvc:v1"), "{message}");
        assert!(message.contains("uvc/rust/peppy.json5"), "{message}");
        assert!(message.contains("uvc/python/peppy.json5"), "{message}");
    }

    #[test]
    fn generate_fails_on_a_duplicate_launcher_stem() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("hub");
        write_launcher_json5(&repo.join("sim/bringup.json5"));
        write_launcher_json5(&repo.join("real/bringup.json5"));

        let err = generate_repository_index(&repo).expect_err("a contested stem is refused");
        assert!(err.to_string().contains("bringup"), "{err}");
    }

    /// An identity the index has no way to state is refused rather than
    /// skipped. Skipping would write an index that `--check` calls correct
    /// while the item is invisible to peppy.
    #[test]
    fn generate_fails_on_an_identity_the_index_cannot_state() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("hub");
        write_node_json5(&repo.join("dotted"), "my_sensor", "v0.1.0");

        let err = generate_repository_index(&repo).expect_err("a dotted tag is refused");
        assert_matches!(err, IndexError::Unrepresentable(_));
        let message = err.to_string();
        assert!(message.contains("dotted/peppy.json5"), "{message}");
        assert!(message.contains("v0.1.0"), "{message}");
    }

    /// Every document that uses pairings is named, so its author learns what to
    /// rewrite instead of publishing an index that leaves the item out.
    #[test]
    fn generate_names_every_document_that_uses_pairings() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        write_node_json5(&repo.join("nodes/sensor"), "sensor", "v1");
        std::fs::write(
            repo.join("arm_link.json5"),
            r#"{ peppy_schema: "pairing/v1", manifest: { name: "arm_link", tag: "v1" } }"#,
        )
        .unwrap();
        for section in ["pairings", "pairing_observers"] {
            let dir = repo.join("nodes").join(section);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(NODE_CONFIG_FILE),
                format!(
                    r#"{{
  peppy_schema: "node/v1",
  manifest: {{
    name: "{section}",
    tag: "v1",
    description: ["A test node."],
    depends_on: {{ {section}: [] }},
  }},
  interfaces: {{}},
  execution: {{ language: "rust", build_cmd: ["true"], run_cmd: ["true"] }},
}}"#
                ),
            )
            .unwrap();
        }

        let refusal = publish_repository_index(&repo).unwrap_err().to_string();

        assert_eq!(
            refusal,
            format!(
                "Peppy has no pairings, and these documents use them:\
                 \n  - arm_link.json5\
                 \n  - nodes/pairing_observers/peppy.json5\
                 \n  - nodes/pairings/peppy.json5\
                 \nFor each of them, {PAIRING_REPLACEMENT}"
            )
        );
        assert!(
            !repo
                .join(daemon_config::consts::REPOSITORY_INDEX_FILE)
                .exists(),
            "a refused index is not written"
        );

        std::fs::write(
            repo.join(daemon_config::consts::REPOSITORY_INDEX_FILE),
            r#"{ peppy_schema: "repository/v1", nodes: { "sensor": { "v1": { path: "nodes/sensor/peppy.json5" } } } }"#,
        )
        .unwrap();
        assert_eq!(
            check_repository_index(&repo).unwrap_err().to_string(),
            refusal,
            "the check refuses the repository for the same reason"
        );
    }

    /// Every path whose items the index would leave out is named with its
    /// reason, in the write and in the check, and the committed index stays
    /// as it is.
    #[test]
    fn generate_names_every_path_it_cannot_index() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        write_node_json5(&repo.join("ok"), "ok", "v1");
        write_file(
            &repo.join("contract.json5"),
            r#"{
  peppy_schema: "contract/v1",
  manifest: { name: "rgb_camera", tag: "v1", description: ["A test contract."] },
  interfaces: { topics: [{ name: "frames", message_format: { width: "u32" } }] },
}"#,
        );
        write_file(
            &repo.join("exposure.json5"),
            r#"{
  peppy_schema: "mcp_exposure/v1",
  manifest: { name: "twice", tag: "v1" },
  server: { title: "Twice" },
  targets: {
    cam: {
      contract: { name: "rgb_camera", tag: "v1" },
      services: [
        { member: "info", tool: "cam.same", description: "A.", operation: "read_only", deadline_ms: 2000 },
        { member: "info", tool: "cam.same", description: "B.", operation: "read_only", deadline_ms: 2000 },
      ],
    },
  },
}"#,
        );
        write_file(&repo.join("latin1.json5"), b"{ name: \"caf\xe9\" }");
        write_file(
            &repo.join("launcher.json5"),
            r#"{ peppy_schema: "launcher/v1", description: ["A test launcher."], deployment: [] }"#,
        );
        write_file(
            &repo.join("schema.json5"),
            r#"{ peppy_schema: ["node/v1"] }"#,
        );
        write_file(
            &repo.join("syntax/peppy.json5"),
            "{\n  peppy_schema: \"node/v1\"\n  manifest: {},\n}",
        );
        write_file(
            &repo.join("typo/peppy.json5"),
            r#"{
  peppy_schema: "node/v1",
  manifest: { name: "typo", tag: "v1", descripton: ["A test node."] },
  interfaces: {},
  execution: { language: "rust", build_cmd: ["true"], run_cmd: ["true"] },
}"#,
        );

        let error = publish_repository_index(&repo).unwrap_err();

        let IndexError::RefusedPaths {
            uses_pairings,
            broken,
        } = &error
        else {
            panic!("expected refused paths, got: {error}");
        };
        assert_eq!(*uses_pairings, Vec::<String>::new());
        let expected = [
            ("contract.json5", "is not a valid contract: ", "description"),
            (
                "exposure.json5",
                "is not a valid mcp_exposure: ",
                "more than once",
            ),
            ("latin1.json5", "is not valid UTF-8: ", "index 12"),
            (
                "launcher.json5",
                "is not a valid launcher: ",
                "`deployment`",
            ),
            (
                "schema.json5",
                "declares a `peppy_schema` that is not a string",
                "",
            ),
            (
                "syntax/peppy.json5",
                "is not valid JSON5: ",
                "expected comma at line 3 column 3",
            ),
            ("typo/peppy.json5", "is not a valid node: ", "`descripton`"),
        ];
        assert_eq!(broken.len(), expected.len(), "{broken:?}");
        let refusal = error.to_string();
        for (broken, (path, start, cause)) in broken.iter().zip(expected) {
            assert_eq!(broken.path, path);
            assert!(broken.reason.starts_with(start), "{broken}");
            assert!(broken.reason.contains(cause), "{broken}");
            assert!(refusal.contains(&format!("\n  - {broken}")), "{refusal}");
        }
        assert!(refusal.contains("`.ignore`"), "{refusal}");
        let index_path = repo.join(daemon_config::consts::REPOSITORY_INDEX_FILE);
        assert!(!index_path.exists(), "a refused index is not written");
        assert_eq!(
            check_repository_index(&repo).unwrap_err().to_string(),
            refusal,
            "the check names the paths of a repository with no index too"
        );

        let committed = r#"{ peppy_schema: "repository/v1", nodes: { ok: { v1: { path: "ok/peppy.json5" } } } } // kept"#;
        write_file(&index_path, committed);
        assert_eq!(
            check_repository_index(&repo).unwrap_err().to_string(),
            refusal
        );
        assert_eq!(
            publish_repository_index(&repo).unwrap_err().to_string(),
            refusal
        );
        assert_eq!(std::fs::read_to_string(&index_path).unwrap(), committed);
    }

    /// One run names everything to repair, whatever the reason.
    #[test]
    fn generate_names_the_pairings_and_the_broken_paths_together() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        write_file(
            &repo.join("arm_link.json5"),
            r#"{ peppy_schema: "pairing/v1" }"#,
        );
        write_file(&repo.join("syntax.json5"), "{");

        let refusal = generate_repository_index(repo).unwrap_err().to_string();

        assert_eq!(
            refusal,
            format!(
                "Peppy has no pairings, and these documents use them:\
                 \n  - arm_link.json5\
                 \nFor each of them, {PAIRING_REPLACEMENT}\
                 \n\n\
                 Peppy cannot index these paths:\
                 \n  - syntax.json5 is not valid JSON5: EOF parsing object at line 1 column 1\
                 \nCorrect each of them, or exclude it with a `.ignore` file if it is broken on \
                 purpose, such as a test fixture"
            )
        );
    }

    #[test]
    #[cfg(unix)]
    fn generate_names_a_file_and_a_directory_that_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        write_file(&repo.join(".ignore"), "ignored/\n");
        std::os::unix::fs::symlink("missing.json5", repo.join("dangling.json5")).unwrap();
        let closed = [repo.join("closed"), repo.join("ignored")];
        let set_mode = |mode| {
            for dir in &closed {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
            }
        };
        for dir in &closed {
            std::fs::create_dir(dir).unwrap();
        }
        set_mode(0o000);
        let reads_every_directory = std::fs::read_dir(&closed[0]).is_ok();
        let walked = walk_directory(repo);
        set_mode(0o755);

        let mut expected = vec![
            "closed cannot be read: permission denied",
            "dangling.json5 cannot be read: No such file or directory (os error 2)",
        ];
        if reads_every_directory {
            eprintln!("SKIPPING the closed directory: root reads every directory");
            expected.remove(0);
        }
        let broken: Vec<String> = walked.broken.iter().map(ToString::to_string).collect();
        assert_eq!(broken, expected);
    }

    /// The write repairs an index that does not parse, such as one with the
    /// markers of a merge conflict: it is the output of the walk.
    #[test]
    fn a_broken_index_is_written_again() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        write_node_json5(&repo.join("nodes/a"), "a", "v1");
        write_file(
            &repo.join(daemon_config::consts::REPOSITORY_INDEX_FILE),
            "<<<<<<< HEAD\n{}\n=======\n",
        );
        assert_matches!(check_repository_index(repo), Err(IndexError::Unreadable(_)));

        publish_repository_index(repo).expect("the index is written again");

        assert_eq!(check_repository_index(repo).expect("checks"), vec![]);
    }

    /// A repository that publishes nothing gets an index with no sections,
    /// which is valid. Only a missing index means it has not adopted one.
    #[test]
    fn generate_produces_an_empty_index_for_an_empty_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("empty");
        std::fs::create_dir_all(&repo).unwrap();

        let index = generate_repository_index(&repo).expect("generates");
        assert_eq!(index.declared_count(), 0);

        write_repository_index(&repo, &index).expect("writes");
        assert!(check_repository_index(&repo).expect("checks").is_empty());
    }

    /// The load-bearing test of the index: what the index reader
    /// resolves from a generated index is exactly what the walk found,
    /// identity for identity, path for path, byte for byte.
    #[test]
    fn generate_write_read_round_trip_matches_the_walk() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("hub");
        write_node_json5(&repo.join("nodes/a"), "a", "v1");
        write_node_json5(&repo.join("nodes/b"), "b", "v2");
        write_launcher_json5(&repo.join("teleop.json5"));
        write_contract_json5(&repo.join("interfaces/rgb.json5"), "rgb_camera", "v1");
        write_mcp_exposure_json5(&repo.join("exposures/surface.json5"), "surface", "v1");

        let walked = walk_directory(&repo);
        let index = generate_repository_index(&repo).expect("generates");
        write_repository_index(&repo, &index).expect("writes");

        let root = std::fs::canonicalize(&repo).unwrap();
        let committed = read_repository_index(&root).expect("reads back");
        let resolved: Vec<(&str, String, String, String)> = committed
            .declared_items()
            .map(|item| {
                let resolved = resolve_declared_item(&root, &item).expect("resolves");
                (
                    item.kind.as_str(),
                    identity_label(&item),
                    item.path.as_str().to_owned(),
                    fingerprint_for_bytes(&resolved.bytes),
                )
            })
            .collect();

        let mut from_walk: Vec<(&str, String, String, String)> = walked
            .items
            .iter()
            .map(|item| {
                let bytes = std::fs::read(root.join(&item.relative_path)).expect("walked file");
                (
                    item.kind.as_str(),
                    format_identity(&item.name, &item.tag),
                    item.relative_path.clone(),
                    fingerprint_for_bytes(&bytes),
                )
            })
            .collect();
        from_walk.sort();
        let mut from_index = resolved;
        from_index.sort();
        assert_eq!(from_index, from_walk);
    }

    /// A freshly generated index matches the repository it came from.
    #[test]
    fn check_passes_on_a_freshly_generated_index() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("hub");
        write_node_json5(&repo.join("nodes/a"), "a", "v1");
        write_launcher_json5(&repo.join("teleop.json5"));
        let index = generate_repository_index(&repo).expect("generates");
        write_repository_index(&repo, &index).expect("writes");

        assert_eq!(check_repository_index(&repo).expect("checks"), vec![]);
    }

    /// The mistake people will actually make: add an item, forget the
    /// index. The item would otherwise be silently invisible.
    #[test]
    fn check_reports_an_item_nobody_listed() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("hub");
        write_node_json5(&repo.join("nodes/a"), "a", "v1");
        let index = generate_repository_index(&repo).expect("generates");
        write_repository_index(&repo, &index).expect("writes");
        write_contract_json5(&repo.join("robot/wrist.json5"), "wrist_camera", "v1");

        let drifts = check_repository_index(&repo).expect("checks");

        assert_eq!(
            drifts,
            vec![IndexDrift::Unlisted {
                kind: RepoItemKind::Contract,
                id: "wrist_camera:v1".to_owned(),
                path: "robot/wrist.json5".to_owned(),
            }]
        );
        assert!(
            drifts[0].to_string().contains("peppy_repository.json5"),
            "{}",
            drifts[0]
        );
    }

    /// An item moved without updating the index, and an entry whose file
    /// is gone, are both named rather than silently resolving.
    #[test]
    fn check_reports_moved_and_unmatched_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("hub");
        write_node_json5(&repo.join("old"), "a", "v1");
        write_contract_json5(&repo.join("gone.json5"), "rgb_camera", "v1");
        let index = generate_repository_index(&repo).expect("generates");
        write_repository_index(&repo, &index).expect("writes");

        std::fs::remove_file(repo.join("gone.json5")).unwrap();
        std::fs::remove_dir_all(repo.join("old")).unwrap();
        write_node_json5(&repo.join("new"), "a", "v1");

        let drifts = check_repository_index(&repo).expect("checks");

        assert_eq!(
            drifts
                .iter()
                .filter(|d| matches!(d, IndexDrift::Moved { .. }))
                .cloned()
                .collect::<Vec<_>>(),
            vec![IndexDrift::Moved {
                kind: RepoItemKind::Node,
                id: "a:v1".to_owned(),
                listed: "old/peppy.json5".to_owned(),
                found: "new/peppy.json5".to_owned(),
            },],
            "a moved identity is reported once, as a move"
        );
        let unmatched = drifts
            .iter()
            .find_map(|d| match d {
                IndexDrift::Unmatched { id, detail, .. } => Some((id, detail)),
                _ => None,
            })
            .expect("the deleted contract");
        assert_eq!(unmatched.0, "rgb_camera:v1");
        assert!(unmatched.1.contains("cannot be read"), "{}", unmatched.1);
    }

    /// Kind is checked as much as identity: a contract filed under
    /// `nodes` produces both an unmatched entry and an unlisted item,
    /// because the comparison is per kind and the two cannot cancel out.
    #[test]
    fn check_reports_an_item_filed_under_the_wrong_kind() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("hub");
        write_contract_json5(&repo.join("rgb.json5"), "rgb_camera", "v1");
        std::fs::write(
            repo.join(daemon_config::consts::REPOSITORY_INDEX_FILE),
            r#"{
  peppy_schema: "repository/v1",
  nodes: { "rgb_camera": { "v1": { path: "rgb.json5" } } },
}"#,
        )
        .unwrap();

        let drifts = check_repository_index(&repo).expect("checks");

        assert_eq!(drifts.len(), 2, "{drifts:?}");
        assert!(drifts.iter().any(|d| matches!(
            d,
            IndexDrift::Unlisted {
                kind: RepoItemKind::Contract,
                ..
            }
        )));
        assert!(drifts.iter().any(|d| matches!(
            d,
            IndexDrift::Unmatched {
                kind: RepoItemKind::Node,
                ..
            }
        )));
    }

    /// An entry pointing at the right kind but the wrong identity is
    /// caught by re-reading the manifest, which is why the reader parses
    /// rather than trusting the index.
    #[test]
    fn check_reports_an_entry_whose_manifest_declares_another_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("hub");
        write_node_json5(&repo.join("nodes/a"), "a", "v1");
        std::fs::write(
            repo.join(daemon_config::consts::REPOSITORY_INDEX_FILE),
            r#"{
  peppy_schema: "repository/v1",
  nodes: { "renamed": { "v1": { path: "nodes/a/peppy.json5" } } },
}"#,
        )
        .unwrap();

        let drifts = check_repository_index(&repo).expect("checks");

        let unmatched = drifts
            .iter()
            .find_map(|d| match d {
                IndexDrift::Unmatched { id, detail, .. } => Some((id, detail)),
                _ => None,
            })
            .expect("an unmatched entry");
        assert_eq!(unmatched.0, "renamed:v1");
        assert!(unmatched.1.contains("declares `a:v1`"), "{}", unmatched.1);
    }

    /// The one case comparing alone would miss: the walk does not follow
    /// a symlinked directory, but reading a symlinked file does follow
    /// it, so regeneration reproduces the entry and only resolving the
    /// path catches that it leaves the tree.
    #[test]
    #[cfg(unix)]
    fn check_rejects_a_symlinked_file_that_escapes_the_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        write_node_json5(&outside, "smuggled", "v1");

        let repo = tmp.path().join("hub");
        std::fs::create_dir_all(repo.join("nodes")).unwrap();
        std::os::unix::fs::symlink(
            outside.join(NODE_CONFIG_FILE),
            repo.join("nodes/peppy.json5"),
        )
        .unwrap();

        let index = generate_repository_index(&repo).expect("the walk reads through the symlink");
        write_repository_index(&repo, &index).expect("writes");

        let drifts = check_repository_index(&repo).expect("checks");
        let detail = drifts
            .iter()
            .find_map(|d| match d {
                IndexDrift::Unmatched { detail, .. } => Some(detail.clone()),
                _ => None,
            })
            .expect("the escaping entry is refused");
        assert!(detail.contains("outside the repository"), "{detail}");
    }

    /// A missing index is not the same as an empty one, and the message
    /// says which file was looked for.
    #[test]
    fn check_fails_when_the_repository_has_no_index() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("hub");
        write_node_json5(&repo.join("nodes/a"), "a", "v1");

        let err = check_repository_index(&repo).expect_err("a missing index is refused");
        assert!(err.to_string().contains("peppy_repository.json5"), "{err}");
    }

    /// A fragment file is recognized by the walk but never listed: it is a
    /// piece of the launcher whose option references it, so it neither takes
    /// a launcher name nor needs an index entry.
    #[test]
    fn a_fragment_file_is_never_a_listed_item() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("hub");
        write_launcher_json5(&repo.join("teleop.json5"));
        std::fs::create_dir_all(repo.join("fragments")).unwrap();
        std::fs::write(
            repo.join("fragments/cameras.json5"),
            r#"{ peppy_schema: "launcher_fragment/v1", deployments: [] }"#,
        )
        .unwrap();

        let walked = walk_directory(&repo);

        assert_eq!(walked.conflicts, Vec::new());
        assert_eq!(
            found(&walked, RepoItemKind::Launcher),
            vec!["teleop".to_owned()],
            "the fragment must not claim a launcher identity"
        );
        let index = generate_repository_index(&repo).expect("generates");
        assert_eq!(index.declared_count(), 1);
    }

    /// A composed launcher whose every legal selection flattens passes
    /// `--check`, and the fragment it references is validated through the
    /// launcher's reference (not as an item).
    #[test]
    fn check_passes_a_composed_launcher_with_fragments() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("hub");
        std::fs::create_dir_all(repo.join("fragments")).unwrap();
        std::fs::write(
            repo.join("fragments/mujoco.json5"),
            r#"{
                peppy_schema: "launcher_fragment/v1",
                deployments: [
                    { source: { name: "sim", tag: "v1" },
                      instances: [{ instance_id: "arm_inst" }] },
                ],
            }"#,
        )
        .unwrap();
        std::fs::write(
            repo.join("teleop.json5"),
            r#"{
                peppy_schema: "launcher/v1",
                description: ["A test launcher."],
                components: [
                    { name: "robot",
                      provides: ["arm_inst"],
                      options: {
                          real: { deployments: [
                              { source: { name: "can", tag: "v1" },
                                instances: [{ instance_id: "arm_inst" }] } ] },
                          mujoco: "fragments/mujoco.json5",
                      } },
                ],
                deployments: [{ robot: "real" }],
            }"#,
        )
        .unwrap();
        let index = generate_repository_index(&repo).expect("generates");
        write_repository_index(&repo, &index).expect("writes");

        let drifts = check_repository_index(&repo).expect("checks");
        assert_eq!(drifts, Vec::new(), "every selection should flatten");
    }

    /// The composition checks are author-time refusals, not drift: a
    /// fragment that is missing, an option that does not provide its axis's
    /// interface, or a selection that cannot flatten each fail `--check`
    /// naming the launcher, so the commit that breaks a selection is the
    /// commit whose check fails.
    #[test]
    fn check_refuses_broken_compositions() {
        // A fragment reference to a file that is not there.
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("hub");
        write_composed_launcher_referencing(&repo, "teleop.json5", "fragments/missing.json5");
        let index = generate_repository_index(&repo).expect("generates");
        write_repository_index(&repo, &index).expect("writes");
        let err = check_repository_index(&repo).expect_err("a missing fragment must be refused");
        let IndexError::CompositionFailed(problems) = &err else {
            panic!("expected a composition failure, got: {err}");
        };
        assert!(
            problems[0].contains("teleop.json5") && problems[0].contains("fragments/missing.json5"),
            "the problem should name the launcher and the fragment: {problems:?}"
        );

        // An option that does not provide the axis's interface ids.
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("hub");
        write_composed_launcher_referencing(&repo, "teleop.json5", "fragments/sparse.json5");
        std::fs::create_dir_all(repo.join("fragments")).unwrap();
        std::fs::write(
            repo.join("fragments/sparse.json5"),
            r#"{ peppy_schema: "launcher_fragment/v1", deployments: [] }"#,
        )
        .unwrap();
        let index = generate_repository_index(&repo).expect("generates");
        write_repository_index(&repo, &index).expect("writes");
        let err = check_repository_index(&repo).expect_err("an unmet provides must be refused");
        let IndexError::CompositionFailed(problems) = &err else {
            panic!("expected a composition failure, got: {err}");
        };
        assert!(
            problems[0].contains("arm_inst"),
            "the problem should name the promised id: {problems:?}"
        );

        // A selection that cannot flatten: the sim fragment defines an id
        // the base already deploys, which only the selection that picks it
        // trips over. The real option's selection still flattens, so the
        // failure names the one broken selection rather than the launcher.
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("hub");
        std::fs::create_dir_all(repo.join("fragments")).unwrap();
        std::fs::write(
            repo.join("fragments/dup.json5"),
            r#"{
                peppy_schema: "launcher_fragment/v1",
                deployments: [
                    { source: { name: "sim", tag: "v1" },
                      instances: [
                          { instance_id: "arm_inst" },
                          { instance_id: "viewer_inst" },
                      ] },
                ],
            }"#,
        )
        .unwrap();
        std::fs::write(
            repo.join("teleop.json5"),
            r#"{
                peppy_schema: "launcher/v1",
                description: ["A test launcher."],
                components: [
                    { name: "robot",
                      provides: ["arm_inst"],
                      options: {
                          real: { deployments: [
                              { source: { name: "can", tag: "v1" },
                                instances: [{ instance_id: "arm_inst" }] } ] },
                          sim: "fragments/dup.json5",
                      } },
                ],
                deployments: [
                    { source: { name: "web", tag: "v1" },
                      instances: [{ instance_id: "viewer_inst" }] },
                    { robot: "real" },
                ],
            }"#,
        )
        .unwrap();
        let index = generate_repository_index(&repo).expect("generates");
        write_repository_index(&repo, &index).expect("writes");
        let err =
            check_repository_index(&repo).expect_err("an unflattenable selection must be refused");
        let IndexError::CompositionFailed(problems) = &err else {
            panic!("expected a composition failure, got: {err}");
        };
        assert!(
            problems
                .iter()
                .any(|problem| problem.contains("robot=sim") && problem.contains("viewer_inst")),
            "the problem should name the selection and the id: {problems:?}"
        );
    }

    /// Writes a composed launcher whose `sim` option references `fragment`,
    /// with a base and a `real` option that both define `arm_inst` (the
    /// axis's `provides`), so the fragment's content is the only variable.
    fn write_composed_launcher_referencing(repo: &Path, launcher: &str, fragment: &str) {
        std::fs::create_dir_all(repo).unwrap();
        std::fs::write(
            repo.join(launcher),
            format!(
                r#"{{
                    peppy_schema: "launcher/v1",
                    description: ["A test launcher."],
                    components: [
                        {{ name: "robot",
                          provides: ["arm_inst"],
                          options: {{
                              real: {{ deployments: [
                                  {{ source: {{ name: "can", tag: "v1" }},
                                    instances: [{{ instance_id: "arm_inst" }}] }} ] }},
                              sim: "{fragment}",
                          }} }},
                    ],
                    deployments: [{{ robot: "real" }}],
                }}"#
            ),
        )
        .unwrap();
    }
}
