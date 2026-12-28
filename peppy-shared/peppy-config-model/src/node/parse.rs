use super::types::{
    ContractDependency, DependsOn, DocumentKind, Execution, InterfaceKind, Interfaces, Manifest,
    NodeConfig, writer_slots,
};
use crate::{
    common::ParameterSchema,
    consts::{normalize_tag, wire_segment_reserved_char},
    error::{ParsingError, Result},
    internal::fingerprint::ManifestFingerprint,
    parsing::read_non_empty_file,
};
use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::path::Path;

/// Validates the manifest's link namespace and implements claims:
///
/// - Rejects duplicate `link_id`s across the combined
///   nodes/contracts/daemon/pairings/implements set. `link_id` is the shared
///   identity for all of them: consumed topics/services/actions resolve their
///   producer by `link_id` alone, produced entries resolve their implements
///   slot the same way, pairing slots are addressed by `link_id` in
///   `--link`/`pairings:`, and a daemon target is scoped by `link_id` in
///   `daemon_scopes`, so a collision either silently overwrites a resolution
///   or binds the wrong slot.
/// - Rejects two daemon targets of one daemon interface: a call names no
///   daemon target, so the daemon reads each call of an interface against
///   the one scope of that interface that the instance has.
/// - Rejects pairing `link_ids` that are not wire-safe segments. A participant
///   slot `link_id` is stamped verbatim into the producer-side `link_id` segment
///   of every publish keyexpr, so it holds no character that a wire segment
///   refuses ([`wire_segment_reserved_char`], the rule `pmi::wire::Segment`
///   applies too). The field deserializer refuses a `link_id` with no ASCII
///   letter or digit before this check, which covers the wire sentinels `*`,
///   `**` and `_`. An observer `link_id` is a local resolution name only (never
///   stamped on the wire), but it is held to the same rule so both pairing
///   forms share one parser.
/// - Rejects two contracts in `manifest.implements` whose tags differ and
///   sanitize to one (`v1` and `v-1`): the wire and the generated code name a
///   contract by its sanitized tag. One contract in several slots is fine, since
///   the wire names the slot too.
fn validate_manifest_links(manifest: &Manifest) -> Result<()> {
    let mut seen_link_ids: HashSet<&str> = HashSet::new();
    let implements = manifest.implements.iter().map(|e| e.link_id.as_str());
    let depends = manifest.depends_on.iter().flat_map(DependsOn::link_ids);
    for link_id in depends.chain(implements) {
        if !seen_link_ids.insert(link_id) {
            return Err(ParsingError::DuplicateLinkId(link_id.to_owned()).into());
        }
    }

    if let Some(depends_on) = &manifest.depends_on {
        for link_id in depends_on.pairing_link_ids() {
            if let Some(reserved) = wire_segment_reserved_char(link_id) {
                return Err(ParsingError::PairingLinkIdReservedChar {
                    link_id: link_id.to_owned(),
                    reserved,
                }
                .into());
            }
        }
        validate_daemon_targets(depends_on)?;
    }

    let mut seen_contracts: HashMap<(&str, String), &str> = HashMap::new();
    for entry in &manifest.implements {
        let key = (entry.name.as_str(), normalize_tag(&entry.tag));
        if let Some(prev_tag) = seen_contracts.insert(key, entry.tag.as_str())
            && prev_tag != entry.tag
        {
            return Err(ParsingError::ImplementsTagSanitizationCollision {
                name: entry.name.as_str().to_owned(),
                tag_a: prev_tag.to_owned(),
                tag_b: entry.tag.clone(),
            }
            .into());
        }
    }
    Ok(())
}

/// Rejects a second daemon target of a daemon interface that an earlier
/// entry of `depends_on.daemon` names, whatever the tag of either.
fn validate_daemon_targets(depends_on: &DependsOn) -> Result<()> {
    let mut seen: HashMap<&str, &str> = HashMap::new();
    for target in &depends_on.daemon {
        if let Some(first) = seen.insert(target.name.as_str(), target.link_id.as_str()) {
            return Err(ParsingError::DuplicateDaemonInterface {
                name: target.name.as_str().to_owned(),
                first: first.to_owned(),
                second: target.link_id.clone(),
            }
            .into());
        }
    }
    Ok(())
}

/// Rejects a document that two references of the manifest pin to two
/// different `sha256` values. A node uses one content for each name and tag
/// of a document: its add reads each document once, and the members of a
/// contract have one wire key for each name and tag. A reference without a
/// `sha256` resolves when the node is added, so only the add can find that
/// it resolves to other bytes than a pinned one. A `sha256` that does not
/// parse is left to the add, which names it.
fn validate_document_pins(manifest: &Manifest) -> Result<()> {
    let mut pinned: HashMap<(DocumentKind, &str, &str), ManifestFingerprint> = HashMap::new();
    for reference in manifest.document_references() {
        let Some(sha256) = reference
            .sha256
            .and_then(|sha256| ManifestFingerprint::parse(sha256).ok())
        else {
            continue;
        };
        match pinned.entry((reference.kind, reference.name, reference.tag)) {
            Entry::Vacant(slot) => {
                slot.insert(sha256);
            }
            Entry::Occupied(first) if *first.get() == sha256 => {}
            Entry::Occupied(first) => {
                return Err(ParsingError::DocumentPinnedTwice {
                    kind: reference.kind,
                    name: reference.name.to_owned(),
                    tag: reference.tag.to_owned(),
                    first: first.get().to_string(),
                    second: sha256.to_string(),
                }
                .into());
            }
        }
    }
    Ok(())
}

/// Validates the `link_id` direction rules and duplicate keys of the
/// produced/consumed interface entries:
///
/// - A `topics.emits` entry's `link_id` must name a `manifest.implements`
///   slot, a `depends_on.contracts` slot or a participant
///   `depends_on.pairings` slot: a node declares the topics that its side of a
///   contract, or its role of a pairing, emits. An observer slot plays no role
///   and emits nothing, so naming one gets a targeted error.
///   `services.exposes` and `actions.exposes` admit implements slots only,
///   because the implementer alone serves the services and actions of a
///   contract and a pairing document declares topics only. Naming any other
///   `depends_on` slot, or nothing at all, gets a dedicated error each.
/// - A consumed service or action must not name an implements slot (those are
///   produced, not consumed). A consumed topic may: it is a topic that the
///   consumers of the contract emit. Resolution against `depends_on` stays in
///   `validate_dependency_specs`, which runs where dependencies resolve.
/// - `write_access` belongs to a contract slot that emits.
/// - Native entries are unique by `name` per section; document-backed
///   entries are unique by `(link_id, name)` per section. A native and a
///   document-backed entry may share a name (they are namespaced apart in
///   modules, schema keys, and wire keys).
///
/// Membership of an entry in its contract or pairing document, the side that
/// emits it, and per-slot coverage need the document and are checked at node
/// add/sync.
fn validate_interfaces(manifest: &Manifest, interfaces: &Interfaces) -> Result<()> {
    const KINDS: [(InterfaceKind, &str); 3] = [
        (InterfaceKind::Topic, crate::node::EmittedTopic::SECTION),
        (InterfaceKind::Service, crate::node::ExposedService::SECTION),
        (InterfaceKind::Action, crate::node::ExposedAction::SECTION),
    ];

    let implements_link_ids: HashSet<&str> = manifest
        .implements
        .iter()
        .map(|e| e.link_id.as_str())
        .collect();
    let mut topic_emit_link_ids = implements_link_ids.clone();
    topic_emit_link_ids.extend(participant_pairing_link_ids(manifest));
    topic_emit_link_ids.extend(contract_dependencies(manifest).map(|c| c.link_id.as_str()));

    // An observer plays no role and emits nothing, which is knowable from the
    // manifest alone, so a `topics.emits` entry naming an observer slot is
    // rejected here with a targeted error (the observed role's topics belong
    // in `topics.consumes`). A linear scan of the (tiny) slot list, like
    // `depends_list_containing`.
    let observer_link_ids: Vec<&str> = manifest
        .depends_on
        .iter()
        .flat_map(|d| d.pairing_observers.iter())
        .map(|o| o.link_id.as_str())
        .collect();
    for (link_id, _) in interfaces.produced(InterfaceKind::Topic) {
        if let Some(link_id) = link_id
            && observer_link_ids.contains(&link_id)
        {
            return Err(ParsingError::EmitsOnObserverSlot {
                link_id: link_id.to_owned(),
            }
            .into());
        }
    }

    for (kind, section) in KINDS {
        let allowed = match kind {
            InterfaceKind::Topic => &topic_emit_link_ids,
            InterfaceKind::Service | InterfaceKind::Action => &implements_link_ids,
        };
        validate_produced_section(
            section,
            interfaces.produced(kind),
            allowed,
            manifest.depends_on.as_ref(),
        )?;
    }

    for (kind, _) in KINDS {
        for (link_id, name, refines) in interfaces.consumed(kind) {
            if kind != InterfaceKind::Topic && implements_link_ids.contains(link_id) {
                return Err(ParsingError::ConsumedItemReferencesImplementsLinkId {
                    link_id: link_id.to_owned(),
                }
                .into());
            }
            // `refine` pins arrays a document leaves generic, so it needs a
            // document behind the slot: a consumed entry naming a
            // `depends_on.nodes` producer takes that producer's native shape
            // as is.
            if refines
                && depends_list_containing(manifest.depends_on.as_ref(), link_id)
                    == Some(DependsOnList::Nodes)
            {
                return Err(ParsingError::RefineOnNodeSlot {
                    section: kind.consumed_section().to_owned(),
                    link_id: link_id.to_owned(),
                    name: name.to_owned(),
                }
                .into());
            }
        }
    }

    let writer_link_ids: HashSet<&str> = manifest
        .depends_on
        .iter()
        .flat_map(|d| writer_slots(&d.contracts, interfaces.emitted_topics()))
        .map(|slot| slot.link_id)
        .collect();
    for contract in contract_dependencies(manifest) {
        if contract.write_access.is_some() && !writer_link_ids.contains(contract.link_id.as_str()) {
            return Err(ParsingError::WriteAccessWithoutEmits {
                link_id: contract.link_id.clone(),
            }
            .into());
        }
    }

    // An observer slot that nothing consumes resolves a source and taps
    // nothing, which is always a mistake. A participant slot may consume
    // nothing legitimately (it still emits its role's topics), so this rule
    // applies to observers only.
    let consumed_topic_link_ids: HashSet<&str> = interfaces
        .consumed(InterfaceKind::Topic)
        .map(|(link_id, _, _)| link_id)
        .collect();
    for link_id in &observer_link_ids {
        if !consumed_topic_link_ids.contains(link_id) {
            return Err(ParsingError::ObserverLinkNeverConsumed {
                link_id: (*link_id).to_owned(),
            }
            .into());
        }
    }

    Ok(())
}

/// One of the slot lists under `depends_on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DependsOnList {
    Nodes,
    Contracts,
    Daemon,
    Pairings,
    PairingObservers,
}

impl DependsOnList {
    /// The key of the list under `depends_on`, as error messages name it.
    fn key(self) -> &'static str {
        match self {
            Self::Nodes => "nodes",
            Self::Contracts => "contracts",
            Self::Daemon => "daemon",
            Self::Pairings => "pairings",
            Self::PairingObservers => "pairing_observers",
        }
    }
}

/// Which `depends_on` list (if any) declares `link_id`. The lists are tiny,
/// and the lookup runs only for error reporting and for consumed entries
/// that carry `refine`, so a linear scan beats prebuilding a lookup map.
fn depends_list_containing(depends_on: Option<&DependsOn>, link_id: &str) -> Option<DependsOnList> {
    let depends_on = depends_on?;
    if depends_on.nodes.iter().any(|n| n.link_id == link_id) {
        return Some(DependsOnList::Nodes);
    }
    if depends_on.contracts.iter().any(|c| c.link_id == link_id) {
        return Some(DependsOnList::Contracts);
    }
    if depends_on.daemon.iter().any(|d| d.link_id == link_id) {
        return Some(DependsOnList::Daemon);
    }
    if depends_on.pairings.iter().any(|p| p.link_id == link_id) {
        return Some(DependsOnList::Pairings);
    }
    if depends_on
        .pairing_observers
        .iter()
        .any(|o| o.link_id == link_id)
    {
        return Some(DependsOnList::PairingObservers);
    }
    None
}

fn contract_dependencies(manifest: &Manifest) -> impl Iterator<Item = &ContractDependency> {
    manifest.depends_on.iter().flat_map(|d| d.contracts.iter())
}

/// The `depends_on.pairings` slot `link_ids` of a manifest. A produced topic
/// entry may reference a participant slot: its role is a producer of the
/// pairing document's topics. An observer plays no role and
/// emits nothing, so `depends_on.pairing_observers` is excluded and a
/// `topics.emits` entry naming one is rejected with a targeted error. Which
/// topics a participant's role actually emits needs the pairing document and is
/// enforced at node add/sync.
fn participant_pairing_link_ids(manifest: &Manifest) -> impl Iterator<Item = &str> {
    manifest
        .depends_on
        .iter()
        .flat_map(|d| d.pairings.iter())
        .map(|p| p.link_id.as_str())
}

/// `allowed_link_ids` is the set a document-backed entry of this section may
/// reference: `manifest.implements` slots, plus contract dependencies and
/// participant pairing slots for `topics.emits`.
fn validate_produced_section<'a>(
    section: &'static str,
    entries: impl Iterator<Item = (Option<&'a str>, &'a str)>,
    allowed_link_ids: &HashSet<&str>,
    depends_on: Option<&DependsOn>,
) -> Result<()> {
    let mut seen_native: HashSet<&str> = HashSet::new();
    let mut seen_linked: HashSet<(&str, &str)> = HashSet::new();
    for (link_id, name) in entries {
        let Some(link_id) = link_id else {
            if !seen_native.insert(name) {
                return Err(ParsingError::DuplicateInterfaceEntry {
                    section: section.to_owned(),
                    key: name.to_owned(),
                }
                .into());
            }
            continue;
        };
        if !allowed_link_ids.contains(link_id) {
            return Err(disallowed_produced_link_id(section, link_id, depends_on).into());
        }
        if !seen_linked.insert((link_id, name)) {
            return Err(ParsingError::DuplicateInterfaceEntry {
                section: section.to_owned(),
                key: format!("{link_id}:{name}"),
            }
            .into());
        }
    }
    Ok(())
}

/// The error for a document-backed produced entry whose `link_id` names no
/// slot its section may reference: a dedicated error when a `depends_on`
/// list declares the slot, an undeclared-slot error otherwise.
fn disallowed_produced_link_id(
    section: &'static str,
    link_id: &str,
    depends_on: Option<&DependsOn>,
) -> ParsingError {
    match depends_list_containing(depends_on, link_id) {
        Some(found_in) => ParsingError::EmitsLinkIdNotImplements {
            section: section.to_owned(),
            link_id: link_id.to_owned(),
            found_in: found_in.key().to_owned(),
        },
        None => ParsingError::UndeclaredEmitsLinkId {
            section: section.to_owned(),
            link_id: link_id.to_owned(),
        },
    }
}

/// Validates execution constraints.
fn validate_execution(execution: &Execution) -> Result<()> {
    if let Some(cmds) = &execution.run_cmd
        && cmds.is_empty()
    {
        return Err(ParsingError::EmptyRunCmd.into());
    }

    // `run_cmd` and `container` are mutually exclusive; exactly one must be present.
    match (&execution.run_cmd, &execution.container) {
        (Some(_), Some(_)) => return Err(ParsingError::ProcessAndContainerConflict.into()),
        (None, None) => return Err(ParsingError::NoProcessOrContainer.into()),
        _ => {}
    }

    let Some(container) = &execution.container else {
        return Ok(());
    };

    // Validate container mount paths (reject top-level system directories).
    container
        .validate()
        .map_err(|(path, blocked_list)| ParsingError::InvalidMountPath(path, blocked_list))?;

    // Validate ${parameters:...} references in mount paths.
    container
        .validate_parameter_refs(&execution.parameters)
        .map_err(|(ref_path, reason)| {
            ParsingError::InvalidMountPathParameterRef(ref_path, reason)
        })?;

    Ok(())
}

/// Checks that each `rate_hz` of `topics.emits` that refers to a parameter
/// names a number of `execution.parameters`.
fn validate_topic_rates(interfaces: &Interfaces, parameters: &ParameterSchema) -> Result<()> {
    for topic in interfaces.emitted_topics() {
        let Some(rate) = topic.rate_hz() else {
            continue;
        };
        rate.validate_parameter_ref(parameters).map_err(|invalid| {
            ParsingError::InvalidRateParameterRef {
                topic: topic.label(),
                parameter: invalid.parameter,
                reason: invalid.reason,
            }
        })?;
    }
    Ok(())
}

/// Parser responsible for extracting configuration from JSON5 documents
#[derive(Debug)]
pub struct NodeConfigParser;

impl NodeConfigParser {
    pub fn from_path(file: impl AsRef<Path>) -> Result<NodeConfig> {
        let path = file.as_ref();
        let content = read_non_empty_file(path)?;
        Self::from_content(&content)
    }

    /// Takes a JSON5 content as parameter
    pub fn from_content(content: &str) -> Result<NodeConfig> {
        // Strict schema validation is handled by serde via #[serde(deny_unknown_fields)]
        let config: NodeConfig = crate::error::deserialize_json5_with_path(content)?;
        validate_execution(&config.execution)?;
        validate_manifest_links(&config.manifest)?;
        validate_document_pins(&config.manifest)?;
        validate_interfaces(&config.manifest, &config.interfaces)?;
        validate_topic_rates(&config.interfaces, &config.execution.parameters)?;
        Ok(config)
    }
}

/// Loads a `peppy.json5` at `path` and returns a fully resolved [`NodeConfig`].
///
/// Used by `peppylib`'s standalone mode so Rust and Python nodes can
/// `cargo run` / `python -m` directly from a node directory.
pub fn load_standalone_node_config(path: impl AsRef<Path>) -> Result<NodeConfig> {
    NodeConfigParser::from_path(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        error::Error,
        node::{
            Cardinality, ContainerConfig, EndpointKind, EndpointLabel, ImplementsEntry,
            SetupTimeout, WriteAccess, WriterSlot,
        },
    };
    use std::assert_matches;
    use tempfile::NamedTempFile;

    /// Parses `json5`, which must fail with a parsing error, and returns that
    /// error.
    fn parse_error(json5: &str) -> ParsingError {
        match NodeConfigParser::from_content(json5) {
            Err(Error::Parsing(error)) => error,
            other => panic!("expected a parsing error, got: {other:?}"),
        }
    }

    /// Test helper: borrows the `ContainerConfig` from a parsed config.
    fn container(config: &NodeConfig) -> &ContainerConfig {
        config
            .execution
            .container
            .as_ref()
            .expect("expected container")
    }

    #[test]
    fn test_parse_minimal_config() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "test_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                run_cmd: ["./target/release/test_node"],
            },
        }"#;
        let config = NodeConfigParser::from_content(json5).unwrap();
        assert_eq!(config.manifest.name.as_str(), "test_node");
        assert_eq!(config.manifest.tag, "v1");
        assert_eq!(
            config.execution.run_cmd.as_ref().unwrap(),
            &vec!["./target/release/test_node"]
        );
        assert!(config.execution.parameters.is_empty());
    }

    #[test]
    fn test_parse_complex_config() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "camera_driver",
                tag: "v21",
                description: ["A test node."],
            },
            interfaces: {
                topics: {
                    emits: [
                        { name: "/camera/image_raw", description: "A test topic." }
                    ]
                }
            },
            execution: {
                language: "rust",
                run_cmd: ["./target/release/camera_driver"],
            },
        }"#;
        let config = NodeConfigParser::from_content(json5).unwrap();
        assert_eq!(config.manifest.name.as_str(), "camera_driver");
        assert_eq!(config.manifest.tag, "v21");
        assert_eq!(
            config.execution.language,
            crate::node::PeppygenLanguage::Rust
        );
        assert_eq!(
            config.execution.run_cmd.as_ref().unwrap(),
            &vec!["./target/release/camera_driver"]
        );
        assert!(config.interfaces.topics.is_some());
    }

    #[test]
    fn test_empty_file() {
        let tmp = NamedTempFile::new().unwrap();
        // Ensure file is empty
        std::fs::write(tmp.path(), b"").unwrap();
        let result = NodeConfigParser::from_path(tmp.path());
        assert!(result.is_err());
        assert_matches!(
            result.unwrap_err(),
            Error::Parsing(ParsingError::EmptyContent(_))
        );
    }

    #[test]
    fn test_cannot_read_file() {
        let result = NodeConfigParser::from_path("/path/that/does/not/exist.json5");
        assert!(result.is_err());
        assert_matches!(
            result.unwrap_err(),
            Error::Parsing(ParsingError::CannotRead(_, _))
        );
    }

    #[test]
    fn test_cannot_parse_json5() {
        let json5 = r"{ manifest: [unclosed"; // invalid JSON5
        assert_matches!(parse_error(json5), ParsingError::CannotParseConfig(_));
    }

    /// The refusal of `$optional` on the items of an array below the root
    /// names where the array sits: the path to the root field of the format,
    /// then the field inside it.
    #[test]
    fn optional_array_items_in_a_nested_object_are_refused_with_their_path() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: { name: "pose_node", tag: "v1", description: ["A test node."] },
            interfaces: {
                topics: {
                    emits: [{
                        name: "pose",
                        description: "A test member.",
                        message_format: {
                            pose: {
                                $type: "object",
                                capture_indices: { $type: "array", $items: { $type: "u32", $optional: true } },
                            },
                        },
                    }],
                },
            },
            execution: { language: "rust", run_cmd: ["./pose_node"] },
        }"#;
        let error = parse_error(json5).to_string();
        assert!(
            error.contains(
                "interfaces.topics.emits[0].message_format.pose: field `capture_indices`: \
                 `$optional` is not supported on array items"
            ),
            "got: {error}"
        );
    }

    #[test]
    fn test_parse_container_config() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "container_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                container: {
                    def_file: "apptainer.def",
                },
            },
        }"#;
        let config = NodeConfigParser::from_content(json5).unwrap();
        assert!(config.execution.run_cmd.is_none());
        assert_eq!(container(&config).def_file, "apptainer.def");
    }

    #[test]
    fn test_process_and_container_conflict() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "bad_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                run_cmd: ["./bin"],
                container: {
                    def_file: "apptainer.def",
                },
            },
        }"#;
        assert_matches!(
            parse_error(json5),
            ParsingError::ProcessAndContainerConflict
        );
    }

    #[test]
    fn test_no_process_or_container() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "bare_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
            },
        }"#;
        assert_matches!(parse_error(json5), ParsingError::NoProcessOrContainer);
    }

    #[test]
    fn test_duplicate_link_id_within_nodes_rejected() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "dup_node",
                tag: "v1",
                description: ["A test node."],
                depends_on: {
                    nodes: [
                        { name: "alpha", tag: "v1", link_id: "shared" },
                        { name: "beta",  tag: "v1", link_id: "shared" },
                    ],
                },
            },
            execution: {
                language: "rust",
                run_cmd: ["./bin"],
            },
        }"#;
        let error = parse_error(json5);
        assert_matches!(
                &error,
                ParsingError::DuplicateLinkId(id) if id == "shared",
            "expected DuplicateLinkId(\"shared\"), got: {error:?}"
        );
    }

    #[test]
    fn test_duplicate_link_id_across_nodes_and_contracts_rejected() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "dup_node",
                tag: "v1",
                description: ["A test node."],
                depends_on: {
                    nodes: [
                        { name: "alpha", tag: "v1", link_id: "shared" },
                    ],
                    contracts: [
                        { name: "depth_camera", tag: "v1", link_id: "shared" },
                    ],
                },
            },
            execution: {
                language: "rust",
                run_cmd: ["./bin"],
            },
        }"#;
        let error = parse_error(json5);
        assert_matches!(
                &error,
                ParsingError::DuplicateLinkId(id) if id == "shared",
            "expected DuplicateLinkId(\"shared\") across nodes+contracts, got: {error:?}"
        );
    }

    #[test]
    fn test_unique_link_ids_parse_ok() {
        // Same (name, tag) repeated under distinct link_ids must parse.
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "openarm01_backbone",
                tag: "v1",
                description: ["A test node."],
                depends_on: {
                    nodes: [
                        { name: "depth_camera", tag: "v1", link_id: "wrist_left_camera" },
                        { name: "depth_camera", tag: "v1", link_id: "wrist_right_camera" },
                        { name: "depth_camera", tag: "v1", link_id: "torso_camera" },
                    ],
                },
            },
            interfaces: {
                topics: {
                    consumes: [
                        { link_id: "wrist_left_camera",  name: "video_stream" },
                        { link_id: "wrist_right_camera", name: "video_stream" },
                        { link_id: "torso_camera",       name: "video_stream" },
                    ],
                },
            },
            execution: {
                language: "rust",
                build_cmd: ["cargo", "build", "--release"],
                run_cmd: ["./target/release/backbone"],
            },
        }"#;
        let config =
            NodeConfigParser::from_content(json5).expect("distinct link_ids should parse cleanly");
        let deps = config
            .manifest
            .depends_on
            .expect("depends_on should be set");
        assert_eq!(deps.nodes.len(), 3);
    }

    #[test]
    fn test_dependency_entry_with_from_any_rejected() {
        // A dependency slot receives only from the producers the launcher
        // binds to it, so the schema has no `from_any` flag, and a manifest
        // that carries one fails as an unknown field instead of parsing.
        for deps_block in [
            r#"nodes: [{ name: "alpha", tag: "v1", link_id: "a", from_any: true }]"#,
            r#"contracts: [{ name: "beta", tag: "v1", link_id: "b", from_any: true }]"#,
        ] {
            let json5 = format!(
                r#"{{
                peppy_schema: "node/v1",
                manifest: {{
                    name: "stale_node",
                    tag: "v1",
                    description: ["A test node."],
                    depends_on: {{ {deps_block} }},
                }},
                execution: {{
                    language: "rust",
                    run_cmd: ["./bin"],
                }},
            }}"#
            );
            let result = NodeConfigParser::from_content(&json5);
            assert!(
                result.is_err(),
                "`from_any` must be rejected as an unknown field in: {deps_block}"
            );
        }
    }

    #[test]
    fn test_pairing_dependency_parses_with_defaults() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "robot_arm",
                tag: "v1",
                description: ["A test node."],
                depends_on: {
                    pairings: [
                        { name: "arm_link", tag: "v1", role: "arm", link_id: "controller" },
                    ],
                },
            },
            execution: {
                language: "rust",
                run_cmd: ["./bin"],
            },
        }"#;
        let config = NodeConfigParser::from_content(json5).unwrap();
        let deps = config.manifest.depends_on.unwrap();
        assert_eq!(deps.pairings.len(), 1);
        let pairing = &deps.pairings[0];
        assert_eq!(pairing.name.as_str(), "arm_link");
        assert_eq!(pairing.role, "arm");
        assert_eq!(pairing.link_id, "controller");
        assert!(pairing.sha256.is_none());
    }

    #[test]
    fn test_same_pairing_twice_under_distinct_link_ids_parses() {
        // The two-arm commander shape: one pairing contract, two slots.
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "two_arm_commander",
                tag: "v1",
                description: ["A test node."],
                depends_on: {
                    pairings: [
                        { name: "arm_link", tag: "v1", role: "controller", link_id: "left_arm" },
                        { name: "arm_link", tag: "v1", role: "controller", link_id: "right_arm" },
                    ],
                },
            },
            execution: {
                language: "rust",
                run_cmd: ["./bin"],
            },
        }"#;
        let config = NodeConfigParser::from_content(json5).unwrap();
        assert_eq!(config.manifest.depends_on.unwrap().pairings.len(), 2);
    }

    #[test]
    fn observer_slot_consumed_in_topics_parses() {
        // The recorder observes the arm role and taps one of its topics,
        // declared under interfaces.topics.consumes keyed by the slot link_id.
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "lerobot_recorder",
                tag: "v1",
                description: ["A test node."],
                depends_on: {
                    pairing_observers: [
                        { name: "arm_link", tag: "v1", role: "arm", link_id: "observed_arm" },
                    ],
                },
            },
            interfaces: {
                topics: {
                    consumes: [
                        { link_id: "observed_arm", name: "joint_states" },
                    ],
                },
            },
            execution: { language: "rust", run_cmd: ["./bin"] },
        }"#;
        let config = NodeConfigParser::from_content(json5).expect("observer node should parse");
        let deps = config.manifest.depends_on.unwrap();
        let observed = &deps.pairing_observers[0];
        assert_eq!(observed.role, "arm");
        assert_eq!(observed.link_id, "observed_arm");
    }

    #[test]
    fn observer_slot_never_consumed_is_rejected() {
        // An observer that resolves a source but taps no topic is always a
        // mistake, so a slot with no matching consumes entry is rejected.
        // (A participant may legitimately consume nothing.)
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "lerobot_recorder",
                tag: "v1",
                description: ["A test node."],
                depends_on: {
                    pairing_observers: [
                        { name: "arm_link", tag: "v1", role: "arm", link_id: "observed_arm" },
                    ],
                },
            },
            execution: { language: "rust", run_cmd: ["./bin"] },
        }"#;
        let err = parse_error(json5);
        assert_matches!(
                &err,
                ParsingError::ObserverLinkNeverConsumed { link_id } if link_id == "observed_arm",
            "expected ObserverLinkNeverConsumed(\"observed_arm\"), got: {err:?}"
        );
    }

    #[test]
    fn observer_slot_in_topics_emits_is_rejected() {
        // An observer plays no role and emits nothing, which is knowable from
        // the manifest alone, so a topics.emits entry naming an observer slot
        // is rejected at parse time even when the slot is consumed correctly.
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "lerobot_recorder",
                tag: "v1",
                description: ["A test node."],
                depends_on: {
                    pairing_observers: [
                        { name: "arm_link", tag: "v1", role: "arm", link_id: "observed_arm" },
                    ],
                },
            },
            interfaces: {
                topics: {
                    consumes: [
                        { link_id: "observed_arm", name: "joint_states" },
                    ],
                    emits: [
                        { link_id: "observed_arm", name: "joint_states" },
                    ],
                },
            },
            execution: { language: "rust", run_cmd: ["./bin"] },
        }"#;
        let err = parse_error(json5);
        assert_matches!(
                &err,
                ParsingError::EmitsOnObserverSlot { link_id } if link_id == "observed_arm",
            "expected EmitsOnObserverSlot(\"observed_arm\"), got: {err:?}"
        );
    }

    #[test]
    fn test_duplicate_link_id_across_contracts_and_pairings_rejected() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "dup_node",
                tag: "v1",
                description: ["A test node."],
                depends_on: {
                    contracts: [
                        { name: "depth_camera", tag: "v1", link_id: "shared" },
                    ],
                    pairings: [
                        { name: "arm_link", tag: "v1", role: "arm", link_id: "shared" },
                    ],
                },
            },
            execution: {
                language: "rust",
                run_cmd: ["./bin"],
            },
        }"#;
        let error = parse_error(json5);
        assert_matches!(
                &error,
                ParsingError::DuplicateLinkId(id) if id == "shared",
            "expected DuplicateLinkId(\"shared\") across contracts+pairings, got: {error:?}"
        );
    }

    #[test]
    fn test_pairing_link_id_with_at_sign_rejected_as_wire_unsafe() {
        // Node/contract link_ids never travel the wire, but a pairing slot
        // link_id is stamped into publish keyexprs, so wire-unsafe characters
        // must be rejected at parse time.
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "bad_pairing_node",
                tag: "v1",
                description: ["A test node."],
                depends_on: {
                    pairings: [
                        { name: "arm_link", tag: "v1", role: "arm", link_id: "ctrl@home" },
                    ],
                },
            },
            execution: {
                language: "rust",
                run_cmd: ["./bin"],
            },
        }"#;
        let error = parse_error(json5);
        assert_matches!(
            &error,
            ParsingError::PairingLinkIdReservedChar { link_id, reserved: '@' }
                if link_id == "ctrl@home",
            "expected PairingLinkIdReservedChar for \"ctrl@home\", got: {error:?}"
        );
        assert_eq!(
            error.to_string(),
            "Pairing link_id `ctrl@home` in manifest.depends_on.pairings or \
             manifest.depends_on.pairing_observers holds `@`, which the producer-side link_id \
             segment on the wire cannot hold: write the link_id without any of `/@*$#?`"
        );
    }

    #[test]
    fn test_pairing_link_id_keyexpr_wildcards_rejected() {
        // Like the `_` sentinel below, bare `*` / `**` are caught by the
        // field deserializer's alphanumeric rule before the wire-safety
        // check; the parse must fail one way or another.
        for wildcard in ["*", "**"] {
            let json5 = format!(
                r#"{{
                peppy_schema: "node/v1",
                manifest: {{
                    name: "bad_pairing_node",
                    tag: "v1",
                    description: ["A test node."],
                    depends_on: {{
                        pairings: [
                            {{ name: "arm_link", tag: "v1", role: "arm", link_id: "{wildcard}" }},
                        ],
                    }},
                }},
                execution: {{
                    language: "rust",
                    run_cmd: ["./bin"],
                }},
            }}"#
            );
            assert!(
                NodeConfigParser::from_content(&json5).is_err(),
                "pairing link_id {wildcard:?} must fail parse"
            );
        }
    }

    #[test]
    fn test_pairing_link_id_sentinel_rejected() {
        // The bare `_` sentinel never reaches the wire-safety check (the field
        // deserializer's alphanumeric rule rejects it first), but it must fail
        // parse one way or another.
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "bad_pairing_node",
                tag: "v1",
                description: ["A test node."],
                depends_on: {
                    pairings: [
                        { name: "arm_link", tag: "v1", role: "arm", link_id: "_" },
                    ],
                },
            },
            execution: {
                language: "rust",
                run_cmd: ["./bin"],
            },
        }"#;
        NodeConfigParser::from_content(json5).unwrap_err();
    }

    #[test]
    fn test_pairing_entry_with_unknown_field_rejected() {
        // Pairing entries are deny_unknown_fields; a stray key must not
        // silently pass.
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "bad_pairing_node",
                tag: "v1",
                description: ["A test node."],
                depends_on: {
                    pairings: [
                        { name: "arm_link", tag: "v1", role: "arm", link_id: "controller", extra: true },
                    ],
                },
            },
            execution: {
                language: "rust",
                run_cmd: ["./bin"],
            },
        }"#;
        NodeConfigParser::from_content(json5).unwrap_err();
    }

    #[test]
    fn test_empty_run_cmd() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "empty_cmd_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                run_cmd: [],
            },
        }"#;
        assert_matches!(parse_error(json5), ParsingError::EmptyRunCmd);
    }

    /// Top-level system directories (e.g. `/tmp`) are blocked as mount sources
    /// because Lima 2.0+ rejects them as guest mount points and binding an
    /// entire system directory into a container is almost always a mistake.
    /// Users should mount a subdirectory instead (e.g. `/tmp/my_app`).
    #[test]
    fn test_container_config_rejects_system_path_mount() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "bad_mount_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                container: {
                    def_file: "apptainer.def",
                    mount_paths: ["/tmp:/tmp:rw"],
                },
            },
        }"#;
        let error = parse_error(json5);
        assert_matches!(
            &error,
            ParsingError::InvalidMountPath(_, _),
            "expected InvalidMountPath error, got: {error:?}"
        );
    }

    /// macOS exposes `/private/tmp`, `/private/var`, etc. as aliases for
    /// `/tmp`, `/var`, etc. The validation strips the `/private` prefix so
    /// these paths are caught by the same blocked-mount-source check.
    #[test]
    fn test_container_config_rejects_private_system_path_mount() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "bad_mount_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                container: {
                    def_file: "apptainer.def",
                    mount_paths: ["/private/tmp:/tmp:rw"],
                },
            },
        }"#;
        let error = parse_error(json5);
        assert_matches!(
            &error,
            ParsingError::InvalidMountPath(_, _),
            "expected InvalidMountPath error for /private/tmp, got: {error:?}"
        );
    }

    #[test]
    fn test_container_config_accepts_subdirectory_mount() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "good_mount_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                container: {
                    def_file: "apptainer.def",
                    mount_paths: ["/tmp/my_app_data:/tmp/my_app_data:rw"],
                },
            },
        }"#;
        let config =
            NodeConfigParser::from_content(json5).expect("subdirectory mount should be accepted");
        assert_eq!(
            container(&config).mount_paths.as_deref().unwrap(),
            &["/tmp/my_app_data:/tmp/my_app_data:rw"]
        );
    }

    #[test]
    fn test_container_config_accepts_no_mount_paths() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "no_mount_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                container: {
                    def_file: "apptainer.def",
                },
            },
        }"#;
        let config = NodeConfigParser::from_content(json5).expect("no mount_paths should be valid");
        assert!(container(&config).mount_paths.is_none());
    }

    // NOTE: These parse-time tests assert the raw `${parameters:...}` template
    // strings. Actual substitution with concrete argument values happens at
    // runtime in `resolve_mount_path_parameters()` (core-node-internal), which
    // has its own test coverage.
    #[test]
    fn test_container_mount_path_with_parameter_ref() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "camera_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                parameters: {
                    device_path: "string",
                },
                container: {
                    def_file: "apptainer.def",
                    mount_paths: ["${parameters:device_path}:/dev/video0:rw"],
                },
            },
        }"#;
        let config = NodeConfigParser::from_content(json5)
            .expect("parameter ref in mount path should parse");
        assert_eq!(
            container(&config).mount_paths.as_deref().unwrap(),
            &["${parameters:device_path}:/dev/video0:rw"]
        );
    }

    #[test]
    fn test_container_mount_path_with_nested_parameter_ref() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "camera_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                parameters: {
                    video: {
                        device_path: "string",
                        frame_rate: "u16",
                    },
                },
                container: {
                    def_file: "apptainer.def",
                    mount_paths: ["${parameters:video.device_path}:/dev/video0:rw"],
                },
            },
        }"#;
        let config = NodeConfigParser::from_content(json5)
            .expect("nested parameter ref in mount path should parse");
        assert_eq!(
            container(&config).mount_paths.as_deref().unwrap(),
            &["${parameters:video.device_path}:/dev/video0:rw"]
        );
    }

    #[test]
    fn test_container_mount_path_rejects_unknown_parameter_ref() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "bad_ref_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                parameters: {
                    device_path: "string",
                },
                container: {
                    def_file: "apptainer.def",
                    mount_paths: ["${parameters:nonexistent}:/data:rw"],
                },
            },
        }"#;
        let error = parse_error(json5);
        assert_matches!(
                &error,
                ParsingError::InvalidMountPathParameterRef(ref_path, _)
                    if ref_path == "nonexistent",
            "expected InvalidMountPathParameterRef error, got: {error:?}"
        );
    }

    #[test]
    fn test_container_mount_path_rejects_non_string_parameter_ref() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "bad_type_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                parameters: {
                    frame_rate: "u16",
                },
                container: {
                    def_file: "apptainer.def",
                    mount_paths: ["${parameters:frame_rate}:/data:rw"],
                },
            },
        }"#;
        let error = parse_error(json5);
        assert_matches!(
                &error,
                ParsingError::InvalidMountPathParameterRef(ref_path, reason)
                    if ref_path == "frame_rate" && reason.contains("string"),
            "expected InvalidMountPathParameterRef error about string type, got: {error:?}"
        );
    }

    #[test]
    fn test_container_mount_path_skips_blocked_check_for_parameter_ref() {
        // A mount path whose source is a parameter reference should NOT be rejected
        // at parse time, even though the resolved value might be a blocked path.
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "dynamic_mount_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                parameters: {
                    path: "string",
                },
                container: {
                    def_file: "apptainer.def",
                    mount_paths: ["${parameters:path}:/container/data:rw"],
                },
            },
        }"#;
        let config = NodeConfigParser::from_content(json5)
            .expect("parameter ref source should skip blocked-path check at parse time");
        assert_eq!(
            container(&config).mount_paths.as_deref().unwrap(),
            &["${parameters:path}:/container/data:rw"]
        );
    }

    #[test]
    fn test_container_config_extra_args_default_to_none() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "container_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                container: {
                    def_file: "apptainer.def",
                },
            },
        }"#;
        let config = NodeConfigParser::from_content(json5).unwrap();
        assert!(container(&config).apptainer_build_extra_args.is_none());
        assert!(container(&config).apptainer_run_extra_args.is_none());
        assert!(container(&config).lima_shell_extra_args.is_none());
    }

    #[test]
    fn test_container_config_parses_extra_args() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "container_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                container: {
                    def_file: "apptainer.def",
                    apptainer_build_extra_args: ["--no-setgroups", "--force"],
                    apptainer_run_extra_args: ["--no-setgroups"],
                    lima_shell_extra_args: ["--timeout", "30"],
                },
            },
        }"#;
        let config = NodeConfigParser::from_content(json5).unwrap();
        let c = container(&config);
        assert_eq!(
            c.apptainer_build_extra_args.as_deref().unwrap(),
            &["--no-setgroups", "--force"]
        );
        assert_eq!(
            c.apptainer_run_extra_args.as_deref().unwrap(),
            &["--no-setgroups"]
        );
        assert_eq!(
            c.lima_shell_extra_args.as_deref().unwrap(),
            &["--timeout", "30"]
        );
    }

    #[test]
    fn test_container_config_parses_empty_extra_args() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "container_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                container: {
                    def_file: "apptainer.def",
                    apptainer_build_extra_args: [],
                    apptainer_run_extra_args: [],
                    lima_shell_extra_args: [],
                },
            },
        }"#;
        let config = NodeConfigParser::from_content(json5).unwrap();
        let c = container(&config);
        assert_eq!(c.apptainer_build_extra_args.as_deref(), Some([].as_slice()));
        assert_eq!(c.apptainer_run_extra_args.as_deref(), Some([].as_slice()));
        assert_eq!(c.lima_shell_extra_args.as_deref(), Some([].as_slice()));
    }

    /// A container node gets the paths of the host through `mount_paths`
    /// alone, which keep the data root of peppy out of the container.
    #[test]
    fn a_run_flag_that_binds_a_path_of_the_host_does_not_parse() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "container_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                container: {
                    def_file: "apptainer.def",
                    apptainer_run_extra_args: ["--nv", "--bind", "~/.peppy:/mnt/stolen"],
                },
            },
        }"#;
        let error = parse_error(json5).to_string();
        assert!(
            error.contains("`apptainer_run_extra_args` cannot hold `--bind`"),
            "{error}"
        );
        assert!(error.contains("mount_paths"), "{error}");
    }

    /// A manifest with the given `execution.endpoints` body, the rest minimal.
    fn config_with_endpoints(endpoints: &str) -> String {
        format!(
            r#"{{
                peppy_schema: "node/v1",
                manifest: {{ name: "panel_node", tag: "v1", description: ["A test node."] }},
                execution: {{
                    language: "rust",
                    run_cmd: ["./bin"],
                    endpoints: {endpoints},
                }},
            }}"#
        )
    }

    #[test]
    fn endpoints_parse_with_one_and_with_several_labels() {
        let one = NodeConfigParser::from_content(&config_with_endpoints(
            r#"{ panel: { kind: "page", description: "The operator panel." } }"#,
        ))
        .expect("one endpoint parses");
        let panel = one
            .execution
            .endpoints
            .get("panel")
            .expect("the declared label");
        assert_eq!(panel.kind, EndpointKind::Page);
        assert_eq!(panel.description, "The operator panel.");

        let several = NodeConfigParser::from_content(&config_with_endpoints(
            r#"{
                viewer: { kind: "page", description: "The viewer page." },
                camera_v1: { kind: "mcp", description: "The camera exposure." },
                panel2: { kind: "page", description: "A second panel." },
            }"#,
        ))
        .expect("several endpoints parse");
        let labels: Vec<&str> = several
            .execution
            .endpoints
            .keys()
            .map(EndpointLabel::as_str)
            .collect();
        assert_eq!(labels, ["camera_v1", "panel2", "viewer"]);
        assert_eq!(
            several.execution.endpoints["camera_v1"].kind,
            EndpointKind::Mcp
        );
    }

    #[test]
    fn endpoints_absent_parse_as_empty() {
        let config = NodeConfigParser::from_content(
            r#"{
                peppy_schema: "node/v1",
                manifest: { name: "plain_node", tag: "v1", description: ["A test node."] },
                execution: { language: "rust", run_cmd: ["./bin"] },
            }"#,
        )
        .expect("a manifest without endpoints parses");
        assert!(config.execution.endpoints.is_empty());
    }

    #[test]
    fn an_invalid_endpoint_label_is_refused_naming_it() {
        for label in ["Panel", "1panel", "pa-nel", ""] {
            let json5 = config_with_endpoints(&format!(
                r#"{{ "{label}": {{ kind: "page", description: "A page." }} }}"#
            ));
            let error = parse_error(&json5);
            match &error {
                ParsingError::InvalidEndpointLabel { label: named } => {
                    assert_eq!(named, label);
                }
                other => panic!("label `{label}`: expected InvalidEndpointLabel, got {other:?}"),
            }
            assert!(
                error.to_string().contains(&format!("`{label}`")),
                "the message names the label: {error}"
            );
        }
    }

    #[test]
    fn both_endpoint_kinds_parse() {
        let config = NodeConfigParser::from_content(&config_with_endpoints(
            r#"{
                page_one: { kind: "page", description: "A page." },
                mcp_one: { kind: "mcp", description: "An MCP endpoint." },
            }"#,
        ))
        .expect("both kinds parse");
        assert_eq!(
            config.execution.endpoints["page_one"].kind,
            EndpointKind::Page
        );
        assert_eq!(
            config.execution.endpoints["mcp_one"].kind,
            EndpointKind::Mcp
        );
    }

    #[test]
    fn a_missing_or_unknown_endpoint_kind_is_refused_naming_the_label_and_the_kinds() {
        let cases = [
            (r#"{ panel: { description: "A page." } }"#, ""),
            (
                r#"{ panel: { kind: "web", description: "A page." } }"#,
                "web",
            ),
            (
                r#"{ panel: { kind: "MCP", description: "A page." } }"#,
                "MCP",
            ),
            (r#"{ panel: { kind: "", description: "A page." } }"#, ""),
        ];
        for (endpoints, expected_kind) in cases {
            let error = parse_error(&config_with_endpoints(endpoints));
            match &error {
                ParsingError::InvalidEndpointKind { label, kind } => {
                    assert_eq!(label, "panel");
                    assert_eq!(kind, expected_kind);
                }
                other => panic!("{endpoints}: expected InvalidEndpointKind, got {other:?}"),
            }
            let message = error.to_string();
            assert!(message.contains("`panel`"), "names the label: {message}");
            assert!(
                message.contains("`page`") && message.contains("`mcp`"),
                "lists both kinds: {message}"
            );
        }
    }

    #[test]
    fn a_missing_or_empty_endpoint_description_is_refused_naming_the_label() {
        for endpoints in [
            r#"{ viewer: { kind: "page" } }"#,
            r#"{ viewer: { kind: "page", description: "" } }"#,
            r#"{ viewer: { kind: "page", description: "   " } }"#,
        ] {
            let error = parse_error(&config_with_endpoints(endpoints));
            match &error {
                ParsingError::EmptyEndpointDescription { label } => {
                    assert_eq!(label, "viewer");
                }
                other => panic!("{endpoints}: expected EmptyEndpointDescription, got {other:?}"),
            }
            assert!(
                error.to_string().contains("`viewer`"),
                "names the label: {error}"
            );
        }
    }

    #[test]
    fn an_unknown_key_in_an_endpoint_declaration_is_refused() {
        let error = NodeConfigParser::from_content(&config_with_endpoints(
            r#"{ panel: { kind: "page", description: "A page.", port: 8765 } }"#,
        ))
        .expect_err("an unknown key must be refused");
        assert!(
            error.to_string().contains("port"),
            "the refusal names the stray key: {error}"
        );
    }

    #[test]
    fn execution_round_trips_through_serde_with_endpoints() {
        let config = NodeConfigParser::from_content(&config_with_endpoints(
            r#"{
                panel: { kind: "page", description: "The operator panel." },
                camera_v1: { kind: "mcp", description: "The camera exposure." },
            }"#,
        ))
        .expect("parses");
        let json = serde_json::to_string(&config.execution).expect("serializes");
        assert!(
            json.contains(r#""endpoints":{"camera_v1":{"kind":"mcp","description":"The camera exposure."},"panel":{"kind":"page","description":"The operator panel."}}"#),
            "{json}"
        );
        let restored: Execution = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(restored.endpoints, config.execution.endpoints);

        let plain: Execution = serde_json::from_str(r#"{"language":"rust","run_cmd":["./bin"]}"#)
            .expect("deserializes");
        assert!(plain.endpoints.is_empty());
        assert!(
            !serde_json::to_string(&plain)
                .expect("serializes")
                .contains("endpoints"),
            "an empty declaration set stays off the wire"
        );
    }

    /// A manifest whose `execution` block holds `setup_key`, a line such as
    /// `setup_timeout_secs: 180,` or nothing.
    fn config_with_setup_key(setup_key: &str) -> String {
        format!(
            r#"{{
                peppy_schema: "node/v1",
                manifest: {{ name: "robot_initializer", tag: "v1", description: ["A test node."] }},
                execution: {{
                    language: "rust",
                    run_cmd: ["./bin"],
                    {setup_key}
                }},
            }}"#
        )
    }

    #[test]
    fn a_declared_setup_budget_is_the_setup_budget_of_the_node() {
        for secs in [1, 180, 540] {
            let config = NodeConfigParser::from_content(&config_with_setup_key(&format!(
                "setup_timeout_secs: {secs},"
            )))
            .expect("a budget in range parses");
            let declared = SetupTimeout::from_secs(secs).expect("in range");
            assert_eq!(config.execution.setup_timeout_secs, Some(declared));
            assert_eq!(config.execution.setup_timeout(), declared);
        }
    }

    #[test]
    fn a_node_without_a_setup_budget_gets_the_default_setup_budget() {
        let config = NodeConfigParser::from_content(&config_with_setup_key(""))
            .expect("the manifest parses");
        assert_eq!(config.execution.setup_timeout_secs, None);
        assert_eq!(config.execution.setup_timeout(), SetupTimeout::DEFAULT);
        assert_eq!(config.execution.setup_timeout().as_secs(), 15);
    }

    #[test]
    fn a_setup_budget_outside_the_range_is_refused_with_the_key_and_the_range() {
        for (written, shown) in [
            ("0", "0"),
            ("541", "541"),
            ("-5", "-5"),
            ("2.5", "2.5"),
            ("\"180\"", "\"180\""),
        ] {
            let error = parse_error(&config_with_setup_key(&format!(
                "setup_timeout_secs: {written},"
            )));
            assert_matches!(
                    &error,
                    ParsingError::SetupTimeoutOutOfRange { written: refused } if refused == shown,
                "{written}: {error:?}"
            );
            assert_eq!(
                error.to_string(),
                format!(
                    "Node config `execution.setup_timeout_secs` is {shown}; the setup budget \
                     is a whole number of seconds from 1 to 540"
                )
            );
        }
    }

    /// The serialized manifest holds the key only when the node declares it,
    /// so the fingerprint of a manifest without the key does not change.
    #[test]
    fn the_setup_budget_is_serialized_only_when_declared() {
        let declared =
            NodeConfigParser::from_content(&config_with_setup_key("setup_timeout_secs: 180,"))
                .expect("parses");
        let json = serde_json::to_string(&declared.execution).expect("serializes");
        assert!(json.contains(r#""setup_timeout_secs":180"#), "{json}");
        let restored: Execution = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(
            restored.setup_timeout_secs,
            declared.execution.setup_timeout_secs
        );

        let undeclared =
            NodeConfigParser::from_content(&config_with_setup_key("")).expect("parses");
        let json = serde_json::to_string(&undeclared.execution).expect("serializes");
        assert!(!json.contains("setup_timeout_secs"), "{json}");
    }

    /// A node asks for the codec API with `execution.codec_api: true`; a
    /// node that writes nothing does not ask, and its serialized manifest
    /// has no key, so its fingerprint does not change.
    #[test]
    fn a_node_asks_for_the_codec_api_in_its_execution_block() {
        let asking = NodeConfigParser::from_content(&config_with_setup_key("codec_api: true,"))
            .expect("parses");
        assert!(asking.execution.codec_api);
        let json = serde_json::to_string(&asking.execution).expect("serializes");
        assert!(json.contains(r#""codec_api":true"#), "{json}");
        let restored: Execution = serde_json::from_str(&json).expect("deserializes");
        assert!(restored.codec_api);

        for written in ["", "codec_api: false,"] {
            let silent =
                NodeConfigParser::from_content(&config_with_setup_key(written)).expect("parses");
            assert!(!silent.execution.codec_api, "{written}");
            let json = serde_json::to_string(&silent.execution).expect("serializes");
            assert!(!json.contains("codec_api"), "{written}: {json}");
        }

        let error = parse_error(&config_with_setup_key(r#"codec_api: "yes","#));
        assert!(error.to_string().contains("codec_api"), "{error}");
    }

    #[test]
    fn test_parse_config_execution_without_language_rejected() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "test_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                run_cmd: ["./bin"],
            },
        }"#;
        assert_matches!(parse_error(json5), ParsingError::MissingExecutionLanguage);
    }

    #[test]
    fn test_node_error_message_includes_field_path() {
        // run_cmd should be an array, not a map
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "test_node",
                tag: "v1",
                description: ["A test node."],
            },
            execution: {
                language: "rust",
                run_cmd: { wrong: "type" },
            },
        }"#;
        let ParsingError::CannotParseConfig(msg) = parse_error(json5) else {
            panic!("expected CannotParseConfig error");
        };
        assert!(
            msg.contains("execution.run_cmd"),
            "error should include field path, got: {msg}"
        );
    }

    #[test]
    fn load_standalone_returns_resolved_config() {
        let tmp = NamedTempFile::new().unwrap();
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: { name: "my_node", tag: "v1", description: ["A test node."] },
            execution: { language: "rust", run_cmd: ["./target/debug/my_node"] },
        }"#;
        std::fs::write(tmp.path(), json5).unwrap();

        let node_config =
            load_standalone_node_config(tmp.path()).expect("config should load cleanly");
        assert_eq!(node_config.manifest.name.as_str(), "my_node");
        assert_eq!(
            node_config.execution.run_cmd.as_deref(),
            Some(["./target/debug/my_node".to_string()].as_slice())
        );
    }

    /// Exhaustive destructuring of [`NodeConfig`]: a new field fails to
    /// compile here, so its author decides how the field is handled.
    #[test]
    fn node_config_field_set_is_complete() {
        let tmp = NamedTempFile::new().unwrap();
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: { name: "my_node", tag: "v1", description: ["A test node."] },
            execution: { language: "rust", run_cmd: ["./target/debug/my_node"] },
        }"#;
        std::fs::write(tmp.path(), json5).unwrap();

        let merged = load_standalone_node_config(tmp.path()).unwrap();

        // Exhaustive destructuring: a new field fails compilation here.
        let NodeConfig {
            peppy_schema,
            manifest,
            interfaces,
            execution,
            framework,
        } = merged;

        assert_eq!(peppy_schema, crate::schema::PeppySchema::NodeV1);
        assert_eq!(manifest.name.as_str(), "my_node");
        assert_eq!(manifest.tag, "v1");
        assert_eq!(interfaces, Interfaces::default());
        assert_eq!(framework, crate::node::NodeFramework::default());
        assert_eq!(
            execution.run_cmd.as_deref(),
            Some(["./target/debug/my_node".to_string()].as_slice())
        );
    }

    // ─── manifest.implements + produced-entry Tier A validation ─────────────

    /// Wraps an implements list + interfaces block in a minimal node config.
    fn node_with(implements: &str, interfaces: &str) -> String {
        format!(
            r#"{{
            peppy_schema: "node/v1",
            manifest: {{
                name: "camera_node",
                tag: "v1",
                description: ["A test node."],
                implements: [{implements}],
            }},
            interfaces: {interfaces},
            execution: {{
                language: "rust",
                run_cmd: ["./bin"],
            }},
        }}"#
        )
    }

    #[test]
    fn test_implements_with_full_coverage_entries_parses() {
        let json5 = node_with(
            r#"{ name: "uvc_camera", tag: "v1", link_id: "cam" }"#,
            r#"{
                topics: { emits: [{ link_id: "cam", name: "video_stream" }] },
                services: { exposes: [{ link_id: "cam", name: "video_stream_info" }] },
            }"#,
        );
        let config = NodeConfigParser::from_content(&json5).expect("should parse");
        assert_eq!(config.manifest.implements.len(), 1);
        assert_eq!(config.manifest.implements[0].link_id, "cam");
    }

    #[test]
    fn test_conforms_to_in_interfaces_rejected_as_unknown_field() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: { name: "old_node", tag: "v1", description: ["A test node."] },
            interfaces: {
                conforms_to: [{ name: "uvc_camera", tag: "v1" }],
            },
            execution: { language: "rust", run_cmd: ["./bin"] },
        }"#;
        let ParsingError::CannotParseConfig(msg) = parse_error(json5) else {
            panic!("expected plain serde unknown-field rejection");
        };
        assert!(
            msg.contains("conforms_to"),
            "error should name the unknown field, got: {msg}"
        );
    }

    fn implements_of(entries: &str) -> Vec<ImplementsEntry> {
        NodeConfigParser::from_content(&node_with(entries, r"{}"))
            .expect("the slots parse")
            .manifest
            .implements
    }

    #[test]
    fn one_contract_is_implemented_in_several_slots() {
        let slots = implements_of(
            r#"{ name: "uvc_camera", tag: "v1", link_id: "cam_a" },
               { name: "uvc_camera", tag: "v1", link_id: "cam_b" }"#,
        );
        let link_ids: Vec<&str> = slots.iter().map(|slot| slot.link_id.as_str()).collect();
        assert_eq!(link_ids, ["cam_a", "cam_b"]);
    }

    #[test]
    fn an_implementation_slot_declares_how_many_endpoints_it_offers() {
        let slots = implements_of(
            r#"{ name: "arm", tag: "v1", link_id: "arm" },
               { name: "uvc_camera", tag: "v1", link_id: "cameras", cardinality: "zero_or_more" },
               { name: "lidar", tag: "v1", link_id: "lidars", cardinality: "one_or_more" }"#,
        );
        let declared: Vec<_> = slots
            .iter()
            .map(|slot| (slot.cardinality, slot.has_members()))
            .collect();
        assert_eq!(
            declared,
            [
                (Cardinality::One, false),
                (Cardinality::ZeroOrMore, true),
                (Cardinality::OneOrMore, true),
            ]
        );
    }

    #[test]
    fn an_implementation_slot_is_never_vacant() {
        let error = parse_error(&node_with(
            r#"{ name: "arm", tag: "v1", link_id: "arm", cardinality: "zero_or_one" }"#,
            r"{}",
        ));
        assert!(error.to_string().contains("`zero_or_more`"), "{error}");
    }

    #[test]
    fn the_link_id_of_an_implementation_slot_is_a_name() {
        for link_id in ["left.arm", "left/arm", "left arm", "*", "_"] {
            parse_error(&node_with(
                &format!(r#"{{ name: "arm", tag: "v1", link_id: "{link_id}" }}"#),
                r"{}",
            ));
        }
    }

    #[test]
    fn test_implements_sanitized_tag_collision_rejected() {
        let json5 = node_with(
            r#"{ name: "uvc_camera", tag: "v-1", link_id: "cam_a" },
               { name: "uvc_camera", tag: "v_1", link_id: "cam_b" }"#,
            r"{}",
        );
        let error = parse_error(&json5);
        assert_matches!(
                &error,
                ParsingError::ImplementsTagSanitizationCollision { name, .. }
                    if name == "uvc_camera",
            "expected ImplementsTagSanitizationCollision, got: {error:?}"
        );
    }

    /// A node whose manifest has the `depends_on` that `depends_on` gives
    /// and nothing else of note.
    fn node_depending_on(depends_on: &str) -> String {
        format!(
            r#"{{
            peppy_schema: "node/v1",
            manifest: {{ name: "viewer", tag: "v1", description: ["A test node."], depends_on: {depends_on} }},
            interfaces: {{}},
            execution: {{ language: "rust", run_cmd: ["./bin"] }},
        }}"#
        )
    }

    const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn a_contract_that_two_slots_pin_to_two_sha256_values_is_rejected() {
        let json5 = node_with(
            &format!(r#"{{ name: "uvc_camera", tag: "v1", link_id: "cam", sha256: "{SHA_A}" }}"#),
            r"{}",
        )
        .replace(
            "implements:",
            &format!(
                r#"depends_on: {{ contracts: [
                    {{ name: "uvc_camera", tag: "v1", link_id: "peer", sha256: "{SHA_B}" }}
                ] }},
                implements:"#
            ),
        );
        let error = parse_error(&json5);
        let ParsingError::DocumentPinnedTwice {
            kind,
            name,
            tag,
            first,
            second,
        } = &error
        else {
            panic!("expected DocumentPinnedTwice, got: {error:?}");
        };
        assert_eq!(
            (*kind, name.as_str(), tag.as_str()),
            (DocumentKind::Contract, "uvc_camera", "v1")
        );
        assert_eq!((first.as_str(), second.as_str()), (SHA_A, SHA_B));
    }

    #[test]
    fn a_pairing_that_a_participant_and_an_observer_pin_to_two_sha256_values_is_rejected() {
        let json5 = node_depending_on(&format!(
            r#"{{
                pairings: [{{ name: "arm_link", tag: "v1", role: "controller", link_id: "arm", sha256: "{SHA_A}" }}],
                pairing_observers: [{{ name: "arm_link", tag: "v1", role: "arm", link_id: "watch", sha256: "{SHA_B}" }}],
            }}"#
        ));
        let error = parse_error(&json5);
        assert_matches!(
                &error,
                ParsingError::DocumentPinnedTwice { kind: DocumentKind::Pairing, name, .. }
                    if name == "arm_link",
            "expected DocumentPinnedTwice, got: {error:?}"
        );
    }

    /// Two references agree when their sha256 values name one fingerprint,
    /// whatever the case of the letters. A reference without a sha256, and
    /// a document of another kind with the same name and tag, pin nothing
    /// that the rule compares.
    #[test]
    fn references_that_agree_on_the_content_of_each_document_parse() {
        let upper = SHA_A.to_ascii_uppercase();
        let json5 = node_depending_on(&format!(
            r#"{{
                contracts: [
                    {{ name: "arm_link", tag: "v1", link_id: "a", sha256: "{SHA_A}" }},
                    {{ name: "arm_link", tag: "v1", link_id: "b", sha256: "{upper}" }},
                    {{ name: "arm_link", tag: "v1", link_id: "c" }},
                ],
                pairings: [{{ name: "arm_link", tag: "v1", role: "controller", link_id: "arm", sha256: "{SHA_B}" }}],
            }}"#
        ));
        let config = NodeConfigParser::from_content(&json5).expect("the references agree");
        let references: Vec<_> = config
            .manifest
            .document_references()
            .map(|r| (r.kind, r.sha256))
            .collect();
        assert_eq!(
            references,
            [
                (DocumentKind::Contract, Some(SHA_A)),
                (DocumentKind::Contract, Some(upper.as_str())),
                (DocumentKind::Contract, None),
                (DocumentKind::Pairing, Some(SHA_B)),
            ]
        );
    }

    #[test]
    fn test_implements_link_id_collides_with_depends_on_link_id() {
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "dup_node",
                tag: "v1",
                description: ["A test node."],
                implements: [{ name: "uvc_camera", tag: "v1", link_id: "shared" }],
                depends_on: {
                    nodes: [{ name: "alpha", tag: "v1", link_id: "shared" }],
                },
            },
            execution: { language: "rust", run_cmd: ["./bin"] },
        }"#;
        let error = parse_error(json5);
        assert_matches!(
                &error,
                ParsingError::DuplicateLinkId(id) if id == "shared",
            "expected DuplicateLinkId across implements+depends_on, got: {error:?}"
        );
    }

    /// Wraps a `depends_on` block and an `interfaces` block in a minimal node
    /// config.
    fn node_with_dependency(depends_on: &str, interfaces: &str) -> String {
        format!(
            r#"{{
            peppy_schema: "node/v1",
            manifest: {{
                name: "dependant",
                tag: "v1",
                description: ["A test node."],
                depends_on: {depends_on},
            }},
            interfaces: {interfaces},
            execution: {{ language: "rust", run_cmd: ["./bin"] }},
        }}"#
        )
    }

    #[test]
    fn test_emits_link_id_naming_a_node_slot_rejected() {
        let error = parse_error(&node_with_dependency(
            r#"{ nodes: [{ name: "alpha", tag: "v1", link_id: "dep" }] }"#,
            r#"{ topics: { emits: [{ link_id: "dep", name: "video_stream" }] } }"#,
        ));
        assert_matches!(
                &error,
                ParsingError::EmitsLinkIdNotImplements { link_id, found_in, .. }
                    if link_id == "dep" && found_in == "nodes",
            "expected EmitsLinkIdNotImplements(nodes), got: {error:?}"
        );
    }

    fn slots_of(config: &NodeConfig) -> Vec<WriterSlot<'_>> {
        let depends_on = config.manifest.depends_on.as_ref().expect("depends_on");
        writer_slots(&depends_on.contracts, config.interfaces.emitted_topics()).collect()
    }

    #[test]
    fn a_contract_slot_that_emits_is_a_writer_slot() {
        for (write_access, expected) in [
            ("", WriteAccess::WhileLinked),
            (
                r#", write_access: "while_linked""#,
                WriteAccess::WhileLinked,
            ),
            (r#", write_access: "on_demand""#, WriteAccess::OnDemand),
        ] {
            let config = NodeConfigParser::from_content(&node_with_dependency(
                &format!(
                    r#"{{ contracts: [
                        {{ name: "drive_link", tag: "v1", link_id: "base"{write_access} }},
                        {{ name: "drive_link", tag: "v1", link_id: "watched" }},
                    ] }}"#
                ),
                r#"{ topics: {
                    emits: [{ link_id: "base", name: "drive_commands" }],
                    consumes: [{ link_id: "watched", name: "drive_commands" }],
                } }"#,
            ))
            .expect("a contract slot may emit");
            assert_eq!(
                slots_of(&config),
                [WriterSlot {
                    link_id: "base",
                    contract_name: "drive_link",
                    contract_tag: "v1",
                    write_access: expected,
                }],
                "only the slot that emits writes"
            );
        }
    }

    #[test]
    fn write_access_on_a_slot_that_emits_nothing_is_refused() {
        let error = parse_error(&node_with_dependency(
            r#"{ contracts: [
                { name: "drive_link", tag: "v1", link_id: "base", write_access: "on_demand" },
            ] }"#,
            r#"{ topics: { consumes: [{ link_id: "base", name: "drive_commands" }] } }"#,
        ));
        assert_matches!(
                &error,
                ParsingError::WriteAccessWithoutEmits { link_id } if link_id == "base",
            "expected WriteAccessWithoutEmits, got: {error:?}"
        );
    }

    #[test]
    fn an_unknown_write_access_is_refused() {
        let error = NodeConfigParser::from_content(&node_with_dependency(
            r#"{ contracts: [
                { name: "drive_link", tag: "v1", link_id: "base", write_access: "sometimes" },
            ] }"#,
            r#"{ topics: { emits: [{ link_id: "base", name: "drive_commands" }] } }"#,
        ))
        .expect_err("`sometimes` is no write access");
        assert!(error.to_string().contains("sometimes"), "{error}");
    }

    /// The implementer alone serves the services and actions of a contract.
    #[test]
    fn a_contract_slot_exposes_no_service_and_no_action() {
        for section in ["services", "actions"] {
            let error = parse_error(&node_with_dependency(
                r#"{ contracts: [{ name: "drive_link", tag: "v1", link_id: "base" }] }"#,
                &format!(
                    r#"{{ {section}: {{ exposes: [{{ link_id: "base", name: "stop" }}] }} }}"#
                ),
            ));
            assert_matches!(
                    &error,
                    ParsingError::EmitsLinkIdNotImplements { link_id, found_in, .. }
                        if link_id == "base" && found_in == "contracts",
                "{section}: {error:?}"
            );
        }
    }

    /// Wraps a pairing slot + interfaces block in a minimal node config. The
    /// slot is always `arm_link/v1` under `link_id` `arm`.
    fn node_with_pairing(interfaces: &str) -> String {
        format!(
            r#"{{
            peppy_schema: "node/v1",
            manifest: {{
                name: "arm_controller",
                tag: "v1",
                description: ["A test node."],
                depends_on: {{
                    pairings: [{{ name: "arm_link", tag: "v1", role: "controller", link_id: "arm" }}],
                }},
            }},
            interfaces: {interfaces},
            execution: {{ language: "rust", run_cmd: ["./bin"] }},
        }}"#
        )
    }

    #[test]
    fn test_pairing_link_id_in_topics_emits_parses() {
        let json5 = node_with_pairing(
            r#"{ topics: { emits: [{ link_id: "arm", name: "joint_commands" }] } }"#,
        );
        let config = NodeConfigParser::from_content(&json5).expect("pairing-backed emit parses");
        let emits = config.interfaces.topics.unwrap().emits.unwrap();
        assert_eq!(
            emits[0].link_id(),
            Some("arm"),
            "a pairing slot is a legal emits target"
        );
        assert_eq!(emits[0].name(), "joint_commands");
    }

    #[test]
    fn test_pairing_link_id_in_topics_consumes_parses() {
        let json5 = node_with_pairing(
            r#"{ topics: { consumes: [{ link_id: "arm", name: "joint_states" }] } }"#,
        );
        let config = NodeConfigParser::from_content(&json5).expect("pairing-backed consume parses");
        let consumes = config.interfaces.topics.unwrap().consumes.unwrap();
        assert_eq!(consumes[0].link_id, "arm");
        assert_eq!(consumes[0].name, "joint_states");
    }

    /// A pairing document declares topics only, so its slot may not be named
    /// by a service or action entry in either direction.
    #[test]
    fn test_pairing_link_id_in_service_and_action_exposes_rejected() {
        for (section, interfaces) in [
            (
                "services.exposes",
                r#"{ services: { exposes: [{ link_id: "arm", name: "calibrate" }] } }"#,
            ),
            (
                "actions.exposes",
                r#"{ actions: { exposes: [{ link_id: "arm", name: "home" }] } }"#,
            ),
        ] {
            let error = parse_error(&node_with_pairing(interfaces));
            assert_matches!(
                    &error,
                    ParsingError::EmitsLinkIdNotImplements { section: s, link_id, found_in }
                        if s == section && link_id == "arm" && found_in == "pairings",
                "expected EmitsLinkIdNotImplements({section}) naming depends_on.pairings, got: {error:?}"
            );
        }
    }

    #[test]
    fn test_pairing_backed_entry_with_inline_shape_rejected() {
        for (section, field, interfaces) in [
            (
                "topics.emits",
                "qos_profile",
                r#"{ topics: { emits: [{ link_id: "arm", name: "joint_commands", qos_profile: "reliable" }] } }"#,
            ),
            (
                "topics.emits",
                "message_format",
                r#"{ topics: { emits: [{ link_id: "arm", name: "joint_commands", message_format: { fields: { x: "f64" } } }] } }"#,
            ),
        ] {
            let error = parse_error(&node_with_pairing(interfaces));
            assert_matches!(
                    &error,
                    ParsingError::LinkedEntryWithInlineShape { section: s, field: f, link_id, .. }
                        if s == section && f == field && link_id == "arm",
                "expected LinkedEntryWithInlineShape({field}), got: {error:?}"
            );
        }
    }

    #[test]
    fn test_duplicate_pairing_backed_emit_rejected() {
        let json5 = node_with_pairing(
            r#"{ topics: { emits: [
                { link_id: "arm", name: "joint_commands" },
                { link_id: "arm", name: "joint_commands" },
            ] } }"#,
        );
        let error = parse_error(&json5);
        assert_matches!(
                &error,
                ParsingError::DuplicateInterfaceEntry { key, .. }
                    if key == "arm:joint_commands",
            "expected DuplicateInterfaceEntry, got: {error:?}"
        );
    }

    #[test]
    fn test_emits_link_id_matching_nothing_rejected() {
        let json5 = node_with(
            r#"{ name: "uvc_camera", tag: "v1", link_id: "cam" }"#,
            r#"{ topics: { emits: [{ link_id: "typo", name: "video_stream" }] } }"#,
        );
        let error = parse_error(&json5);
        assert_matches!(
                &error,
                ParsingError::UndeclaredEmitsLinkId { link_id, .. }
                    if link_id == "typo",
            "expected UndeclaredEmitsLinkId, got: {error:?}"
        );
    }

    #[test]
    fn an_implements_slot_consumes_topics_only() {
        let implements = r#"{ name: "drive_link", tag: "v1", link_id: "base" }"#;
        NodeConfigParser::from_content(&node_with(
            implements,
            r#"{
                topics: {
                    emits: [{ link_id: "base", name: "drive_states" }],
                    consumes: [{ link_id: "base", name: "drive_commands" }],
                },
            }"#,
        ))
        .expect("an implementer consumes the topics that the consumers emit");

        for section in ["services", "actions"] {
            let error = parse_error(&node_with(
                implements,
                &format!(
                    r#"{{ {section}: {{ consumes: [{{ link_id: "base", name: "stop" }}] }} }}"#
                ),
            ));
            assert_matches!(
                    &error,
                    ParsingError::ConsumedItemReferencesImplementsLinkId { link_id }
                        if link_id == "base",
                "{section}: {error:?}"
            );
        }
    }

    #[test]
    fn test_duplicate_native_emit_name_rejected() {
        let json5 = node_with(
            "",
            r#"{
                topics: { emits: [
                    { name: "stream", description: "A test topic.", message_format: { x: "f64" } },
                    { name: "stream", description: "A test topic.", message_format: { y: "f64" } },
                ] },
            }"#,
        );
        let error = parse_error(&json5);
        assert_matches!(
                &error,
                ParsingError::DuplicateInterfaceEntry { key, .. }
                    if key == "stream",
            "expected DuplicateInterfaceEntry, got: {error:?}"
        );
    }

    #[test]
    fn test_duplicate_contract_backed_entry_rejected() {
        let json5 = node_with(
            r#"{ name: "uvc_camera", tag: "v1", link_id: "cam" }"#,
            r#"{
                topics: { emits: [
                    { link_id: "cam", name: "video_stream" },
                    { link_id: "cam", name: "video_stream" },
                ] },
            }"#,
        );
        let error = parse_error(&json5);
        assert_matches!(
                &error,
                ParsingError::DuplicateInterfaceEntry { key, .. }
                    if key == "cam:video_stream",
            "expected DuplicateInterfaceEntry, got: {error:?}"
        );
    }

    #[test]
    fn test_native_and_contract_backed_same_name_coexist() {
        // Allowed on the producer: the two are namespaced apart in modules,
        // schema keys, and wire keys, and node-dep consumers resolve only the
        // native one (contract-backed interfaces are consumed via
        // depends_on.contracts).
        let json5 = node_with(
            r#"{ name: "uvc_camera", tag: "v1", link_id: "cam" }"#,
            r#"{
                topics: { emits: [
                    { link_id: "cam", name: "video_stream" },
                    { name: "video_stream", description: "A test topic.", message_format: { x: "f64" } },
                ] },
            }"#,
        );
        NodeConfigParser::from_content(&json5)
            .expect("native + contract-backed same-name coexistence must parse");
    }

    #[test]
    fn test_contract_backed_entry_with_inline_shape_rejected() {
        let json5 = node_with(
            r#"{ name: "uvc_camera", tag: "v1", link_id: "cam" }"#,
            r#"{
                topics: { emits: [
                    { link_id: "cam", name: "video_stream", qos_profile: "sensor_data" },
                ] },
            }"#,
        );
        let error = parse_error(&json5);
        assert_matches!(
                &error,
                ParsingError::LinkedEntryWithInlineShape { field, .. }
                    if field == "qos_profile",
            "expected LinkedEntryWithInlineShape, got: {error:?}"
        );
    }

    /// A node with the parameters `execution_parameters` that emits the
    /// topics `emits`.
    fn node_emitting(execution_parameters: &str, emits: &str) -> String {
        format!(
            r#"{{
            peppy_schema: "node/v1",
            manifest: {{
                name: "arm_driver",
                tag: "v1",
                description: ["A test node."],
                implements: [{{ name: "arm", tag: "v1", link_id: "arm" }}],
            }},
            interfaces: {{ topics: {{ emits: [{emits}] }} }},
            execution: {{
                language: "rust",
                run_cmd: ["./bin"],
                parameters: {execution_parameters},
            }},
        }}"#
        )
    }

    #[test]
    fn a_rate_that_refers_to_a_number_of_the_parameters_parses() {
        let json5 = node_emitting(
            r#"{ state_rate_hz: "u32", video: { fps: { $type: "f64", $default: 30.0 } } }"#,
            r#"
                { link_id: "arm", name: "state", rate_hz: "${parameters:state_rate_hz}" },
                { name: "frames", description: "A test member.", rate_hz: "${parameters:video.fps}" },
                { name: "heartbeat", description: "A test member.", rate_hz: 2 },
            "#,
        );
        let config = NodeConfigParser::from_content(&json5).expect("the rates should parse");
        let rates: Vec<String> = config
            .interfaces
            .emitted_topics()
            .iter()
            .map(|topic| {
                topic
                    .rate_hz()
                    .expect("each topic states a rate")
                    .to_string()
            })
            .collect();
        assert_eq!(
            rates,
            [
                "${parameters:state_rate_hz}",
                "${parameters:video.fps}",
                "2 Hz"
            ]
        );
    }

    #[test]
    fn a_rate_that_refers_to_no_number_of_the_parameters_is_refused() {
        for (emit, topic, parameter, reason) in [
            (
                r#"{ link_id: "arm", name: "state", rate_hz: "${parameters:missing}" }"#,
                "`state` (link_id `arm`)",
                "missing",
                "parameter not found in schema",
            ),
            (
                r#"{ name: "frames", description: "A test member.", rate_hz: "${parameters:label}" }"#,
                "`frames`",
                "label",
                "parameter must be a number, found \"string\"",
            ),
            (
                r#"{ name: "frames", description: "A test member.", rate_hz: "${parameters:video}" }"#,
                "`frames`",
                "video",
                "parameter must be a number, found \"object\"",
            ),
        ] {
            let json5 = node_emitting(r#"{ label: "string", video: { fps: "f64" } }"#, emit);
            let error = parse_error(&json5);
            assert_matches!(
                &error,
                ParsingError::InvalidRateParameterRef { topic: t, parameter: p, reason: r }
                    if t == topic && p == parameter && r == reason,
                "expected InvalidRateParameterRef({parameter}), got: {error:?}"
            );
        }
        let error = parse_error(&node_emitting(
            "{}",
            r#"{ name: "frames", description: "A test member.", rate_hz: "${parameters:fps}" }"#,
        ));
        assert_eq!(
            error.to_string(),
            "Invalid parameter reference `${parameters:fps}` in the `rate_hz` of the emitted \
             topic `frames`: parameter not found in schema"
        );
    }

    /// A message format that writes a field name twice, at its root or in a
    /// nested object, is refused with the path to the object that does.
    #[test]
    fn a_format_field_written_twice_is_refused_where_it_is() {
        for (format, location, column) in [
            (r#"{ x: "u8", x: "string" }"#, "message_format", 108),
            (
                r#"{ pose: { x: "u8", x: "string" } }"#,
                "message_format.pose",
                116,
            ),
        ] {
            let json5 = node_with(
                "",
                &format!(
                    r#"{{ topics: {{ emits: [{{ name: "pose", description: "A test member.", message_format: {format} }}] }} }}"#
                ),
            );
            assert_eq!(
                parse_error(&json5).to_string(),
                format!(
                    "Cannot parse configuration: interfaces.topics.emits[0].{location}: \
                     duplicate object field `x`: write each field name once at line 9 column {column}"
                )
            );
        }
    }

    /// A format field name that the generators cannot name is refused when
    /// the node config parses, saying what to write: the generators write a
    /// leading digit as `_1`, which Cap'n Proto refuses.
    #[test]
    fn a_format_field_name_with_no_letter_first_is_refused() {
        for (format, refusal) in [
            (
                r#"{ "1": "u8" }"#,
                "message_format: field name `1` holds no ASCII letter: start it with a \
                 lowercase ASCII letter, such as `f1` at line 9 column 108",
            ),
            (
                r#"{ pose: { "2d": "u8" } }"#,
                "message_format.pose: field name `2d` has a digit before its first ASCII letter: \
                 start it with a lowercase ASCII letter, such as `f2d` at line 9 column 108",
            ),
        ] {
            let json5 = node_with(
                "",
                &format!(
                    r#"{{ topics: {{ emits: [{{ name: "pose", description: "A test member.", message_format: {format} }}] }} }}"#
                ),
            );
            assert_eq!(
                parse_error(&json5).to_string(),
                format!("Cannot parse configuration: interfaces.topics.emits[0].{refusal}")
            );
        }
    }

    /// A produced entry whose `name` holds no ASCII letter or digit gets a refusal
    /// that says so and what to write.
    #[test]
    fn an_interface_name_with_no_letter_or_digit_is_refused_by_name() {
        let json5 = node_with(
            "",
            r#"{ topics: { emits: [{ name: "_", description: "A test member.", message_format: { x: "f64" } }] } }"#,
        );
        let error = parse_error(&json5);
        assert_matches!(
            &error,
            ParsingError::InterfaceNameWithoutLetterOrDigit { section, name }
                if section == "topics.emits" && name == "_"
        );
        assert_eq!(
            error.to_string(),
            "The `name` `_` of an entry in `topics.emits` holds no ASCII letter or digit: \
             write a `name` with at least one ASCII letter or digit"
        );
    }

    #[test]
    fn test_empty_interface_name_rejected_via_structured_error() {
        let json5 = node_with(
            "",
            r#"{ topics: { emits: [{ message_format: { x: "f64" } }] } }"#,
        );
        let error = parse_error(&json5);
        assert_matches!(
                &error,
                ParsingError::EmptyInterfaceName { section }
                    if section == "topics.emits",
            "expected EmptyInterfaceName, got: {error:?}"
        );
    }

    #[test]
    fn test_relay_shape_parses() {
        // Implementing AND depending on the same contract (name, tag) under
        // distinct link_ids is legal (relay shape).
        let json5 = r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "relay",
                tag: "v1",
                description: ["A test node."],
                implements: [{ name: "uvc_camera", tag: "v1", link_id: "cam_out" }],
                depends_on: {
                    contracts: [{ name: "uvc_camera", tag: "v1", link_id: "cam_in" }],
                },
            },
            interfaces: {
                topics: {
                    emits: [{ link_id: "cam_out", name: "video_stream" }],
                    consumes: [{ link_id: "cam_in", name: "video_stream" }],
                },
            },
            execution: { language: "rust", run_cmd: ["./bin"] },
        }"#;
        NodeConfigParser::from_content(json5).expect("relay shape must parse");
    }

    // ─── `refine` on document-backed entries ────────────────────────────────

    /// A node that implements a contract, consumes another, and plays a
    /// pairing role, with a `refine` block on every document-backed entry
    /// kind in both directions. `{refine}` is spliced in as the block's
    /// body where the test needs a variation.
    fn node_with_refinements() -> String {
        r#"{
            peppy_schema: "node/v1",
            manifest: {
                name: "seven_dof_arm",
                tag: "v1",
                description: ["A test node."],
                implements: [{ name: "limb_motion", tag: "v1", link_id: "moves" }],
                depends_on: {
                    contracts: [{ name: "limb_motion", tag: "v1", link_id: "upstream" }],
                    pairings: [{ name: "joint_link", tag: "v1", role: "follower", link_id: "leader" }],
                },
            },
            interfaces: {
                topics: {
                    emits: [
                        { link_id: "moves", name: "joint_states", refine: { message_format: { positions: { $length: 7 } } } },
                        { link_id: "leader", name: "joint_states", refine: { message_format: { positions: { $length: 7 } } } },
                    ],
                    consumes: [
                        { link_id: "upstream", name: "joint_states", refine: { message_format: { positions: { $length: 7 } } } },
                        { link_id: "leader", name: "joint_setpoints", refine: { message_format: { positions: { $length: 7 } } } },
                    ],
                },
                services: {
                    exposes: [
                        { link_id: "moves", name: "set_joints", refine: { request_message_format: { targets: { $length: 7 } } } },
                    ],
                    consumes: [
                        { link_id: "upstream", name: "set_joints", refine: { response_message_format: { measured: { $length: 7 } } } },
                    ],
                },
                actions: {
                    exposes: [
                        {
                            link_id: "moves",
                            name: "move_arm_joints",
                            refine: {
                                goal_service: { request_message_format: { joint_positions: { $length: 7 } } },
                                result_service: { response_message_format: { final_joint_positions: { $length: 7 } } },
                            },
                        },
                    ],
                    consumes: [
                        { link_id: "upstream", name: "move_arm_joints", refine: { feedback_topic: { message_format: { progress: { $length: 7 } } } } },
                    ],
                },
            },
            execution: { language: "rust", run_cmd: ["./bin"] },
        }"#
        .to_string()
    }

    #[test]
    fn refine_parses_on_every_document_backed_entry_kind() {
        let config = NodeConfigParser::from_content(&node_with_refinements())
            .expect("refinements on document-backed entries parse");
        let topics = config.interfaces.topics.as_ref().unwrap();
        for emitted in topics.emits.as_ref().unwrap() {
            let crate::node::EmittedTopic::Linked(linked) = emitted else {
                panic!("every emit here is document-backed");
            };
            let refine = linked.refine.as_ref().expect("emit carries its refinement");
            assert_eq!(
                refine.message_format.0["positions"],
                crate::node::FieldRefinement::Length(7)
            );
        }
        for consumed in topics.consumes.as_ref().unwrap() {
            assert!(
                consumed.refine.is_some(),
                "consume `{}` keeps its refinement",
                consumed.name
            );
        }
        let services = config.interfaces.services.as_ref().unwrap();
        let crate::node::ExposedService::Linked(exposed) = &services.exposes.as_ref().unwrap()[0]
        else {
            panic!("the exposed service is document-backed");
        };
        assert!(
            exposed
                .refine
                .as_ref()
                .unwrap()
                .request_message_format
                .is_some()
        );
        assert!(
            services.consumes.as_ref().unwrap()[0]
                .refine
                .as_ref()
                .unwrap()
                .response_message_format
                .is_some()
        );
        let actions = config.interfaces.actions.as_ref().unwrap();
        let crate::node::ExposedAction::Linked(exposed) = &actions.exposes.as_ref().unwrap()[0]
        else {
            panic!("the exposed action is document-backed");
        };
        let refine = exposed.refine.as_ref().unwrap();
        assert!(refine.goal_service.is_some() && refine.result_service.is_some());
        assert!(
            actions.consumes.as_ref().unwrap()[0]
                .refine
                .as_ref()
                .unwrap()
                .feedback_topic
                .is_some()
        );
    }

    /// Serialization keeps the refinements.
    #[test]
    fn refine_round_trips() {
        let config = NodeConfigParser::from_content(&node_with_refinements()).unwrap();
        let serialized = json5::to_string(&config).expect("serializes");
        let reparsed: NodeConfig = json5::from_str(&serialized).expect("re-parses");
        assert_eq!(config.interfaces, reparsed.interfaces);
    }

    #[test]
    fn refine_on_native_entry_rejected_per_section() {
        for (section, interfaces) in [
            (
                "topics.emits",
                r#"{ topics: { emits: [{ name: "joint_states", description: "A test topic.", message_format: { positions: { $type: "array", $items: "f64" } }, refine: { message_format: { positions: { $length: 7 } } } }] } }"#,
            ),
            (
                "services.exposes",
                r#"{ services: { exposes: [{ name: "set_joints", description: "A test service.", refine: { request_message_format: { targets: { $length: 7 } } } }] } }"#,
            ),
            (
                "actions.exposes",
                r#"{ actions: { exposes: [{ name: "move", description: "A test action.", refine: { goal_service: { request_message_format: { targets: { $length: 7 } } } } }] } }"#,
            ),
        ] {
            let error = parse_error(&node_with("", interfaces));
            assert_matches!(
                    &error,
                    ParsingError::RefineWithoutLinkId { section: s, .. } if s == section,
                "{section}: expected RefineWithoutLinkId, got: {error:?}"
            );
        }
    }

    /// A `depends_on.nodes` slot resolves to a producer's native shape, which
    /// the consumer takes as is: there is no document whose generic arrays a
    /// refinement could pin.
    #[test]
    fn refine_on_node_slot_consume_rejected_per_section() {
        for (section, interfaces) in [
            (
                "topics.consumes",
                r#"{ topics: { consumes: [{ link_id: "cam", name: "video_stream", refine: { message_format: { frame: { $length: 4 } } } }] } }"#,
            ),
            (
                "services.consumes",
                r#"{ services: { consumes: [{ link_id: "cam", name: "info", refine: { response_message_format: { size: { $length: 2 } } } }] } }"#,
            ),
            (
                "actions.consumes",
                r#"{ actions: { consumes: [{ link_id: "cam", name: "focus", refine: { goal_service: { request_message_format: { at: { $length: 2 } } } } }] } }"#,
            ),
        ] {
            let json5 = format!(
                r#"{{
                    peppy_schema: "node/v1",
                    manifest: {{
                        name: "viewer",
                        tag: "v1",
                        description: ["A test node."],
                        depends_on: {{ nodes: [{{ name: "uvc_camera", tag: "v1", link_id: "cam" }}] }},
                    }},
                    interfaces: {interfaces},
                    execution: {{ language: "rust", run_cmd: ["./bin"] }},
                }}"#
            );
            let error = parse_error(&json5);
            assert_matches!(
                    &error,
                    ParsingError::RefineOnNodeSlot { section: s, link_id, .. }
                        if s == section && link_id == "cam",
                "{section}: expected RefineOnNodeSlot, got: {error:?}"
            );
        }
    }

    /// The block's own structure is checked at parse time: an empty block,
    /// a shape modifier inside it, or a leaf mixing `$length` with nested
    /// fields is rejected before any document resolves.
    #[test]
    fn malformed_refine_blocks_rejected_at_parse_time() {
        for (interfaces, needle) in [
            (
                r#"{ topics: { emits: [{ link_id: "moves", name: "joint_states", refine: {} }] } }"#,
                "message_format",
            ),
            (
                r#"{ topics: { emits: [{ link_id: "moves", name: "joint_states", refine: { message_format: {} } }] } }"#,
                "empty format refinement",
            ),
            (
                r#"{ topics: { emits: [{ link_id: "moves", name: "joint_states", refine: { message_format: { positions: { $type: "array", $length: 7 } } } }] } }"#,
                "unknown modifier `$type`",
            ),
            (
                r#"{ services: { exposes: [{ link_id: "moves", name: "set_joints", refine: {} }] } }"#,
                "request_message_format",
            ),
            (
                r#"{ actions: { exposes: [{ link_id: "moves", name: "move", refine: { goal_service: {} } }] } }"#,
                "request_message_format",
            ),
        ] {
            let err = NodeConfigParser::from_content(&node_with(
                r#"{ name: "limb_motion", tag: "v1", link_id: "moves" }"#,
                interfaces,
            ))
            .expect_err("malformed refine blocks must be rejected")
            .to_string();
            assert!(err.contains(needle), "expected `{needle}` in: {err}");
        }
    }

    /// A node whose `depends_on` holds `depends_on` and whose `interfaces`
    /// hold `interfaces`.
    fn daemon_target_node(depends_on: &str, interfaces: &str) -> String {
        format!(
            r#"{{
                peppy_schema: "node/v1",
                manifest: {{ name: "director", tag: "v1", description: ["A test node."], depends_on: {depends_on} }},
                interfaces: {interfaces},
                execution: {{ language: "rust", run_cmd: ["./bin"] }},
            }}"#
        )
    }

    /// The members of `robot_leases:v1` that a lease holder calls, consumed
    /// through the daemon target `fleet`.
    const FLEET_LEASE_HOLDER: &str = r#"{
        services: { consumes: [
            { link_id: "fleet", name: "list" },
            { link_id: "fleet", name: "take" },
        ] },
        actions: { consumes: [{ link_id: "fleet", name: "lease" }] },
    }"#;

    /// A daemon target parses beside the other slot lists, and the node
    /// consumes members of its interface through its `link_id`, as it does
    /// through a contract slot.
    #[test]
    fn a_daemon_target_parses_and_its_members_are_consumed_through_its_link_id() {
        let config = NodeConfigParser::from_content(&daemon_target_node(
            r#"{ daemon: [{ name: "robot_leases", tag: "v1", link_id: "fleet" }] }"#,
            FLEET_LEASE_HOLDER,
        ))
        .expect("a node with a daemon target parses");
        let depends_on = config.manifest.depends_on.as_ref().expect("depends_on");
        assert_eq!(
            depends_on.daemon,
            [crate::node::DaemonTargetDependency {
                name: crate::runtime::Name::new("robot_leases").unwrap(),
                tag: "v1".to_owned(),
                link_id: "fleet".to_owned(),
            }]
        );
        assert_eq!(
            depends_on.producer_slots().collect::<Vec<_>>(),
            [("fleet", crate::node::Cardinality::One)],
            "the daemon is the one producer of a daemon target"
        );
        assert!(
            config.manifest.document_references().next().is_none(),
            "the document of a daemon interface ships with peppy, so no pin names it"
        );
        let errors = crate::node::validate_dependency_specs(
            &config.manifest,
            &config.interfaces,
            "director",
            "v1",
            crate::node::MissingDependencyPolicy::RequireResolvable,
            |_, _| None,
        );
        assert!(
            errors.is_empty(),
            "the consumed members of a daemon target are declared: {errors:?}"
        );
    }

    /// A daemon target takes no `sha256`, no `cardinality` and no other key:
    /// each is refused, the first two with their reason.
    #[test]
    fn a_daemon_target_refuses_a_pin_a_cardinality_and_an_unknown_key() {
        for (entry, expected) in [
            (
                format!(
                    r#"{{ name: "robot_leases", tag: "v1", link_id: "fleet", sha256: "{}" }}"#,
                    "0".repeat(64)
                ),
                "Daemon target `fleet` in depends_on.daemon carries `sha256`; the document of a \
                 daemon interface is compiled into peppy and is never pinned, so remove `sha256`",
            ),
            (
                r#"{ name: "robot_leases", tag: "v1", link_id: "fleet", cardinality: "one" }"#
                    .to_owned(),
                "Daemon target `fleet` in depends_on.daemon carries `cardinality`; the daemon \
                 that runs the instance is the one producer of a daemon target, so remove \
                 `cardinality`",
            ),
            (
                r#"{ name: "robot_leases", tag: "v1", link_id: "fleet", role: "holder" }"#
                    .to_owned(),
                "unknown field `role`",
            ),
            (
                r#"{ name: "robot_leases", link_id: "fleet" }"#.to_owned(),
                "missing field `tag`",
            ),
        ] {
            let error = NodeConfigParser::from_content(&daemon_target_node(
                &format!("{{ daemon: [{entry}] }}"),
                FLEET_LEASE_HOLDER,
            ))
            .expect_err("the entry is refused")
            .to_string();
            assert!(error.contains(expected), "`{expected}` is not in: {error}");
        }
    }

    /// The `link_id` of a daemon target shares the one `link_id` namespace of
    /// `depends_on` and `implements`.
    #[test]
    fn the_link_id_of_a_daemon_target_clashes_with_every_other_slot() {
        for other in [
            r#"nodes: [{ name: "arm", tag: "v1", link_id: "fleet" }]"#,
            r#"contracts: [{ name: "fleet_view", tag: "v1", link_id: "fleet" }]"#,
            r#"pairings: [{ name: "arm_link", tag: "v1", role: "arm", link_id: "fleet" }]"#,
        ] {
            let error = parse_error(&daemon_target_node(
                &format!(
                    r#"{{ daemon: [{{ name: "robot_leases", tag: "v1", link_id: "fleet" }}], {other} }}"#
                ),
                FLEET_LEASE_HOLDER,
            ));
            assert_matches!(&error, ParsingError::DuplicateLinkId(id) if id == "fleet",
                "{other}: expected DuplicateLinkId(\"fleet\"), got: {error:?}"
            );
        }
        let error = parse_error(&format!(
            r#"{{
                peppy_schema: "node/v1",
                manifest: {{
                    name: "director", tag: "v1", description: ["A test node."],
                    implements: [{{ name: "fleet_view", tag: "v1", link_id: "fleet" }}],
                    depends_on: {{ daemon: [{{ name: "robot_leases", tag: "v1", link_id: "fleet" }}] }},
                }},
                interfaces: {FLEET_LEASE_HOLDER},
                execution: {{ language: "rust", run_cmd: ["./bin"] }},
            }}"#
        ));
        assert_matches!(&error, ParsingError::DuplicateLinkId(id) if id == "fleet",
            "expected DuplicateLinkId(\"fleet\") across implements and daemon, got: {error:?}"
        );
    }

    /// A node declares at most one daemon target of each interface, whatever
    /// the tag of each.
    #[test]
    fn two_daemon_targets_of_one_interface_are_refused() {
        let error = parse_error(&daemon_target_node(
            r#"{ daemon: [
                { name: "robot_leases", tag: "v1", link_id: "fleet" },
                { name: "robot_leases", tag: "v2", link_id: "other_fleet" },
            ] }"#,
            FLEET_LEASE_HOLDER,
        ));
        assert_matches!(
                &error,
                ParsingError::DuplicateDaemonInterface { name, first, second }
                    if name == "robot_leases" && first == "fleet" && second == "other_fleet",
            "expected DuplicateDaemonInterface, got: {error:?}"
        );
    }

    /// A daemon target is a slot whose members a node consumes: a produced
    /// entry naming it is refused with the list it is declared in, and an
    /// undeclared `link_id` in a consumed entry stays an undeclared `link_id`.
    #[test]
    fn a_daemon_target_is_consumed_and_never_produced() {
        let error = parse_error(&daemon_target_node(
            r#"{ daemon: [{ name: "robot_leases", tag: "v1", link_id: "fleet" }] }"#,
            r#"{ services: { exposes: [{ link_id: "fleet", name: "list" }] } }"#,
        ));
        assert_matches!(
                &error,
                ParsingError::EmitsLinkIdNotImplements { link_id, found_in, .. }
                    if link_id == "fleet" && found_in == "daemon",
            "expected EmitsLinkIdNotImplements from depends_on.daemon, got: {error:?}"
        );

        let config = NodeConfigParser::from_content(&daemon_target_node(
            r#"{ daemon: [{ name: "robot_leases", tag: "v1", link_id: "fleet" }] }"#,
            r#"{ services: { consumes: [{ link_id: "fleets", name: "list" }] } }"#,
        ))
        .expect("an undeclared consumed link_id is a dependency error, not a parse error");
        let errors = crate::node::validate_dependency_specs(
            &config.manifest,
            &config.interfaces,
            "director",
            "v1",
            crate::node::MissingDependencyPolicy::RequireResolvable,
            |_, _| None,
        );
        assert_matches!(
                errors.as_slice(),
                [ParsingError::UndeclaredLinkId { link_id, .. }] if link_id == "fleets",
            "expected UndeclaredLinkId(\"fleets\"), got: {errors:?}"
        );
    }
}
