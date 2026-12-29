//! What a search query names across this machine's caches: every indexed
//! item whose identity matches ([`search_repo_items`]), and who uses each
//! matched identity ([`show_repo_items`]).
//!
//! Every answer comes from the caches `repo refresh` wrote, so a search
//! never reads a manifest or materializes a checkout: it answers for what
//! the last refresh saw, which is also what a launch resolves. Usage hits
//! come from the links recorded on each node entry ([`DeclaredLinks`]);
//! nodes are attributed to repositories, and shadowed, exactly as
//! `repo list` shows them, through [`nodes_by_repository`].

use crate::services::repo::cache::{
    ContractCacheEntry, DeclaredLinks, LauncherCacheEntry, McpExposureCacheEntry, NodeCacheEntry,
    PairingCacheEntry, PairingSlot, RepoCacheEntry, excluded_repositories_hint,
    load_contract_cache, load_node_cache, load_pairing_cache, load_repo_cache, lookup_repo_entry,
    lookup_repo_entry_by_sha256,
};
use crate::services::repo::descriptions::CachedDescriptions;
use crate::services::repo::index::kind_rank;
use crate::services::repo::{
    AttributedNode, ListedRepo, RepoNodes, listed_repositories, nodes_by_repository,
};
use config::node::Cardinality;
use core_node_api::encoding::{RepoItemKind, RepoSourceKind};
use daemon_config::consts::PeppyDirs;
use daemon_config::repository::ManifestFingerprint;
use std::collections::BTreeSet;

/// A parsed `<name-regex>[:<tag-regex>][@<sha256>]` search query.
///
/// Each part is an unanchored [`regex::Regex`], so `camera` finds
/// `rgb_camera` and `^camera$` finds only `camera`. A missing tag part
/// matches every tag, the empty one of untagged kinds included; a digest
/// keeps only the copies carrying exactly those bytes. A query that also
/// matches the descriptions ([`SearchQuery::with_descriptions`]) finds a
/// document whose name does not match when its name pattern, with no regard
/// to case, matches one of its descriptions.
#[derive(Debug, Clone)]
pub struct SearchQuery {
    raw: String,
    name: regex::Regex,
    tag: Option<regex::Regex>,
    digest: Option<ManifestFingerprint>,
    /// The name pattern with no regard to case, when the query also
    /// matches the descriptions.
    text: Option<regex::Regex>,
}

impl SearchQuery {
    /// Parses `raw`: the digest is split off at the last `@` and must be a
    /// sha256 fingerprint, the name and tag parts are split at the one
    /// allowed `:`, and each part must be a non-empty, valid regular
    /// expression. A query that does not fit the grammar is refused with
    /// the rule it broke. An item name never contains `:` or `@`, so the
    /// splits never cut a name a pattern must match. A pattern cannot
    /// itself contain `:`: a non-capturing group such as `(?:a|b)` is split
    /// at its `:` and refused.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(
                "the search query is empty; write `<name-regex>[:<tag-regex>][@<sha256>]`"
                    .to_owned(),
            );
        }
        let (patterns, digest) = match raw.rsplit_once('@') {
            Some((patterns, suffix)) => {
                let digest = ManifestFingerprint::parse(suffix)
                    .map_err(|e| format!("search digest `{suffix}`: {e}"))?;
                (patterns, Some(digest))
            }
            None => (raw, None),
        };
        let (name, tag) = match patterns.split_once(':') {
            Some((name, tag)) => (name, Some(tag)),
            None => (patterns, None),
        };
        if let Some(tag) = tag
            && tag.contains(':')
        {
            return Err(format!("search query `{raw}` must contain at most one `:`"));
        }
        if name.is_empty() {
            return Err(format!(
                "search query `{raw}` has an empty name pattern; write `.*` to match every name"
            ));
        }
        if let Some(tag) = tag
            && tag.is_empty()
        {
            return Err(format!(
                "search query `{raw}` has an empty tag pattern; drop the `:` to match every tag"
            ));
        }
        Ok(Self {
            raw: raw.to_owned(),
            name: compile_pattern(name, Case::Matched)?,
            tag: tag
                .map(|tag| compile_pattern(tag, Case::Matched))
                .transpose()?,
            digest,
            text: None,
        })
    }

    /// The same query, whose name pattern also matches the descriptions of
    /// each contract, pairing, node and launcher, with no regard to case:
    /// the paragraphs of the document, and for a contract or a pairing the
    /// description of each member or topic and of each field. A document
    /// found by its name still ranks ahead of one found by a description.
    ///
    /// Refused as [`Self::parse`] refuses an invalid pattern when the name
    /// pattern does not compile with no regard to case: the folded cases
    /// can make a pattern that compiled grow past the size limit of a
    /// regular expression.
    pub fn with_descriptions(mut self) -> Result<Self, String> {
        self.text = Some(compile_pattern(self.name.as_str(), Case::Ignored)?);
        Ok(self)
    }

    /// Whether the query also matches the descriptions.
    pub fn matches_descriptions(&self) -> bool {
        self.text.is_some()
    }

    /// The query as typed (trimmed), for echoing back in output.
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// The name part as typed, for machine-readable output.
    pub fn name_pattern(&self) -> &str {
        self.name.as_str()
    }

    /// The tag part as typed, when the query has one.
    pub fn tag_pattern(&self) -> Option<&str> {
        self.tag.as_ref().map(regex::Regex::as_str)
    }

    /// The digest, when the query pins one.
    pub fn digest(&self) -> Option<&ManifestFingerprint> {
        self.digest.as_ref()
    }

    /// Whether the patterns match `(name, tag)`. The digest is a filter on
    /// copies, not identities, so it plays no part here.
    fn matches(&self, name: &str, tag: &str) -> bool {
        self.name.is_match(name) && self.matches_tag(tag)
    }

    fn matches_tag(&self, tag: &str) -> bool {
        self.tag
            .as_ref()
            .is_none_or(|pattern| pattern.is_match(tag))
    }

    /// Whether the query matches the descriptions and finds `descriptions`,
    /// the descriptions of a copy tagged `tag`, by one of its texts.
    fn describes(&self, tag: &str, descriptions: Option<&CachedDescriptions>) -> bool {
        let Some(text) = &self.text else {
            return false;
        };
        self.matches_tag(tag)
            && descriptions.is_some_and(|found| found.texts().any(|line| text.is_match(line)))
    }

    /// Whether the name pattern matches the whole name: such a hit ranks
    /// ahead of one the pattern merely brushes. The leftmost match must
    /// cover the name from start to end, so the pattern itself needs no
    /// second, anchored compilation.
    fn names_outright(&self, name: &str) -> bool {
        self.name
            .find(name)
            .is_some_and(|hit| hit.start() == 0 && hit.end() == name.len())
    }
}

/// Whether a pattern of a query matches the case of the text.
#[derive(Debug, Clone, Copy)]
enum Case {
    Matched,
    Ignored,
}

/// Compiles one query part into its unanchored matcher.
fn compile_pattern(part: &str, case: Case) -> Result<regex::Regex, String> {
    regex::RegexBuilder::new(part)
        .case_insensitive(matches!(case, Case::Ignored))
        .build()
        .map_err(|e| format!("search pattern `{part}` is not a valid regular expression: {e}"))
}

/// The node a hit belongs to, as `repo list` would show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedNode {
    pub node_name: String,
    pub node_tag: String,
    pub repo_id: u32,
    pub repo_label: String,
    pub source_type: RepoSourceKind,
    pub path: String,
    /// The label of the lower-id repository that provides the same
    /// `name:tag`: a launch resolves to that node, which may not make this
    /// claim at all.
    pub shadowed_by: Option<String>,
}

/// What a claim's `sha256` pin does at sync time, decided from the cache
/// alone by the rule `resolve_cached_doc_entry` applies: no pin resolves to
/// the published document, a pin resolves to the cached copy carrying
/// exactly that fingerprint or fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinStatus {
    /// No pin: the claim resolves to the published document.
    Unpinned,
    /// The pin equals the published document's fingerprint.
    Current,
    /// The pin names another cached copy of the identity; a sync resolves
    /// through that copy rather than the published one.
    Resolvable {
        repo_id: u32,
        repo_label: String,
        path: String,
    },
    /// No cached copy carries the pin; a sync refuses it.
    Unresolvable,
    /// The pin is not a fingerprint; a sync refuses it by name.
    Unusable { reason: String },
}

/// A `manifest.implements` claim on the searched identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Implementer {
    pub node: IndexedNode,
    pub link_id: String,
    pub cardinality: Cardinality,
    pub sha256: Option<String>,
    pub pin: PinStatus,
}

/// A `depends_on.contracts` slot on the searched identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Consumer {
    pub node: IndexedNode,
    pub link_id: String,
    pub cardinality: Cardinality,
    pub sha256: Option<String>,
    pub pin: PinStatus,
}

/// A `depends_on.pairings` slot on the searched identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Participant {
    pub node: IndexedNode,
    pub role: String,
    pub link_id: String,
    pub cardinality: Cardinality,
    pub sha256: Option<String>,
    pub pin: PinStatus,
}

/// A `depends_on.pairing_observers` slot on the searched identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observer {
    pub node: IndexedNode,
    pub role: String,
    pub link_id: String,
    pub cardinality: Cardinality,
    pub sha256: Option<String>,
    pub pin: PinStatus,
}

/// One `depends_on.pairings` slot the searched node declares, with the
/// slots that could fill it: a pairing has two roles, so a peer is any
/// indexed node declaring the same pairing in the role this slot does not
/// play.
///
/// Reported for node identities only, and only for participant slots. An
/// observer watches a pair two other nodes form, so its slot is filled by
/// that pair rather than by a complementary role, and a contract slot's
/// candidates are the contract's implementers, one `repo show` away.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotPeers {
    /// The slot, as a launcher's `links:` names it.
    pub link_id: String,
    pub pairing_name: String,
    pub pairing_tag: String,
    /// The role the searched node plays; a peer plays the other one.
    pub role: String,
    /// How many pairs the slot holds; a floor of zero makes an empty
    /// `peers` survivable.
    pub cardinality: Cardinality,
    /// The complementary slots, ordered as every other section is.
    pub peers: Vec<Participant>,
}

/// The document a reference resolves to: the lowest-id repository's copy,
/// or, for a digest query, the copy carrying that digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedDoc {
    pub repo_id: u32,
    /// The repository's label, or "no configured repository" for a cached
    /// copy whose repository is no longer listed.
    pub repo_label: String,
    pub path: String,
    pub sha256: ManifestFingerprint,
}

/// One identity the query matches, with the copy the answer points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedItem {
    pub kind: RepoItemKind,
    pub name: String,
    /// Empty for untagged kinds (launchers).
    pub tag: String,
    /// The name pattern matches the name. `false` for a document that a
    /// query found by one of its descriptions alone.
    pub by_name: bool,
    /// The name pattern matches the whole name, not just a part of it.
    pub exact: bool,
    pub published: PublishedDoc,
    /// The descriptions of the copy the answer points at. `None` for an MCP
    /// exposure, the one kind with no description.
    pub descriptions: Option<CachedDescriptions>,
}

/// Everything a search says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOutcome {
    /// Every identity the query matches, ranked: hits by name first, among
    /// them names the pattern spells out first, then by name, tag and kind.
    pub matches: Vec<MatchedItem>,
    /// `excluded_repositories_hint`, so an empty result can say that an
    /// excluded repository may have provided the item without the caller
    /// knowing the cache layout. Empty when nothing is excluded.
    pub excluded_hint: String,
}

/// Everything a show says: the same matches a search finds, plus one
/// usage report per matched identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShowOutcome {
    /// Every identity the query matches, in the search's rank order.
    pub matches: Vec<MatchedItem>,
    /// One report per matched identity in match order. An identity
    /// published as both a contract and a pairing has two entries in
    /// `matches` and one report covering both.
    pub reports: Vec<SearchReport>,
    /// `excluded_repositories_hint`, as on [`SearchOutcome`].
    pub excluded_hint: String,
}

/// Who uses one identity: the nodes that implement, consume, participate
/// in, or observe it, read from the links `repo refresh` recorded. When the
/// identity is a node, also what its own pairing slots can pair with, which
/// is the same cache read in the other direction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchReport {
    pub name: String,
    pub tag: String,
    pub implementers: Vec<Implementer>,
    pub consumers: Vec<Consumer>,
    pub participants: Vec<Participant>,
    pub observers: Vec<Observer>,
    /// The searched node's own `depends_on.pairings` slots in manifest
    /// order, each with the peers that could fill it. Empty for every
    /// other kind, and for a node that declares no pairing slot.
    pub pairing_slots: Vec<SlotPeers>,
}

/// Searches this machine's caches for every indexed item the query
/// matches, across all five kinds.
///
/// An unreadable cache is an error. An identity one repository publishes
/// twice keeps its row, pointing at that repository's first copy in path
/// order, so the other matches still answer; only a report on it refuses
/// ([`show_repo_items`]), since it has no answer a launch would accept.
pub fn search_repo_items(
    peppy_dirs: &PeppyDirs,
    query: &SearchQuery,
) -> Result<SearchOutcome, String> {
    let found = matched_caches(peppy_dirs, query)?;
    Ok(SearchOutcome {
        matches: found.matches,
        excluded_hint: excluded_repositories_hint(peppy_dirs),
    })
}

/// Reports who uses every identity the query matches, one report per
/// identity in match order, with each claim's pin checked against the
/// cached documents, the way `apt show` prints a package's record.
///
/// An unreadable cache is an error, and so is a matched identity one
/// repository publishes twice: its report has no answer a launch would
/// accept. A query nothing matches is an empty outcome; the caller
/// decides what an empty show means.
pub fn show_repo_items(peppy_dirs: &PeppyDirs, query: &SearchQuery) -> Result<ShowOutcome, String> {
    let found = matched_caches(peppy_dirs, query)?;
    let mut reports = Vec::new();
    let mut reported = BTreeSet::new();
    for item in &found.matches {
        if !reported.insert((item.name.clone(), item.tag.clone())) {
            continue;
        }
        if let Some(contest) = found
            .contests
            .iter()
            .find(|contest| contest.name == item.name && contest.tag == item.tag)
        {
            return Err(contest.error.clone());
        }
        reports.push(usage_report(
            &found.nodes,
            &found.contracts,
            &found.pairings,
            &found.repos,
            &item.name,
            &item.tag,
        )?);
    }
    Ok(ShowOutcome {
        matches: found.matches,
        reports,
        excluded_hint: excluded_repositories_hint(peppy_dirs),
    })
}

/// What one pass over the five caches finds: the ranked matches, the
/// contested identities among them, and the caches a usage report reads.
struct MatchedCaches {
    nodes: Vec<NodeCacheEntry>,
    contracts: Vec<ContractCacheEntry>,
    pairings: Vec<PairingCacheEntry>,
    repos: Vec<ListedRepo>,
    matches: Vec<MatchedItem>,
    contests: Vec<ContestedIdentity>,
}

fn matched_caches(peppy_dirs: &PeppyDirs, query: &SearchQuery) -> Result<MatchedCaches, String> {
    let nodes = load_node_cache(peppy_dirs).map_err(|e| e.to_string())?;
    let launchers: Vec<LauncherCacheEntry> =
        load_repo_cache(peppy_dirs).map_err(|e| e.to_string())?;
    let contracts = load_contract_cache(peppy_dirs).map_err(|e| e.to_string())?;
    let pairings = load_pairing_cache(peppy_dirs).map_err(|e| e.to_string())?;
    let exposures: Vec<McpExposureCacheEntry> =
        load_repo_cache(peppy_dirs).map_err(|e| e.to_string())?;
    let repos = listed_repositories(peppy_dirs).map_err(|e| e.to_string())?;

    let mut contests = Vec::new();
    let mut matches = matched_identities(&nodes, &repos, query, &mut contests);
    matches.extend(matched_identities(&launchers, &repos, query, &mut contests));
    matches.extend(matched_identities(&contracts, &repos, query, &mut contests));
    matches.extend(matched_identities(&pairings, &repos, query, &mut contests));
    matches.extend(matched_identities(&exposures, &repos, query, &mut contests));
    matches.sort_by(|a, b| match_order(a).cmp(&match_order(b)));

    Ok(MatchedCaches {
        nodes,
        contracts,
        pairings,
        repos,
        matches,
        contests,
    })
}

/// An identity its winning repository publishes twice: a search lists it,
/// a show refuses it.
struct ContestedIdentity {
    name: String,
    tag: String,
    error: String,
}

/// Every distinct identity in `entries` the query matches, each with the
/// copy the answer points at: the one a plain reference resolves to, or,
/// for a digest query, the highest-priority copy carrying that digest.
/// An identity none of whose copies carries the digest is not a match.
/// An identity its winning repository publishes twice is listed by that
/// repository's first copy in path order and recorded in `contests`, so
/// the caller decides whether the contest matters.
///
/// A query that matches the descriptions also finds an identity whose name
/// it does not match, by the descriptions of the copy the answer points at.
fn matched_identities<E: RepoCacheEntry>(
    entries: &[E],
    repos: &[ListedRepo],
    query: &SearchQuery,
    contests: &mut Vec<ContestedIdentity>,
) -> Vec<MatchedItem> {
    let identities: BTreeSet<(&str, &str)> = entries
        .iter()
        .filter(|e| query.matches(e.name(), e.tag()) || query.describes(e.tag(), e.descriptions()))
        .map(|e| (e.name(), e.tag()))
        .collect();

    let mut matches = Vec::new();
    for (name, tag) in identities {
        let copy = match query.digest() {
            None => Some(referenced_copy(entries, name, tag, contests)),
            Some(digest) => copy_carrying(entries, name, tag, digest),
        };
        let Some(copy) = copy else {
            continue;
        };
        let by_name = query.matches(name, tag);
        if !by_name && !query.describes(tag, copy.descriptions()) {
            continue;
        }
        matches.push(MatchedItem {
            kind: E::ITEM_KIND,
            name: name.to_owned(),
            tag: tag.to_owned(),
            by_name,
            exact: query.names_outright(name),
            published: published_copy(copy, repos),
            descriptions: copy.descriptions().cloned(),
        });
    }
    matches
}

/// The copy a plain reference to `name:tag` resolves to. When the winning
/// repository publishes the identity twice, the contest is recorded in
/// `contests` and that repository's first copy in path order stands in.
fn referenced_copy<'a, E: RepoCacheEntry>(
    entries: &'a [E],
    name: &str,
    tag: &str,
    contests: &mut Vec<ContestedIdentity>,
) -> &'a E {
    let error = match lookup_repo_entry(entries, name, tag) {
        Ok(copy) => return copy.expect("the identity came from these entries"),
        Err(ambiguity) => ambiguity.to_string(),
    };
    contests.push(ContestedIdentity {
        name: name.to_owned(),
        tag: tag.to_owned(),
        error,
    });
    entries
        .iter()
        .filter(|e| e.name() == name && e.tag() == tag)
        .min_by_key(|e| (e.repo_id(), e.origin().path_str().into_owned()))
        .expect("the identity came from these entries")
}

/// The highest-priority copy of `name:tag` that carries `digest`, or `None`
/// when no copy does.
fn copy_carrying<'a, E: RepoCacheEntry>(
    entries: &'a [E],
    name: &str,
    tag: &str,
    digest: &ManifestFingerprint,
) -> Option<&'a E> {
    entries
        .iter()
        .filter(|e| e.name() == name && e.tag() == tag && e.sha256() == digest)
        .min_by_key(|e| e.repo_id())
}

/// The order matches are listed in: a hit by name ranks ahead of a hit by
/// a description, a name the pattern spells out ahead of one it brushes,
/// then name, tag and kind.
fn match_order(item: &MatchedItem) -> (bool, bool, &str, &str, u8) {
    (
        !item.by_name,
        !item.exact,
        &item.name,
        &item.tag,
        kind_rank(item.kind),
    )
}

/// Who uses `name:tag`: the nodes whose cached links implement, consume,
/// participate in, or observe it, with each claim's pin checked, and, when
/// `name:tag` is itself a node, what each of its pairing slots can pair
/// with. Each section is ordered by repository id, then node name, tag and
/// slot.
fn usage_report(
    nodes: &[NodeCacheEntry],
    contracts: &[ContractCacheEntry],
    pairings: &[PairingCacheEntry],
    repos: &[ListedRepo],
    name: &str,
    tag: &str,
) -> Result<SearchReport, String> {
    let contract = published_doc(contracts, repos, name, tag)?;
    let pairing = published_doc(pairings, repos, name, tag)?;

    let contract_pin =
        |sha256: Option<&str>| pin_status(contracts, contract.as_ref(), repos, name, tag, sha256);
    let pairing_pin =
        |sha256: Option<&str>| pin_status(pairings, pairing.as_ref(), repos, name, tag, sha256);
    let about = |claim_name: &config::runtime::Name, claim_tag: &str| {
        claim_name.as_str() == name && claim_tag == tag
    };

    // The pairing slots `name:tag` declares when it is a node, read from
    // the copy a launch resolves to, so the peers reported are the peers
    // that node asks for. Empty for every other kind.
    let own_slots: Vec<PairingSlot> = lookup_repo_entry(nodes, name, tag)
        .map_err(|ambiguity| ambiguity.to_string())?
        .map_or_default(|entry| entry.links.pairings.clone());
    // Each slot's pairing resolves to its own document, so a peer's pin is
    // checked against the pairing it claims, not against `name:tag`.
    let slot_docs: Vec<Option<PublishedDoc>> = own_slots
        .iter()
        .map(|slot| published_doc(pairings, repos, slot.name.as_str(), &slot.tag))
        .collect::<Result<_, _>>()?;
    let slot_pin = |index: usize, slot: &PairingSlot, sha256: Option<&str>| {
        pin_status(
            pairings,
            slot_docs[index].as_ref(),
            repos,
            slot.name.as_str(),
            &slot.tag,
            sha256,
        )
    };

    let mut implementers = Vec::new();
    let mut consumers = Vec::new();
    let mut participants = Vec::new();
    let mut observers = Vec::new();
    let mut slot_peers: Vec<Vec<Participant>> = vec![Vec::new(); own_slots.len()];
    for RepoNodes { repo, nodes } in nodes_by_repository(repos, nodes) {
        for node in &nodes {
            let DeclaredLinks {
                implements,
                contracts,
                pairings,
                pairing_observers,
            } = &node.entry.links;
            for claim in implements.iter().filter(|c| about(&c.name, &c.tag)) {
                implementers.push(Implementer {
                    node: indexed(repo, node),
                    link_id: claim.link_id.clone(),
                    cardinality: claim.cardinality,
                    sha256: claim.sha256.clone(),
                    pin: contract_pin(claim.sha256.as_deref()),
                });
            }
            for slot in contracts.iter().filter(|s| about(&s.name, &s.tag)) {
                consumers.push(Consumer {
                    node: indexed(repo, node),
                    link_id: slot.link_id.clone(),
                    cardinality: slot.cardinality,
                    sha256: slot.sha256.clone(),
                    pin: contract_pin(slot.sha256.as_deref()),
                });
            }
            for slot in pairings.iter().filter(|s| about(&s.name, &s.tag)) {
                participants.push(Participant {
                    node: indexed(repo, node),
                    role: slot.role.clone(),
                    link_id: slot.link_id.clone(),
                    cardinality: slot.cardinality,
                    sha256: slot.sha256.clone(),
                    pin: pairing_pin(slot.sha256.as_deref()),
                });
            }
            for slot in pairing_observers.iter().filter(|s| about(&s.name, &s.tag)) {
                observers.push(Observer {
                    node: indexed(repo, node),
                    role: slot.role.clone(),
                    link_id: slot.link_id.clone(),
                    cardinality: slot.cardinality,
                    sha256: slot.sha256.clone(),
                    pin: pairing_pin(slot.sha256.as_deref()),
                });
            }
            // The other direction: this node's pairing slots against the
            // searched node's, one peer per slot of the same pairing in
            // the role the searched slot leaves to the other end. What
            // the role test leaves out is every slot playing the searched
            // slot's own role, the searched slot included; a node
            // declaring both roles pairs two of its own instances, so it
            // is a peer of itself here.
            for (index, own) in own_slots.iter().enumerate() {
                let complementary = pairings.iter().filter(|slot| {
                    slot.name.as_str() == own.name.as_str()
                        && slot.tag == own.tag
                        && slot.role != own.role
                });
                for slot in complementary {
                    slot_peers[index].push(Participant {
                        node: indexed(repo, node),
                        role: slot.role.clone(),
                        link_id: slot.link_id.clone(),
                        cardinality: slot.cardinality,
                        sha256: slot.sha256.clone(),
                        pin: slot_pin(index, own, slot.sha256.as_deref()),
                    });
                }
            }
        }
    }
    implementers.sort_by_key(|hit| hit_order(&hit.node, &hit.link_id));
    consumers.sort_by_key(|hit| hit_order(&hit.node, &hit.link_id));
    participants.sort_by_key(|hit| hit_order(&hit.node, &hit.link_id));
    observers.sort_by_key(|hit| hit_order(&hit.node, &hit.link_id));

    let pairing_slots = own_slots
        .into_iter()
        .zip(slot_peers)
        .map(|(slot, mut peers)| {
            peers.sort_by_key(|hit| hit_order(&hit.node, &hit.link_id));
            SlotPeers {
                link_id: slot.link_id,
                pairing_name: slot.name.as_str().to_owned(),
                pairing_tag: slot.tag,
                role: slot.role,
                cardinality: slot.cardinality,
                peers,
            }
        })
        .collect();

    Ok(SearchReport {
        name: name.to_owned(),
        tag: tag.to_owned(),
        implementers,
        consumers,
        participants,
        observers,
        pairing_slots,
    })
}

/// The order hits are reported in: repository priority first, then the
/// node, then the slot, so the output reads top-down as a launch resolves.
fn hit_order(node: &IndexedNode, link_id: &str) -> (u32, String, String, String) {
    (
        node.repo_id,
        node.node_name.clone(),
        node.node_tag.clone(),
        link_id.to_owned(),
    )
}

fn indexed(repo: &ListedRepo, node: &AttributedNode<'_>) -> IndexedNode {
    let entry: &NodeCacheEntry = node.entry;
    IndexedNode {
        node_name: entry.node_name.to_string(),
        node_tag: entry.node_tag.to_string(),
        repo_id: repo.id,
        repo_label: repo.label.clone(),
        source_type: entry.origin.kind(),
        path: entry.origin.path_str().into_owned(),
        shadowed_by: node.shadowed_by.map(|winner| winner.label.clone()),
    }
}

/// The label of the listed repository `repo_id`, or a phrase saying there
/// is none: a cached entry can outlive its repository's configuration.
fn label_of(repos: &[ListedRepo], repo_id: u32) -> String {
    repos.iter().find(|repo| repo.id == repo_id).map_or_else(
        || "no configured repository".to_owned(),
        |repo| repo.label.clone(),
    )
}

/// The document `name:tag` resolves to through `entries`, by the priority
/// rule a sync applies. An identity the winning repository claims twice is
/// an error, as it is for a sync.
fn published_doc<E: RepoCacheEntry>(
    entries: &[E],
    repos: &[ListedRepo],
    name: &str,
    tag: &str,
) -> Result<Option<PublishedDoc>, String> {
    let winner =
        lookup_repo_entry(entries, name, tag).map_err(|ambiguity| ambiguity.to_string())?;
    Ok(winner.map(|entry| published_copy(entry, repos)))
}

/// `entry` as the document an answer points at.
fn published_copy<E: RepoCacheEntry>(entry: &E, repos: &[ListedRepo]) -> PublishedDoc {
    PublishedDoc {
        repo_id: entry.repo_id(),
        repo_label: label_of(repos, entry.repo_id()),
        path: entry.origin().path_str().into_owned(),
        sha256: entry.sha256().clone(),
    }
}

/// What `sha256` does for a claim on `name:tag` at sync time, given the
/// cache of that kind and the document a plain reference resolves to.
fn pin_status<E: RepoCacheEntry>(
    entries: &[E],
    published: Option<&PublishedDoc>,
    repos: &[ListedRepo],
    name: &str,
    tag: &str,
    sha256: Option<&str>,
) -> PinStatus {
    let Some(raw) = sha256 else {
        return PinStatus::Unpinned;
    };
    let pin = match ManifestFingerprint::parse(raw) {
        Ok(pin) => pin,
        Err(e) => {
            return PinStatus::Unusable {
                reason: e.to_string(),
            };
        }
    };
    if published.is_some_and(|doc| doc.sha256 == pin) {
        return PinStatus::Current;
    }
    match lookup_repo_entry_by_sha256(entries, name, tag, &pin) {
        Some(entry) => PinStatus::Resolvable {
            repo_id: entry.repo_id(),
            repo_label: label_of(repos, entry.repo_id()),
            path: entry.origin().path_str().into_owned(),
        },
        None => PinStatus::Unresolvable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::repo::cache::test_support::{
        consumes, contract_entry, descriptions, fingerprint, fs_repos, implements, launcher_entry,
        mcp_exposure_entry, node_entry, observes, pairing_entry, participates, with_links,
        write_excluded_repos, write_repos,
    };
    use crate::services::repo::cache::{EntryOrigin, write_repo_cache};
    use std::path::{Path, PathBuf};

    /// A Peppy home whose root is canonical, so an entry under a
    /// repository directory is attributed to it on every platform.
    struct Home {
        _tmp: tempfile::TempDir,
        dirs: PeppyDirs,
        root: PathBuf,
    }

    impl Home {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(tmp.path()).unwrap();
            let dirs = PeppyDirs::new(&root);
            std::fs::create_dir_all(dirs.conf_dir()).unwrap();
            Self {
                _tmp: tmp,
                dirs,
                root,
            }
        }

        /// A repository directory under the home, created so its
        /// configured path canonicalizes to itself.
        fn repo(&self, name: &str) -> PathBuf {
            let dir = self.root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        fn configure(&self, repos: &[(u64, &Path)]) {
            write_repos(&self.dirs, &fs_repos(repos));
        }

        fn exclude(&self, path: &Path) {
            write_excluded_repos(&self.dirs, &fs_repos(&[(1, path)]));
        }

        /// Writes the cache of `E`'s kind; the entries name the kind.
        fn cache<E: RepoCacheEntry>(&self, entries: &[E]) {
            write_repo_cache(&self.dirs, entries).unwrap();
        }
    }

    fn search(home: &Home, raw: &str) -> Result<SearchOutcome, String> {
        search_repo_items(&home.dirs, &SearchQuery::parse(raw).expect("a valid query"))
    }

    fn show(home: &Home, raw: &str) -> Result<ShowOutcome, String> {
        show_repo_items(&home.dirs, &SearchQuery::parse(raw).expect("a valid query"))
    }

    fn fs(path: PathBuf) -> EntryOrigin {
        EntryOrigin::Fs { path }
    }

    fn search_text(home: &Home, raw: &str) -> Result<SearchOutcome, String> {
        let query = SearchQuery::parse(raw)
            .expect("a valid query")
            .with_descriptions()
            .expect("a valid pattern with no regard to case");
        search_repo_items(&home.dirs, &query)
    }

    /// The identities of `outcome`, each with whether its name matched.
    fn found(outcome: &SearchOutcome) -> Vec<(RepoItemKind, &str, bool)> {
        outcome
            .matches
            .iter()
            .map(|item| (item.kind, item.name.as_str(), item.by_name))
            .collect()
    }

    /// A hub whose documents speak of grippers in each of the places a
    /// description sits: a contract named after one, a member of another
    /// contract, a field of a pairing topic, a node, and an exposure named
    /// after one, which a description search finds by its name alone.
    fn gripper_hub(home: &Home) {
        let hub = home.repo("hub");
        home.configure(&[(1, &hub)]);
        let contract = |text: &str| {
            CachedDescriptions::of_contract(
                &peppy_codec::contract::PeppyContractParser::from_content(text).unwrap(),
            )
        };
        let mut gripper_state = contract_entry("gripper_state", "v1", fs(hub.join("a.json5")));
        gripper_state.descriptions = descriptions("state of a hand");
        let mut limb_motion = contract_entry("limb_motion", "v1", fs(hub.join("b.json5")));
        limb_motion.descriptions = contract(
            r#"{ peppy_schema: "contract/v1",
                 manifest: { name: "limb_motion", tag: "v1", description: ["Arm motion."] },
                 interfaces: { services: [{ name: "move_gripper", description: "Open or close the Gripper." }] } }"#,
        );
        let mut arm_link = pairing_entry("arm_link", "v1", fs(hub.join("c.json5")));
        arm_link.descriptions = CachedDescriptions::of_pairing(
            &daemon_config::pairing::PeppyPairingParser::from_content(
                r#"{ peppy_schema: "pairing/v1",
                     manifest: { name: "arm_link", tag: "v1", description: ["A leader and a follower."] },
                     roles: ["leader", "follower"],
                     topics: [{ emitted_by: "leader", name: "setpoints", description: "The setpoints.",
                       message_format: { opening: { $type: "f64", $description: "The opening of the gripper." } } }] }"#,
            )
            .unwrap(),
        );
        let mut brain = node_entry("vla_brain", "v1", fs(hub.join("brain/peppy.json5")));
        brain.descriptions = descriptions("brain that runs its models on the GPU of the robot");
        home.cache(&[gripper_state, limb_motion]);
        home.cache(&[arm_link]);
        home.cache(&[brain]);
        home.cache(&[mcp_exposure_entry(
            "gripper_tools",
            "v1",
            fs(hub.join("d.json5")),
        )]);
        home.cache(&[launcher_entry("demo", fs(hub.join("demo.json5")))]);
    }

    /// A description search finds a document by a word of its own
    /// description, of a member or of a field, with no regard to case,
    /// after every hit by name; a name search finds the hits by name only.
    #[test]
    fn a_description_search_finds_documents_by_their_texts_after_the_hits_by_name() {
        let home = Home::new();
        gripper_hub(&home);

        let by_name = search(&home, "gripper").unwrap();
        assert_eq!(
            found(&by_name),
            [
                (RepoItemKind::Contract, "gripper_state", true),
                (RepoItemKind::McpExposure, "gripper_tools", true),
            ]
        );

        let by_text = search_text(&home, "gripper").unwrap();
        assert_eq!(
            found(&by_text),
            [
                (RepoItemKind::Contract, "gripper_state", true),
                (RepoItemKind::McpExposure, "gripper_tools", true),
                (RepoItemKind::Pairing, "arm_link", false),
                (RepoItemKind::Contract, "limb_motion", false),
            ]
        );
        assert_eq!(
            found(&search_text(&home, "GPU").unwrap()),
            [(RepoItemKind::Node, "vla_brain", false)]
        );
    }

    /// The tag part of a description search still filters, and a match
    /// carries the descriptions of the copy it points at.
    #[test]
    fn a_description_search_keeps_the_tag_filter_and_gives_the_descriptions() {
        let home = Home::new();
        gripper_hub(&home);

        assert!(search_text(&home, "gripper:v2").unwrap().matches.is_empty());
        let outcome = search_text(&home, "follower").unwrap();
        let [item] = outcome.matches.as_slice() else {
            panic!("one match: {:?}", found(&outcome));
        };
        let descriptions = item
            .descriptions
            .as_ref()
            .expect("a pairing has descriptions");
        assert_eq!(descriptions.summary().as_str(), "A leader and a follower.");
        assert_eq!(descriptions.members[0].name, "setpoints");
        let exposure = search(&home, "gripper_tools").unwrap();
        assert_eq!(exposure.matches[0].descriptions, None);
    }

    fn label(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    fn only_implements(
        entry: NodeCacheEntry,
        claim: crate::services::repo::cache::ImplementsClaim,
    ) -> NodeCacheEntry {
        with_links(
            entry,
            DeclaredLinks {
                implements: vec![claim],
                ..DeclaredLinks::default()
            },
        )
    }

    #[test]
    fn parse_accepts_a_bare_name_pattern() {
        let query = SearchQuery::parse(" openarm ").expect("parses");
        assert_eq!(query.raw(), "openarm");
        assert_eq!(query.name_pattern(), "openarm");
        assert_eq!(query.tag_pattern(), None);
        assert_eq!(query.digest(), None);
    }

    #[test]
    fn parse_splits_name_tag_and_digest() {
        let digest = "A".repeat(64);
        let query = SearchQuery::parse(&format!("openarm_v2:v1@{digest}")).expect("parses");
        assert_eq!(query.name_pattern(), "openarm_v2");
        assert_eq!(query.tag_pattern(), Some("v1"));
        assert_eq!(
            query.digest().map(|d| d.as_str().to_owned()),
            Some("a".repeat(64)),
            "the digest is normalized to lowercase"
        );
    }

    #[test]
    fn parse_refuses_a_digest_that_is_not_a_fingerprint() {
        let err = SearchQuery::parse("cam@abc").expect_err("refuses");
        assert!(err.contains("search digest `abc`"), "got: {err}");
        assert!(err.contains("64 hexadecimal"), "got: {err}");
        let err = SearchQuery::parse("cam@").expect_err("refuses");
        assert!(err.contains("empty"), "got: {err}");
    }

    #[test]
    fn parse_refuses_an_empty_part() {
        let err = SearchQuery::parse("  ").expect_err("refuses");
        assert!(err.contains("search query is empty"), "got: {err}");
        let err = SearchQuery::parse("cam:").expect_err("refuses");
        assert!(err.contains("empty tag pattern"), "got: {err}");
        let err = SearchQuery::parse(":v1").expect_err("refuses");
        assert!(err.contains("empty name pattern"), "got: {err}");
    }

    #[test]
    fn parse_refuses_a_second_colon() {
        let err = SearchQuery::parse("a:b:c").expect_err("refuses");
        assert!(err.contains("at most one `:`"), "got: {err}");
    }

    #[test]
    fn parse_refuses_an_invalid_regex() {
        let err = SearchQuery::parse("cam[").expect_err("refuses");
        assert!(err.contains("`cam[`"), "got: {err}");
        assert!(err.contains("not a valid regular expression"), "got: {err}");
    }

    /// A pattern that compiles as typed but grows past the size limit once
    /// its cases fold (`k` also matches `K` and the Kelvin sign) is refused
    /// for the descriptions as an invalid pattern is.
    #[test]
    fn a_pattern_too_large_with_no_regard_to_case_is_refused() {
        let query = SearchQuery::parse("k{50000}").expect("compiles as typed");
        let err = query.with_descriptions().expect_err("refuses");
        assert!(err.contains("`k{50000}`"), "got: {err}");
        assert!(err.contains("not a valid regular expression"), "got: {err}");
    }

    /// Matching is unanchored, as `apt search` matches; ranking a hit as
    /// exact takes the whole name, and `^…$` makes exactness explicit.
    #[test]
    fn matching_is_unanchored_and_exactness_needs_the_whole_name() {
        let query = SearchQuery::parse("cam").expect("parses");
        assert!(query.matches("uvc_camera", "v1"));
        assert!(!query.names_outright("uvc_camera"));
        assert!(query.names_outright("cam"));

        let anchored = SearchQuery::parse("^cam$").expect("parses");
        assert!(anchored.matches("cam", "v1"));
        assert!(!anchored.matches("uvc_camera", "v1"));
    }

    /// A verbose-mode pattern whose comment runs to the end of the query
    /// is a valid query, and exactness still takes the whole name.
    #[test]
    fn a_verbose_pattern_with_a_trailing_comment_is_accepted() {
        let query = SearchQuery::parse("(?x)cam # the short name").expect("parses");
        assert!(query.matches("cam", "v1"));
        assert!(query.names_outright("cam"));
        assert!(!query.names_outright("uvc_camera"));
    }

    /// One identity, every kind of link on it, published as both a
    /// contract and a pairing: both documents are matches, one report
    /// covers them, and each hit lands in its section with the slot facts
    /// the manifest declared.
    #[test]
    fn every_link_kind_on_one_identity_is_reported() {
        let home = Home::new();
        let hub = home.repo("hub");
        home.configure(&[(1, &hub)]);
        let contract = contract_entry("rgb_camera", "v1", fs(hub.join("contracts/rgb.json5")));
        let contract_sha = contract.sha256.as_str().to_owned();
        home.cache(&[contract]);
        let pairing = pairing_entry("rgb_camera", "v1", fs(hub.join("pairings/rgb.json5")));
        let pairing_sha = pairing.sha256.as_str().to_owned();
        home.cache(&[pairing]);
        home.cache(&[
            only_implements(
                node_entry("cam", "v1", fs(hub.join("cam/peppy.json5"))),
                implements("rgb_camera", "v1", "camera", Some(&contract_sha)),
            ),
            with_links(
                node_entry("recorder", "v1", fs(hub.join("recorder/peppy.json5"))),
                DeclaredLinks {
                    contracts: vec![consumes(
                        "rgb_camera",
                        "v1",
                        "frames",
                        Cardinality::ZeroOrMore,
                        None,
                    )],
                    ..DeclaredLinks::default()
                },
            ),
            with_links(
                node_entry("arm", "v1", fs(hub.join("arm/peppy.json5"))),
                DeclaredLinks {
                    pairings: vec![participates(
                        "rgb_camera",
                        "v1",
                        "arm",
                        "arm",
                        Cardinality::ZeroOrOne,
                        None,
                    )],
                    ..DeclaredLinks::default()
                },
            ),
            with_links(
                node_entry("logger", "v1", fs(hub.join("logger/peppy.json5"))),
                DeclaredLinks {
                    pairing_observers: vec![observes(
                        "rgb_camera",
                        "v1",
                        "controller",
                        "watch",
                        Cardinality::OneOrMore,
                        None,
                    )],
                    ..DeclaredLinks::default()
                },
            ),
            node_entry("plain", "v1", fs(hub.join("plain/peppy.json5"))),
        ]);

        let outcome = show(&home, "rgb_camera:v1").expect("shows");

        assert_eq!(
            outcome.matches,
            vec![
                MatchedItem {
                    kind: RepoItemKind::Contract,
                    name: "rgb_camera".to_owned(),
                    tag: "v1".to_owned(),
                    by_name: true,
                    exact: true,
                    published: PublishedDoc {
                        repo_id: 1,
                        repo_label: label(&hub),
                        path: label(&hub.join("contracts/rgb.json5")),
                        sha256: ManifestFingerprint::parse(&contract_sha).unwrap(),
                    },
                    descriptions: Some(descriptions("contract rgb_camera:v1")),
                },
                MatchedItem {
                    kind: RepoItemKind::Pairing,
                    name: "rgb_camera".to_owned(),
                    tag: "v1".to_owned(),
                    by_name: true,
                    exact: true,
                    published: PublishedDoc {
                        repo_id: 1,
                        repo_label: label(&hub),
                        path: label(&hub.join("pairings/rgb.json5")),
                        sha256: ManifestFingerprint::parse(&pairing_sha).unwrap(),
                    },
                    descriptions: Some(descriptions("pairing rgb_camera:v1")),
                },
            ]
        );
        assert_eq!(outcome.excluded_hint, "");

        assert_eq!(outcome.reports.len(), 1, "one report covers both kinds");
        let report = &outcome.reports[0];
        assert_eq!(report.name, "rgb_camera");
        assert_eq!(report.tag, "v1");
        let node = |name: &str| IndexedNode {
            node_name: name.to_owned(),
            node_tag: "v1".to_owned(),
            repo_id: 1,
            repo_label: label(&hub),
            source_type: RepoSourceKind::Fs,
            path: label(&hub.join(format!("{name}/peppy.json5"))),
            shadowed_by: None,
        };
        assert_eq!(
            report.implementers,
            vec![Implementer {
                node: node("cam"),
                link_id: "camera".to_owned(),
                cardinality: Cardinality::One,
                sha256: Some(contract_sha),
                pin: PinStatus::Current,
            }]
        );
        assert_eq!(
            report.consumers,
            vec![Consumer {
                node: node("recorder"),
                link_id: "frames".to_owned(),
                cardinality: Cardinality::ZeroOrMore,
                sha256: None,
                pin: PinStatus::Unpinned,
            }]
        );
        assert_eq!(
            report.participants,
            vec![Participant {
                node: node("arm"),
                role: "arm".to_owned(),
                link_id: "arm".to_owned(),
                cardinality: Cardinality::ZeroOrOne,
                sha256: None,
                pin: PinStatus::Unpinned,
            }]
        );
        assert_eq!(
            report.observers,
            vec![Observer {
                node: node("logger"),
                role: "controller".to_owned(),
                link_id: "watch".to_owned(),
                cardinality: Cardinality::OneOrMore,
                sha256: None,
                pin: PinStatus::Unpinned,
            }]
        );
        assert_eq!(
            report.pairing_slots,
            vec![],
            "no node is published as `rgb_camera:v1`, so it declares no slots"
        );
    }

    /// A node's report reads its own pairing slots the other way: each
    /// slot in manifest order, with the slots that could fill it, which
    /// are the slots of the same pairing in the role the searched slot
    /// leaves open. Same-role slots, observers, and the searched node's
    /// own slot are not peers; a slot nothing complements reports none.
    #[test]
    fn a_nodes_pairing_slots_report_the_peers_that_could_fill_them() {
        let home = Home::new();
        let hub = home.repo("hub");
        home.configure(&[(1, &hub)]);
        let pairing = pairing_entry("arm_link", "v1", fs(hub.join("pairings/arm.json5")));
        let pairing_sha = pairing.sha256.as_str().to_owned();
        home.cache(&[pairing]);
        home.cache(&[
            with_links(
                node_entry("arm", "v1", fs(hub.join("arm/peppy.json5"))),
                DeclaredLinks {
                    pairings: vec![
                        participates("arm_link", "v1", "arm", "link", Cardinality::One, None),
                        participates(
                            "solo_link",
                            "v1",
                            "watcher",
                            "solo",
                            Cardinality::ZeroOrOne,
                            None,
                        ),
                    ],
                    ..DeclaredLinks::default()
                },
            ),
            with_links(
                node_entry("controller", "v1", fs(hub.join("controller/peppy.json5"))),
                DeclaredLinks {
                    pairings: vec![participates(
                        "arm_link",
                        "v1",
                        "controller",
                        "arm",
                        Cardinality::One,
                        Some(&pairing_sha),
                    )],
                    ..DeclaredLinks::default()
                },
            ),
            with_links(
                node_entry("second_arm", "v1", fs(hub.join("second_arm/peppy.json5"))),
                DeclaredLinks {
                    pairings: vec![participates(
                        "arm_link",
                        "v1",
                        "arm",
                        "link",
                        Cardinality::ZeroOrOne,
                        None,
                    )],
                    ..DeclaredLinks::default()
                },
            ),
            with_links(
                node_entry("logger", "v1", fs(hub.join("logger/peppy.json5"))),
                DeclaredLinks {
                    pairing_observers: vec![observes(
                        "arm_link",
                        "v1",
                        "controller",
                        "watch",
                        Cardinality::One,
                        None,
                    )],
                    ..DeclaredLinks::default()
                },
            ),
        ]);

        let outcome = show(&home, "arm:v1").expect("shows");

        let report = &outcome.reports[0];
        assert_eq!(
            report.pairing_slots,
            vec![
                SlotPeers {
                    link_id: "link".to_owned(),
                    pairing_name: "arm_link".to_owned(),
                    pairing_tag: "v1".to_owned(),
                    role: "arm".to_owned(),
                    cardinality: Cardinality::One,
                    peers: vec![Participant {
                        node: IndexedNode {
                            node_name: "controller".to_owned(),
                            node_tag: "v1".to_owned(),
                            repo_id: 1,
                            repo_label: label(&hub),
                            source_type: RepoSourceKind::Fs,
                            path: label(&hub.join("controller/peppy.json5")),
                            shadowed_by: None,
                        },
                        role: "controller".to_owned(),
                        link_id: "arm".to_owned(),
                        cardinality: Cardinality::One,
                        sha256: Some(pairing_sha),
                        pin: PinStatus::Current,
                    }],
                },
                SlotPeers {
                    link_id: "solo".to_owned(),
                    pairing_name: "solo_link".to_owned(),
                    pairing_tag: "v1".to_owned(),
                    role: "watcher".to_owned(),
                    cardinality: Cardinality::ZeroOrOne,
                    peers: Vec::new(),
                },
            ],
        );
    }

    /// A node declaring both roles of one pairing pairs two of its own
    /// instances, so it is its own peer: only the searched slot itself is
    /// left out, not every slot the node declares.
    #[test]
    fn a_node_playing_both_roles_is_its_own_peer() {
        let home = Home::new();
        let hub = home.repo("hub");
        home.configure(&[(1, &hub)]);
        home.cache(&[pairing_entry(
            "arm_link",
            "v1",
            fs(hub.join("pairings/arm.json5")),
        )]);
        home.cache(&[with_links(
            node_entry("backbone", "v1", fs(hub.join("backbone/peppy.json5"))),
            DeclaredLinks {
                pairings: vec![
                    participates(
                        "arm_link",
                        "v1",
                        "controller",
                        "downstream",
                        Cardinality::One,
                        None,
                    ),
                    participates(
                        "arm_link",
                        "v1",
                        "arm",
                        "upstream",
                        Cardinality::ZeroOrOne,
                        None,
                    ),
                ],
                ..DeclaredLinks::default()
            },
        )]);

        let outcome = show(&home, "backbone:v1").expect("shows");

        let slots = &outcome.reports[0].pairing_slots;
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0].link_id, "downstream");
        assert_eq!(
            slots[0]
                .peers
                .iter()
                .map(|peer| peer.link_id.as_str())
                .collect::<Vec<_>>(),
            vec!["upstream"],
            "the other role's slot on the same node fills it"
        );
        assert_eq!(
            slots[1]
                .peers
                .iter()
                .map(|peer| peer.link_id.as_str())
                .collect::<Vec<_>>(),
            vec!["downstream"],
        );
    }

    /// A partial name lists every matching identity across the five
    /// kinds, ordered by name whatever the kind.
    #[test]
    fn a_partial_name_lists_every_matching_identity() {
        let home = Home::new();
        let hub = home.repo("hub");
        home.configure(&[(1, &hub)]);
        home.cache(&[node_entry(
            "uvc_camera",
            "v1",
            fs(hub.join("uvc_camera/peppy.json5")),
        )]);
        home.cache(&[launcher_entry(
            "camera_boot",
            fs(hub.join("camera_boot.json5")),
        )]);
        home.cache(&[contract_entry(
            "rgb_camera",
            "v1",
            fs(hub.join("rgb.json5")),
        )]);
        home.cache(&[mcp_exposure_entry(
            "camera_surface",
            "v1",
            fs(hub.join("camera_surface.json5")),
        )]);

        let outcome = search(&home, "camera").expect("searches");

        let identities: Vec<(RepoItemKind, &str, &str)> = outcome
            .matches
            .iter()
            .map(|m| (m.kind, m.name.as_str(), m.tag.as_str()))
            .collect();
        assert_eq!(
            identities,
            vec![
                (RepoItemKind::Launcher, "camera_boot", ""),
                (RepoItemKind::McpExposure, "camera_surface", "v1"),
                (RepoItemKind::Contract, "rgb_camera", "v1"),
                (RepoItemKind::Node, "uvc_camera", "v1"),
            ]
        );
        assert!(outcome.matches.iter().all(|m| !m.exact));
    }

    /// A name the pattern spells out ranks ahead of one it merely brushes,
    /// whatever the kinds involved.
    #[test]
    fn an_outright_name_match_ranks_before_partial_ones() {
        let home = Home::new();
        let hub = home.repo("hub");
        home.configure(&[(1, &hub)]);
        home.cache(&[contract_entry("cam", "v1", fs(hub.join("cam.json5")))]);
        home.cache(&[node_entry(
            "uvc_camera",
            "v1",
            fs(hub.join("uvc_camera/peppy.json5")),
        )]);

        let outcome = search(&home, "cam").expect("searches");

        let names: Vec<(&str, bool)> = outcome
            .matches
            .iter()
            .map(|m| (m.name.as_str(), m.exact))
            .collect();
        assert_eq!(names, vec![("cam", true), ("uvc_camera", false)]);
    }

    /// A query without a tag part matches an untagged launcher; a tag
    /// pattern is matched against the launcher's empty tag, so `v1` never
    /// finds it and `.*` does.
    #[test]
    fn a_missing_tag_part_matches_untagged_launchers() {
        let home = Home::new();
        let hub = home.repo("hub");
        home.configure(&[(1, &hub)]);
        home.cache(&[launcher_entry(
            "camera_boot",
            fs(hub.join("camera_boot.json5")),
        )]);

        let outcome = show(&home, "camera_boot").expect("shows");
        assert_eq!(outcome.matches.len(), 1);
        assert_eq!(outcome.matches[0].kind, RepoItemKind::Launcher);
        assert_eq!(outcome.matches[0].tag, "");
        assert_eq!(outcome.reports.len(), 1);
        let report = &outcome.reports[0];
        assert_eq!(
            (report.name.as_str(), report.tag.as_str()),
            ("camera_boot", "")
        );
        assert_eq!(report.implementers, Vec::new());

        let outcome = search(&home, "camera_boot:v1").expect("searches");
        assert_eq!(outcome.matches, Vec::new());

        let outcome = search(&home, "camera_boot:.*").expect("searches");
        assert_eq!(outcome.matches.len(), 1);
    }

    /// A regex tag part spans every tag it matches.
    #[test]
    fn a_regex_tag_part_spans_every_matching_tag() {
        let home = Home::new();
        let hub = home.repo("hub");
        home.configure(&[(1, &hub)]);
        home.cache(&[
            contract_entry("rgb_camera", "v1", fs(hub.join("rgb_v1.json5"))),
            contract_entry("rgb_camera", "v2", fs(hub.join("rgb_v2.json5"))),
        ]);

        let outcome = search(&home, "rgb_camera:v[12]").expect("searches");

        let tags: Vec<&str> = outcome.matches.iter().map(|m| m.tag.as_str()).collect();
        assert_eq!(tags, vec!["v1", "v2"]);
    }

    /// A digest query points at the copy carrying those bytes, wherever it
    /// is published, and matches nothing when no copy carries them.
    #[test]
    fn a_digest_query_finds_the_copy_carrying_it() {
        let home = Home::new();
        let hub = home.repo("hub");
        let mirror = home.repo("mirror");
        home.configure(&[(1, &hub), (2, &mirror)]);
        let current = contract_entry("rgb_camera", "v1", fs(hub.join("contracts/rgb.json5")));
        let mut older = contract_entry("rgb_camera", "v1", fs(mirror.join("rgb.json5")));
        older.sha256 = fingerprint("older revision");
        let older_sha = older.sha256.as_str().to_owned();
        home.cache(&[current, older]);

        let outcome = search(&home, &format!("rgb_camera:v1@{older_sha}")).expect("searches");
        assert_eq!(outcome.matches.len(), 1);
        assert_eq!(
            outcome.matches[0].published,
            PublishedDoc {
                repo_id: 2,
                repo_label: label(&mirror),
                path: label(&mirror.join("rgb.json5")),
                sha256: ManifestFingerprint::parse(&older_sha).unwrap(),
            }
        );

        let absent = fingerprint("never published");
        let outcome = search(&home, &format!("rgb_camera:v1@{absent}")).expect("searches");
        assert_eq!(outcome.matches, Vec::new());
    }

    /// An implementer whose `name:tag` a lower-id repository also provides
    /// is reported as shadowed: a launch resolves to the other node, which
    /// makes no such claim.
    #[test]
    fn an_implementer_shadowed_by_a_higher_priority_repository_is_marked() {
        let home = Home::new();
        let top = home.repo("top");
        let hub = home.repo("hub");
        home.configure(&[(5, &top), (1000, &hub)]);
        home.cache(&[contract_entry(
            "rgb_camera",
            "v1",
            fs(hub.join("contracts/rgb.json5")),
        )]);
        home.cache(&[
            only_implements(
                node_entry("cam", "v1", fs(hub.join("cam/peppy.json5"))),
                implements("rgb_camera", "v1", "camera", None),
            ),
            node_entry("cam", "v1", fs(top.join("cam/peppy.json5"))),
        ]);

        let outcome = show(&home, "rgb_camera:v1").expect("shows");
        let report = &outcome.reports[0];

        assert_eq!(report.implementers.len(), 1);
        let hit = &report.implementers[0].node;
        assert_eq!(hit.repo_id, 1000);
        assert_eq!(hit.repo_label, label(&hub));
        assert_eq!(
            hit.shadowed_by,
            Some(label(&top)),
            "the lower-id repository's `cam:v1` wins"
        );
    }

    /// An excluded repository's nodes are not reported, and the hint says
    /// it may have provided some.
    #[test]
    fn nodes_of_an_excluded_repository_are_not_reported() {
        let home = Home::new();
        let hub = home.repo("hub");
        let extra = home.repo("extra");
        home.configure(&[(1, &hub), (2, &extra)]);
        home.exclude(&extra);
        home.cache(&[contract_entry(
            "rgb_camera",
            "v1",
            fs(hub.join("contracts/rgb.json5")),
        )]);
        home.cache(&[
            only_implements(
                node_entry("cam", "v1", fs(hub.join("cam/peppy.json5"))),
                implements("rgb_camera", "v1", "camera", None),
            ),
            only_implements(
                node_entry("other_cam", "v1", fs(extra.join("other_cam/peppy.json5"))),
                implements("rgb_camera", "v1", "camera", None),
            ),
        ]);

        let outcome = show(&home, "rgb_camera:v1").expect("shows");

        assert!(
            outcome.excluded_hint.contains("1 excluded repository"),
            "got: {}",
            outcome.excluded_hint
        );
        assert!(
            outcome.excluded_hint.contains(&label(&extra)),
            "got: {}",
            outcome.excluded_hint
        );
        let report = &outcome.reports[0];
        let names: Vec<&str> = report
            .implementers
            .iter()
            .map(|hit| hit.node.node_name.as_str())
            .collect();
        assert_eq!(names, vec!["cam"]);
    }

    /// Each pin state is decided the way a sync decides it: unpinned takes
    /// the published copy, a pin equal to it is current, a pin another
    /// repository's copy carries resolves through that copy, a pin nothing
    /// carries fails, and a pin that is not a fingerprint is refused. A
    /// pairing claim is checked against the pairings cache, never the
    /// contracts one. Hits come back ordered by slot within a node.
    #[test]
    fn pin_status_follows_what_a_sync_would_do() {
        let home = Home::new();
        let hub = home.repo("hub");
        let mirror = home.repo("mirror");
        home.configure(&[(1, &hub), (2, &mirror)]);
        let current = contract_entry("rgb_camera", "v1", fs(hub.join("contracts/rgb.json5")));
        let current_sha = current.sha256.as_str().to_owned();
        let mut older = contract_entry("rgb_camera", "v1", fs(mirror.join("rgb.json5")));
        older.sha256 = fingerprint("older revision");
        let older_sha = older.sha256.as_str().to_owned();
        home.cache(&[current, older]);
        let pairing = pairing_entry("rgb_camera", "v1", fs(hub.join("pairings/rgb.json5")));
        let pairing_sha = pairing.sha256.as_str().to_owned();
        home.cache(&[pairing]);
        let absent = fingerprint("never published");
        home.cache(&[with_links(
            node_entry("cam", "v1", fs(hub.join("cam/peppy.json5"))),
            DeclaredLinks {
                implements: vec![
                    implements("rgb_camera", "v1", "e_unusable", Some("abc")),
                    implements("rgb_camera", "v1", "d_unresolvable", Some(absent.as_str())),
                    implements("rgb_camera", "v1", "c_resolvable", Some(&older_sha)),
                    implements("rgb_camera", "v1", "b_current", Some(&current_sha)),
                    implements("rgb_camera", "v1", "a_unpinned", None),
                ],
                contracts: vec![consumes(
                    "rgb_camera",
                    "v1",
                    "frames",
                    Cardinality::One,
                    Some(&older_sha),
                )],
                pairings: vec![participates(
                    "rgb_camera",
                    "v1",
                    "arm",
                    "arm",
                    Cardinality::One,
                    Some(&pairing_sha),
                )],
                pairing_observers: vec![observes(
                    "rgb_camera",
                    "v1",
                    "controller",
                    "watch",
                    Cardinality::One,
                    Some(&current_sha),
                )],
            },
        )]);

        let outcome = show(&home, "rgb_camera:v1").expect("shows");
        let report = &outcome.reports[0];

        let pins: Vec<(&str, &PinStatus)> = report
            .implementers
            .iter()
            .map(|hit| (hit.link_id.as_str(), &hit.pin))
            .collect();
        let resolvable = PinStatus::Resolvable {
            repo_id: 2,
            repo_label: label(&mirror),
            path: label(&mirror.join("rgb.json5")),
        };
        assert_eq!(pins[0], ("a_unpinned", &PinStatus::Unpinned));
        assert_eq!(pins[1], ("b_current", &PinStatus::Current));
        assert_eq!(pins[2], ("c_resolvable", &resolvable));
        assert_eq!(pins[3], ("d_unresolvable", &PinStatus::Unresolvable));
        let (link_id, PinStatus::Unusable { reason }) = pins[4] else {
            panic!("`abc` is not a fingerprint: {:?}", pins[4]);
        };
        assert_eq!(link_id, "e_unusable");
        assert!(reason.contains("64 hexadecimal"), "got: {reason}");
        assert_eq!(pins.len(), 5);

        assert_eq!(report.consumers[0].pin, resolvable);
        assert_eq!(report.participants[0].pin, PinStatus::Current);
        assert_eq!(
            report.observers[0].pin,
            PinStatus::Unresolvable,
            "a contract's fingerprint names no pairing"
        );
    }

    /// An identity nobody publishes or uses is an empty outcome, not an
    /// error: "nothing matches" is an answer.
    #[test]
    fn an_unknown_identity_reports_nothing() {
        let home = Home::new();
        let hub = home.repo("hub");
        home.configure(&[(1, &hub)]);
        home.cache(&[only_implements(
            node_entry("cam", "v1", fs(hub.join("cam/peppy.json5"))),
            implements("rgb_camera", "v1", "camera", None),
        )]);

        let outcome = search(&home, "nobody:v1").expect("searches");
        assert_eq!(
            outcome,
            SearchOutcome {
                matches: Vec::new(),
                excluded_hint: String::new(),
            }
        );

        let outcome = show(&home, "nobody:v1").expect("shows");
        assert_eq!(
            outcome,
            ShowOutcome {
                matches: Vec::new(),
                reports: Vec::new(),
                excluded_hint: String::new(),
            }
        );
    }

    /// A nodes cache that does not parse is refused with the message that
    /// names the fix, rather than searched as if empty.
    #[test]
    fn an_unparseable_nodes_cache_is_an_error() {
        let home = Home::new();
        let hub = home.repo("hub");
        home.configure(&[(1, &hub)]);
        std::fs::create_dir_all(home.dirs.cache_dir()).unwrap();
        std::fs::write(
            crate::services::repo::cache::nodes_repo_cache_path(&home.dirs),
            "[{ node_name: \"cam\" }]",
        )
        .unwrap();

        let err = search(&home, "rgb_camera:v1").expect_err("refuses");

        assert!(err.contains("does not parse"), "got: {err}");
        assert!(err.contains("peppy repo update"), "got: {err}");
    }

    /// A contested identity keeps its row in a search, pointing at the
    /// winning repository's first copy in path order, so the other
    /// matches still answer.
    #[test]
    fn a_contested_identity_is_still_listed_by_a_search() {
        let home = Home::new();
        let hub = home.repo("hub");
        home.configure(&[(1, &hub)]);
        home.cache(&[
            contract_entry("rgb_camera", "v1", fs(hub.join("a/rgb.json5"))),
            contract_entry("rgb_camera", "v1", fs(hub.join("b/rgb.json5"))),
        ]);
        home.cache(&[node_entry(
            "uvc_camera",
            "v1",
            fs(hub.join("uvc_camera/peppy.json5")),
        )]);

        let outcome = search(&home, ".*").expect("searches");

        let identities: Vec<(RepoItemKind, &str)> = outcome
            .matches
            .iter()
            .map(|m| (m.kind, m.name.as_str()))
            .collect();
        assert_eq!(
            identities,
            vec![
                (RepoItemKind::Contract, "rgb_camera"),
                (RepoItemKind::Node, "uvc_camera"),
            ]
        );
        assert_eq!(
            outcome.matches[0].published.path,
            label(&hub.join("a/rgb.json5"))
        );
    }

    /// A contract one repository publishes twice has no copy a sync would
    /// pick, so a show refuses the way a sync does, whether the query
    /// names the identity or reaches it through a broad pattern.
    #[test]
    fn a_show_of_a_contested_identity_refuses() {
        let home = Home::new();
        let hub = home.repo("hub");
        home.configure(&[(1, &hub)]);
        home.cache(&[
            contract_entry("rgb_camera", "v1", fs(hub.join("a/rgb.json5"))),
            contract_entry("rgb_camera", "v1", fs(hub.join("b/rgb.json5"))),
        ]);
        home.cache(&[node_entry(
            "uvc_camera",
            "v1",
            fs(hub.join("uvc_camera/peppy.json5")),
        )]);

        let err = show(&home, "rgb_camera:v1").expect_err("refuses");
        assert!(err.contains("2 contract entries"), "got: {err}");
        assert!(err.contains("`rgb_camera:v1`"), "got: {err}");

        let err = show(&home, ".*").expect_err("every matched identity owes a report");
        assert!(err.contains("2 contract entries"), "got: {err}");
    }

    /// A show reports every matched identity in match order, the way
    /// `apt show` prints one record per named package.
    #[test]
    fn a_show_reports_every_matched_identity() {
        let home = Home::new();
        let hub = home.repo("hub");
        home.configure(&[(1, &hub)]);
        home.cache(&[
            contract_entry("rgb_camera", "v1", fs(hub.join("rgb_v1.json5"))),
            contract_entry("rgb_camera", "v2", fs(hub.join("rgb_v2.json5"))),
        ]);
        home.cache(&[only_implements(
            node_entry("cam", "v1", fs(hub.join("cam/peppy.json5"))),
            implements("rgb_camera", "v1", "camera", None),
        )]);

        let outcome = show(&home, "rgb_camera:v[12]").expect("shows");

        let identities: Vec<(&str, &str)> = outcome
            .reports
            .iter()
            .map(|report| (report.name.as_str(), report.tag.as_str()))
            .collect();
        assert_eq!(identities, vec![("rgb_camera", "v1"), ("rgb_camera", "v2")]);
        assert_eq!(outcome.reports[0].implementers.len(), 1);
        assert_eq!(outcome.reports[1].implementers, Vec::new());
        assert_eq!(outcome.matches.len(), 2);
    }
}
