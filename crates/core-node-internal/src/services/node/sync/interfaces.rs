use super::deps::{
    DependencyKind, DependencyLookupEntry, DependencyOfferings, OfferedTopic,
    build_dependency_lookup, build_dependency_offerings,
};
use crate::services::node::Report;
use crate::services::repo::cache as repo_cache;
use config::contract_member::TopicEmitter;
use config::node::{
    InterfaceKind, NativeEmittedTopic, RefinementProblem, TopicRefinement, refined_ref,
};
use config::{ContractCoverageMismatch, RefinementMismatch};
use daemon_config::consts::PeppyDirs;
use generator::{
    CommandSlot, CommandTopic, ConsumedActionMessage, ContractOrigin, DeploymentInterface,
    DeviceSlot, WrittenCommands,
};
use node_stack::NodeStack;
use peppy_codec::contract::{PeppyContract, RefinedMember};
use std::collections::{BTreeMap, HashMap, HashSet};

/// The full peppygen interface set for one node, in one call: consumed
/// interfaces from `depends_on`, both directions of every contract that the
/// node implements or depends on (the implementer's entries coverage-checked,
/// sha-pinned, drift-checked), and both directions of every declared pairing slot
/// (role-validated, sha-pinned, drift-checked). Used by `node add`,
/// `node sync`, and the launch-time auto-sync so the "what feeds peppygen"
/// sequence lives in one place. Error strings name the failing step; callers
/// only add their transport wrapper.
pub(crate) fn collect_all_deployment_interfaces(
    manifest: &config::node::Manifest,
    interfaces_cfg: &config::node::Interfaces,
    resolve: impl Fn(&str, &str) -> Option<config::node::NodeConfig>,
    peppy_dirs: &PeppyDirs,
    documents: Option<&crate::services::node::pins::ManifestDocuments>,
    on_feedback: &dyn Fn(Report<'_>),
) -> Result<Vec<DeploymentInterface>, String> {
    let mut interfaces = collect_consumed_interfaces(
        manifest,
        interfaces_cfg,
        resolve,
        peppy_dirs,
        documents,
        on_feedback,
    )
    .map_err(|reason| format!("failed to resolve consumed interfaces: {reason}"))?;
    interfaces.extend(
        resolve_implements(manifest, interfaces_cfg, peppy_dirs, documents, on_feedback)
            .map_err(|reason| format!("failed to resolve `manifest.implements`: {reason}"))?,
    );
    interfaces.extend(
        super::pairings::collect_pairing_interfaces(
            manifest,
            interfaces_cfg,
            peppy_dirs,
            documents,
            on_feedback,
        )
        .map_err(|reason| format!("failed to resolve pairing slots: {reason}"))?,
    );
    Ok(interfaces)
}

/// The pairing slot `link_ids` of a manifest, participants and observers alike.
/// Entries naming one are resolved by `collect_pairing_interfaces` against the
/// pairing document and generated under `paired_topics/<link_id>/<topic>`, so
/// both the consumed collector and the implements resolver must step over
/// them: neither knows the pairing kind, and collecting an entry twice would
/// either drop it silently or land it in the wrong module category.
fn pairing_slot_link_ids(manifest: &config::node::Manifest) -> HashSet<&str> {
    manifest
        .depends_on
        .iter()
        .flat_map(config::node::DependsOn::pairing_link_ids)
        .collect()
}

/// What a topic entry on a dependency slot names.
enum NamedTopic {
    /// A topic that the producer emits.
    Offered(OfferedTopic),
    /// A topic that the consumers of the contract emit.
    Command(NativeEmittedTopic),
}

impl NamedTopic {
    /// The topic `name` of `contract` with `refine` applied, or `None` when
    /// the contract declares no such topic.
    fn of_contract(
        contract: &PeppyContract,
        name: &str,
        refine: Option<&TopicRefinement>,
    ) -> Option<Result<Self, Vec<RefinementProblem>>> {
        let (topic, emitter) = contract.topic_with_emitter(name)?;
        Some(refined_ref(refine, topic).map(|topic| match emitter {
            // A topic declared without a `message_format` defaults like a
            // contract service does, so a `None` from this function means
            // that the name is absent from the document and nothing else.
            TopicEmitter::Implementer => Self::Offered(OfferedTopic::of(&topic)),
            TopicEmitter::Consumer => Self::Command(topic.into_owned()),
        }))
    }
}

/// The command that the consumer-emitted `topic` of a contract describes.
fn command_topic(
    (contract_name, contract_tag): (&str, &str),
    topic: NativeEmittedTopic,
) -> Result<CommandTopic, String> {
    let Some(message_format) = topic.message_format else {
        return Err(format!(
            "topic `{}` of contract `{contract_name}:{contract_tag}` is emitted by the consumer \
             and declares no `message_format`: the node that implements the contract needs one to \
             decode the command",
            topic.name
        ));
    };
    Ok(CommandTopic {
        name: topic.name,
        qos_profile: topic.qos_profile,
        message_format,
    })
}

/// The dependency tables every consumed-interface lookup resolves against,
/// built once per `collect_consumed_interfaces` call.
struct ResolvedDependencies {
    lookup: HashMap<String, DependencyLookupEntry>,
    /// Native emits/exposes per node dependency, keyed by `(name, tag)`.
    /// Contract-backed entries are deliberately absent: node dependencies
    /// expose native interfaces only, and contract-backed interfaces are
    /// consumed through `depends_on.contracts`.
    node_offerings: HashMap<(String, String), DependencyOfferings>,
    /// Memoized parsed contracts for `depends_on.contracts` entries, keyed by
    /// `link_id`: without the documents of an add, each entry resolves by the
    /// local rules, so an entry with a sha256 pin and one without can resolve
    /// to two contents of one `(name, tag)`. `resolve_contract_doc` handles
    /// SHA-pin matching and on-disk drift detection per load. A
    /// `depends_on.daemon` entry holds the document of its daemon interface,
    /// compiled into peppy.
    contract_docs: HashMap<String, PeppyContract>,
}

/// Collects consumed interfaces from a node config and resolves their message
/// formats by looking up the exposed interfaces from dependency nodes via the
/// caller-supplied resolver.
///
/// The `resolve` closure returns a [`config::node::NodeConfig`] for a given
/// `(name, tag)` pair, or `None` if the dependency cannot be found. Callers
/// wrap a [`NodeStack`] (see [`stack_resolver`]), or layer the configs
/// materialized from the repository cache under it (see
/// [`stack_then_repo_resolver`]).
fn collect_consumed_interfaces(
    manifest: &config::node::Manifest,
    interfaces_cfg: &config::node::Interfaces,
    resolve: impl Fn(&str, &str) -> Option<config::node::NodeConfig>,
    peppy_dirs: &PeppyDirs,
    documents: Option<&crate::services::node::pins::ManifestDocuments>,
    on_feedback: &dyn Fn(Report<'_>),
) -> Result<Vec<DeploymentInterface>, String> {
    let mut interfaces = Vec::new();
    let mut deps = ResolvedDependencies {
        lookup: build_dependency_lookup(manifest),
        node_offerings: HashMap::new(),
        contract_docs: HashMap::new(),
    };

    // Pre-resolve each unique dependency into its offerings table / contract
    // document, so the per-entry lookups below are pure map reads.
    for (link_id, entry) in &deps.lookup {
        match entry.kind {
            DependencyKind::Node => {
                let node_key = (entry.name.clone(), entry.tag.clone());
                if deps.node_offerings.contains_key(&node_key) {
                    continue;
                }
                let Some(dep_config) = resolve(&entry.name, &entry.tag) else {
                    continue;
                };
                deps.node_offerings
                    .insert(node_key, build_dependency_offerings(&dep_config));
            }
            DependencyKind::Contract => {
                if deps.contract_docs.contains_key(link_id) {
                    continue;
                }
                let parsed = resolve_contract_doc(
                    peppy_dirs,
                    &entry.name,
                    &entry.tag,
                    entry.sha256.as_deref(),
                    documents,
                    on_feedback,
                )?;
                deps.contract_docs.insert(link_id.clone(), parsed);
            }
            DependencyKind::Daemon => {
                deps.contract_docs
                    .insert(link_id.clone(), daemon_interface_doc(link_id, entry)?);
            }
        }
    }

    let pairing_slots = pairing_slot_link_ids(manifest);
    let mut command_slots = deps.written_commands(manifest, interfaces_cfg)?;

    for consumed_topic in interfaces_cfg.consumed_topics() {
        // Topics are the one consumed section a pairing slot may appear in;
        // services and actions are rejected at parse time.
        if pairing_slots.contains(consumed_topic.link_id.as_str()) {
            continue;
        }
        let Some((named, dependency)) = deps.resolve_consumed_offering(
            InterfaceKind::Topic.consumed_section(),
            &consumed_topic.link_id,
            consumed_topic.name.trim(),
            |offerings, name| offerings.topics.get(name).cloned().map(NamedTopic::Offered),
            |parsed, name| NamedTopic::of_contract(parsed, name, consumed_topic.refine.as_deref()),
        )?
        else {
            continue;
        };
        match named {
            NamedTopic::Offered(offered) => interfaces.push(DeploymentInterface::consumed_topic(
                consumed_topic.clone(),
                offered.message_format,
                offered.retention,
                dependency,
            )),
            NamedTopic::Command(topic) => {
                let command =
                    command_topic((&dependency.producer_name, &dependency.producer_tag), topic)?;
                command_slots
                    .entry(consumed_topic.link_id.as_str())
                    .or_insert_with(|| CommandSlot::new(dependency))
                    .read
                    .push(command);
            }
        }
    }
    interfaces.extend(
        command_slots
            .into_values()
            .map(DeploymentInterface::command_slot),
    );

    if let Some(service_interfaces) = &interfaces_cfg.services
        && let Some(consumed_services) = &service_interfaces.consumes
    {
        for consumed_service in consumed_services {
            let Some(((request_format, response_format), dependency)) = deps
                .resolve_consumed_offering(
                    InterfaceKind::Service.consumed_section(),
                    &consumed_service.link_id,
                    consumed_service.name.trim(),
                    |offerings, name| offerings.services.get(name).cloned(),
                    |parsed, name| {
                        let exposed = parsed
                            .interfaces
                            .services
                            .iter()
                            .find(|s| s.name.trim() == name)?;
                        Some(
                            refined_ref(consumed_service.refine.as_deref(), exposed).map(
                                |exposed| {
                                    (
                                        exposed.request_message_format.clone().unwrap_or_default(),
                                        exposed.response_message_format.clone().unwrap_or_default(),
                                    )
                                },
                            ),
                        )
                    },
                )?
            else {
                continue;
            };
            interfaces.push(DeploymentInterface::consumed_service(
                consumed_service.clone(),
                request_format,
                response_format,
                dependency,
            ));
        }
    }

    if let Some(action_interfaces) = &interfaces_cfg.actions
        && let Some(consumed_actions) = &action_interfaces.consumes
    {
        for consumed_action in consumed_actions {
            let Some((action_message, dependency)) = deps.resolve_consumed_offering(
                InterfaceKind::Action.consumed_section(),
                &consumed_action.link_id,
                consumed_action.name.trim(),
                |offerings, name| offerings.actions.get(name).cloned(),
                |parsed, name| {
                    let exposed = parsed
                        .interfaces
                        .actions
                        .iter()
                        .find(|a| a.name.trim() == name)?;
                    Some(
                        refined_ref(consumed_action.refine.as_deref(), exposed)
                            .map(|exposed| ConsumedActionMessage::from(exposed.as_ref())),
                    )
                },
            )?
            else {
                continue;
            };
            interfaces.push(DeploymentInterface::consumed_action(
                consumed_action.clone(),
                action_message,
                dependency,
            ));
        }
    }

    Ok(interfaces)
}

impl ResolvedDependencies {
    /// The commands that the node sends, by the `depends_on.contracts` slot
    /// that it sends them on.
    fn written_commands<'a>(
        &self,
        manifest: &'a config::node::Manifest,
        interfaces_cfg: &'a config::node::Interfaces,
    ) -> Result<BTreeMap<&'a str, CommandSlot>, String> {
        let contracts = manifest
            .depends_on
            .as_ref()
            .map_or(&[][..], |depends_on| &depends_on.contracts);
        let mut slots = BTreeMap::new();
        for slot in config::node::writer_slots(contracts, interfaces_cfg.emitted_topics()) {
            let entries = interfaces_cfg
                .emitted_topics()
                .iter()
                .filter_map(|topic| topic.as_linked())
                .filter(|topic| topic.link_id == slot.link_id);
            for entry in entries {
                let section = config::node::EmittedTopic::SECTION;
                let (named, dependency) = self.resolve_document_member(
                    section,
                    slot.link_id,
                    entry.name.trim(),
                    |parsed, name| NamedTopic::of_contract(parsed, name, entry.refine.as_deref()),
                )?;
                let NamedTopic::Command(topic) = named else {
                    return Err(format!(
                        "`{section}` entry `{}` (link_id `{}`) names a topic that the node \
                         implementing contract `{}:{}` emits: read it through `{}`",
                        entry.name,
                        slot.link_id,
                        slot.contract_name,
                        slot.contract_tag,
                        InterfaceKind::Topic.consumed_section(),
                    ));
                };
                let command =
                    command_topic((&dependency.producer_name, &dependency.producer_tag), topic)?;
                slots
                    .entry(slot.link_id)
                    .or_insert_with(|| CommandSlot::new(dependency))
                    .written
                    .get_or_insert_with(|| WrittenCommands {
                        access: slot.write_access,
                        topics: Vec::new(),
                    })
                    .topics
                    .push(command);
            }
        }
        Ok(slots)
    }

    /// Resolves a single consumed interface to its message-format payload plus
    /// the `DependencyContext` the generator needs to address it. Node
    /// dependencies resolve against the producer's native offerings only
    /// (node-addressed); contract dependencies resolve against the contract
    /// document (contract-addressed).
    ///
    /// `Ok(None)` means the entry is not this collector's to report: an
    /// undeclared `link_id`, an unresolved node dependency, and a name the
    /// producer does not natively offer are all reported by
    /// `validate_dependency_specs` upstream, which sees node dependencies and
    /// would otherwise report each twice.
    ///
    /// A name absent from a *contract* document has no upstream reporter at
    /// all: `validate_dependency_specs` stops at the declaration check for
    /// `depends_on.contracts` `link_ids`, and no layer below this one can open a
    /// contract document. So it errors here, or nowhere. The same goes for a
    /// `refine` block the member does not admit, which `extract_from_contract`
    /// reports as its `Err`.
    fn resolve_consumed_offering<T>(
        &self,
        section: &str,
        link_id: &str,
        lookup_name: &str,
        extract_from_node: impl FnOnce(&DependencyOfferings, &str) -> Option<T>,
        extract_from_contract: impl FnOnce(
            &PeppyContract,
            &str,
        ) -> Option<Result<T, Vec<RefinementProblem>>>,
    ) -> Result<Option<(T, generator::DependencyContext)>, String> {
        let Some(entry) = self.lookup.get(link_id) else {
            return Ok(None);
        };
        match entry.kind {
            DependencyKind::Node => {
                let Some(offerings) = self
                    .node_offerings
                    .get(&(entry.name.clone(), entry.tag.clone()))
                else {
                    return Ok(None);
                };
                let Some(extracted) = extract_from_node(offerings, lookup_name) else {
                    return Ok(None);
                };
                Ok(Some((
                    extracted,
                    generator::DependencyContext::native(
                        &entry.name,
                        &entry.tag,
                        link_id,
                        entry.cardinality,
                    ),
                )))
            }
            DependencyKind::Contract | DependencyKind::Daemon => self
                .resolve_document_member(section, link_id, lookup_name, extract_from_contract)
                .map(Some),
        }
    }

    /// Resolves one entry on a slot whose shapes come from a document: a
    /// `depends_on.contracts` or a `depends_on.daemon` slot.
    fn resolve_document_member<T>(
        &self,
        section: &str,
        link_id: &str,
        lookup_name: &str,
        extract: impl FnOnce(&PeppyContract, &str) -> Option<Result<T, Vec<RefinementProblem>>>,
    ) -> Result<(T, generator::DependencyContext), String> {
        let entry = &self.lookup[link_id];
        let document = match entry.kind {
            DependencyKind::Daemon => "daemon interface",
            _ => "contract",
        };
        let parsed = self.contract_docs.get(link_id).ok_or_else(|| {
            format!(
                "`{section}` entry `{lookup_name}` references link_id `{link_id}`, \
                 whose {document} `{}:{}` failed to resolve",
                entry.name, entry.tag
            )
        })?;
        let extracted = extract(parsed, lookup_name)
            .ok_or_else(|| {
                format!(
                    "`{section}` entry `{lookup_name}` (link_id `{link_id}`) names no \
                     member of {document} `{}:{}`",
                    entry.name, entry.tag
                )
            })?
            .map_err(|problems| {
                RefinementMismatch::for_contract(
                    (&entry.name, &entry.tag),
                    link_id,
                    lookup_name,
                    problems,
                )
                .to_string()
            })?;
        Ok((
            extracted,
            generator::DependencyContext::contract(
                &entry.name,
                &entry.tag,
                link_id,
                entry.cardinality,
                parsed.failure_kinds.clone(),
            ),
        ))
    }
}

#[cfg(test)]
mod action_message_tests {
    use super::*;

    #[test]
    fn preserves_the_declared_goal_response_format_exactly() {
        let exposed_action: config::node::NativeExposedAction = json5::from_str(
            r#"{
                name: "move_arm",
                description: "A test member.",
                goal_service: {
                    response_message_format: {
                        accepted: "bool"
                    }
                }
            }"#,
        )
        .expect("action should parse");
        let declared = exposed_action
            .goal_service
            .as_ref()
            .and_then(|service| service.response_message_format.clone());

        let messages = ConsumedActionMessage::from(&exposed_action);

        assert_eq!(messages.goal_response, declared);
        assert_eq!(
            messages
                .goal_response
                .as_ref()
                .expect("declared response should be preserved")
                .0
                .len(),
            1,
            "the consumed response should contain exactly the declared field"
        );
    }
}

/// The document of the daemon interface that the daemon target `link_id`
/// names, as compiled into peppy: never a document of the contract cache. A
/// target that names an interface this peppy does not serve is refused with
/// the message of the registry.
fn daemon_interface_doc(
    link_id: &str,
    entry: &DependencyLookupEntry,
) -> Result<PeppyContract, String> {
    let target = config::node::DaemonTargetDependency {
        name: config::runtime::Name::new(&entry.name).map_err(|e| e.to_string())?,
        tag: entry.tag.clone(),
        link_id: link_id.to_owned(),
    };
    daemon_config::daemon_interface::DaemonInterface::of_target(&target)
        .map(|interface| interface.document().clone())
        .map_err(|error| format!("daemon target `{link_id}`: {error}"))
}

/// Loads a `PeppyContract` document from the local contract cache for
/// `(name, tag)`, verifying both the SHA pin (when set) and on-disk drift
/// against the cached fingerprint, or takes it from the `documents` an add
/// read by their pins, checked against the SHA pin. Returns the parsed
/// contract document, or an error string ready to surface to the client.
/// Shared between [`resolve_implements`] (producer side) and the
/// `depends_on.contracts` resolution path (consumer side).
pub(crate) fn resolve_contract_doc(
    peppy_dirs: &PeppyDirs,
    name: &str,
    tag: &str,
    sha256_pin: Option<&str>,
    documents: Option<&crate::services::node::pins::ManifestDocuments>,
    on_feedback: &dyn Fn(Report<'_>),
) -> Result<PeppyContract, String> {
    let parse = |content: &str| {
        peppy_codec::contract::PeppyContractParser::from_content(content).map_err(|e| e.to_string())
    };

    // The documents an add read by their pins fix the bytes: this machine's
    // own priority rules never pick the document. Without them, the local
    // rules apply, with the manifest's own optional sha pin.
    if let Some(documents) = documents {
        let reference = config::node::DocumentReference {
            kind: config::node::DocumentKind::Contract,
            name,
            tag,
            sha256: sha256_pin,
        };
        return documents.parse(reference, parse);
    }
    let cache = repo_cache::load_contract_cache(peppy_dirs)
        .map_err(|e| format!("failed to load contract cache: {e}"))?;
    repo_cache::resolve_cached_doc(
        peppy_dirs,
        &cache,
        name,
        tag,
        sha256_pin,
        parse,
        on_feedback,
    )
}

/// Error from [`resolve_implements`]. Tier B coverage failures keep their
/// per-slot [`ContractCoverageMismatch`] payloads and refinement failures
/// their per-entry [`RefinementMismatch`] payloads, so callers can render or
/// match each diff individually; every other failure is a plain message,
/// matching the sync module's string error contract.
#[derive(Debug)]
enum ImplementsError {
    /// One aggregated set-diff per broken slot.
    Coverage(Vec<ContractCoverageMismatch>),
    /// One aggregated problem list per entry whose `refine` block the
    /// contract does not admit. Reported only once coverage is clean.
    Refinement(Vec<RefinementMismatch>),
    Other(String),
}

impl std::fmt::Display for ImplementsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Coverage(mismatches) => config::write_joined(f, mismatches, "; "),
            Self::Refinement(mismatches) => config::write_joined(f, mismatches, "; "),
            Self::Other(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for ImplementsError {}

impl From<String> for ImplementsError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// Per-slot Tier B coverage bookkeeping: which contract members the manifest
/// entries visited (with counts), plus names that matched no member of the
/// right kind.
#[derive(Default)]
struct SlotCoverage {
    visited: HashMap<InterfaceKind, HashMap<String, u32>>,
    unknown: Vec<String>,
    wrong_kind: Vec<String>,
    wrong_side: Vec<String>,
}

impl SlotCoverage {
    fn visit(&mut self, kind: InterfaceKind, name: &str) {
        *self
            .visited
            .entry(kind)
            .or_default()
            .entry(name.to_owned())
            .or_insert(0) += 1;
    }

    /// Records an entry whose name was not found under `kind`, so any kind
    /// that `contract` declares it under is necessarily a different one.
    fn name_not_found(&mut self, contract: &PeppyContract, kind: InterfaceKind, name: &str) {
        match member_kind(contract, name) {
            Some(member_kind) => self.wrong_kind.push(format!(
                "{name} (declared as {kind}, contract declares {member_kind})"
            )),
            None => self.unknown.push(name.to_owned()),
        }
    }

    fn is_clean(&self) -> bool {
        self.unknown.is_empty() && self.wrong_kind.is_empty() && self.wrong_side.is_empty()
    }
}

/// Resolves the node's entries on the contracts that it implements (Decision 1:
/// entries drive codegen). For every `{link_id, name}` entry in
/// `topics.emits` / `services.exposes` / `actions.exposes`:
///
/// entry -> implements slot -> contract document -> member (by name and
/// kind) -> shape/qos with the entry's `refine` block applied, stamped with
/// a [`ContractOrigin`] so the generator nests the artifact under
/// `{link_id}/{leaf}`, embeds the matching wire segments and gives the
/// member the failure kinds of the contract.
///
/// The `topics.consumes` entries of a slot name the topics that the consumers
/// of its contract emit, and together make one [`DeviceSlot`].
///
/// After resolution, the Tier B coverage check runs per (slot x kind): the
/// contract-backed entries referencing a slot must cover every member of
/// its contract exactly once, with no extras. Any discrepancy is reported
/// as one aggregated set-diff per broken slot
/// ([`ContractCoverageMismatch`]). An entry whose `refine` block the member
/// does not admit still counts toward coverage (the member exists); once
/// coverage is clean, those entries are reported together, one
/// [`RefinementMismatch`] each listing every inadmissible pin.
///
/// Contract documents resolve through the local cache with sha256 pinning
/// and on-disk drift detection (see [`resolve_contract_doc`]); a cache miss
/// surfaces "run `peppy repo refresh`".
fn resolve_implements(
    manifest: &config::node::Manifest,
    interfaces_cfg: &config::node::Interfaces,
    peppy_dirs: &PeppyDirs,
    documents: Option<&crate::services::node::pins::ManifestDocuments>,
    on_feedback: &dyn Fn(Report<'_>),
) -> Result<Vec<DeploymentInterface>, ImplementsError> {
    if manifest.implements.is_empty() {
        return Ok(Vec::new());
    }

    // Resolve each slot's contract document once, keeping the slot alongside
    // so entry resolution recovers both with one lookup. Parse-time validation
    // already rejected duplicate link_ids.
    let mut docs: HashMap<&str, (&config::node::ImplementsEntry, PeppyContract)> = HashMap::new();
    for slot in &manifest.implements {
        let parsed = resolve_contract_doc(
            peppy_dirs,
            slot.name.as_str(),
            &slot.tag,
            slot.sha256.as_deref(),
            documents,
            on_feedback,
        )?;
        docs.insert(slot.link_id.as_str(), (slot, parsed));
    }

    let mut out: Vec<DeploymentInterface> = Vec::new();
    let mut coverage: HashMap<&str, SlotCoverage> = HashMap::new();
    let mut inadmissible: Vec<RefinementMismatch> = Vec::new();
    let mut out_of_scope = pairing_slot_link_ids(manifest);
    out_of_scope.extend(
        manifest
            .depends_on
            .iter()
            .flat_map(|depends_on| &depends_on.contracts)
            .map(|contract| contract.link_id.as_str()),
    );
    let origin_of = |slot: &config::node::ImplementsEntry, doc: &PeppyContract| ContractOrigin {
        link_id: slot.link_id.to_string(),
        contract_name: slot.name.as_str().to_string(),
        contract_tag: slot.tag.clone(),
        cardinality: slot.cardinality,
        failure_kinds: doc.failure_kinds.clone(),
    };

    for member in interfaces_cfg.linked_entries() {
        // A pairing-backed emit is resolved against the pairing document by
        // `collect_pairing_interfaces`, and an emit on a contract dependency
        // by `collect_consumed_interfaces`. Neither counts toward any
        // implements slot's coverage, nor trips the unknown-link_id arm below.
        if out_of_scope.contains(member.link_id()) {
            continue;
        }
        let kind = member.kind();
        let name = member.name();
        let Some((slot, doc)) = docs.get(member.link_id()) else {
            // Parse-time validation guarantees every produced entry's
            // link_id names an implements slot; reaching this means the
            // config bypassed the parser.
            return Err(ImplementsError::Other(format!(
                "produced entry `{name}` references link_id `{}`, which matches no \
                 `manifest.implements` slot",
                member.link_id()
            )));
        };
        let origin = origin_of(slot, doc);
        let slot_coverage = coverage.entry(slot.link_id.as_str()).or_default();
        if kind == InterfaceKind::Topic
            && let Some((_, TopicEmitter::Consumer)) = doc.topic_with_emitter(name)
        {
            slot_coverage.visit(kind, name);
            slot_coverage.wrong_side.push(format!(
                "{name} (the consumers of the contract emit it, so it belongs in `{}`)",
                kind.consumed_section()
            ));
            continue;
        }

        // `None`: no member of this kind by this name. `Some(Err)`: the
        // member exists but does not admit the entry's `refine` block.
        let resolved = doc.refined_member(member).map(|refined| {
            refined.map(|member| match member {
                RefinedMember::Topic(topic) => {
                    DeploymentInterface::emitted_topic(topic, Some(origin))
                }
                RefinedMember::Service(service) => {
                    DeploymentInterface::exposed_service(service, Some(origin))
                }
                RefinedMember::Action(action) => {
                    DeploymentInterface::exposed_action(*action, Some(origin))
                }
            })
        });

        match resolved {
            Some(refined) => {
                slot_coverage.visit(kind, name);
                match refined {
                    Ok(interface) => out.push(interface),
                    Err(problems) => inadmissible.push(RefinementMismatch::for_contract(
                        (slot.name.as_str(), &slot.tag),
                        slot.link_id.as_str(),
                        name,
                        problems,
                    )),
                }
            }
            None => slot_coverage.name_not_found(doc, kind, name),
        }
    }

    let mut device_slots: BTreeMap<&str, DeviceSlot> = BTreeMap::new();
    for entry in interfaces_cfg.consumed_topics() {
        let Some((slot, doc)) = docs.get(entry.link_id.as_str()) else {
            continue;
        };
        let kind = InterfaceKind::Topic;
        let name = entry.name.trim();
        let slot_coverage = coverage.entry(slot.link_id.as_str()).or_default();
        let Some(named) = NamedTopic::of_contract(doc, name, entry.refine.as_deref()) else {
            slot_coverage.name_not_found(doc, kind, name);
            continue;
        };
        slot_coverage.visit(kind, name);
        let contract = (slot.name.as_str(), slot.tag.as_str());
        match named {
            Ok(NamedTopic::Offered(_)) => slot_coverage.wrong_side.push(format!(
                "{name} (the node that implements the contract emits it, so it belongs in `{}`)",
                config::node::EmittedTopic::SECTION
            )),
            Ok(NamedTopic::Command(topic)) => device_slots
                .entry(slot.link_id.as_str())
                .or_insert_with(|| DeviceSlot {
                    origin: origin_of(slot, doc),
                    commands: Vec::new(),
                })
                .commands
                .push(command_topic(contract, topic)?),
            Err(problems) => inadmissible.push(RefinementMismatch::for_contract(
                contract,
                slot.link_id.as_str(),
                name,
                problems,
            )),
        }
    }
    out.extend(
        device_slots
            .into_values()
            .map(DeploymentInterface::device_slot),
    );

    // Tier B coverage: per (slot x kind) set equality between the contract's
    // members and the visited entries, aggregated into one diff per slot.
    let mut broken: Vec<ContractCoverageMismatch> = Vec::new();
    for slot in &manifest.implements {
        let (_, doc) = &docs[slot.link_id.as_str()];
        let empty = SlotCoverage::default();
        let slot_coverage = coverage.get(slot.link_id.as_str()).unwrap_or(&empty);

        let mut missing: Vec<String> = Vec::new();
        let mut duplicated: Vec<String> = Vec::new();
        let members = doc
            .topics_with_emitter()
            .map(|(t, _)| (InterfaceKind::Topic, t.name.as_str()))
            .chain(
                doc.interfaces
                    .services
                    .iter()
                    .map(|s| (InterfaceKind::Service, s.name.as_str())),
            )
            .chain(
                doc.interfaces
                    .actions
                    .iter()
                    .map(|a| (InterfaceKind::Action, a.name.as_str())),
            );
        for (kind, member_name) in members {
            let visits = slot_coverage
                .visited
                .get(&kind)
                .and_then(|members| members.get(member_name))
                .copied()
                .unwrap_or(0);
            match visits {
                0 => missing.push(format!("{member_name} ({kind})")),
                1 => {}
                _ => duplicated.push(format!("{member_name} ({kind})")),
            }
        }

        if missing.is_empty() && duplicated.is_empty() && slot_coverage.is_clean() {
            continue;
        }
        broken.push(ContractCoverageMismatch {
            contract_name: slot.name.as_str().to_string(),
            contract_tag: slot.tag.clone(),
            link_id: slot.link_id.to_string(),
            missing,
            unknown: slot_coverage.unknown.clone(),
            duplicated,
            wrong_kind: slot_coverage.wrong_kind.clone(),
            wrong_side: slot_coverage.wrong_side.clone(),
        });
    }
    if !broken.is_empty() {
        return Err(ImplementsError::Coverage(broken));
    }
    if !inadmissible.is_empty() {
        return Err(ImplementsError::Refinement(inadmissible));
    }

    Ok(out)
}

/// The first kind under which a contract declares a member named `name`.
fn member_kind(doc: &PeppyContract, name: &str) -> Option<InterfaceKind> {
    if doc.topic(name).is_some() {
        Some(InterfaceKind::Topic)
    } else if doc.service(name).is_some() {
        Some(InterfaceKind::Service)
    } else if doc.action(name).is_some() {
        Some(InterfaceKind::Action)
    } else {
        None
    }
}

/// Convenience helper that builds a resolver closure backed by a [`NodeStack`].
///
/// Use this for callers that resolve against the stack alone, such as
/// `auto_sync_if_missing`.
pub(crate) fn stack_resolver(
    node_stack: &NodeStack,
) -> impl Fn(&str, &str) -> Option<config::node::NodeConfig> + '_ {
    move |name, tag| {
        node_stack
            .find(name, tag)
            .map(|e| e.read().config().clone())
    }
}

/// Two-tier resolver: the node stack first, then the repository-materialized
/// configs a [`super::deps::materialize_repo_deps`] call produced. Stack
/// lookups always win; the one stack-then-cache precedence rule, shared by
/// `node sync` and `node add`.
pub(crate) fn stack_then_repo_resolver<'a>(
    node_stack: &'a NodeStack,
    repo_resolved: &'a HashMap<(String, String), config::node::NodeConfig>,
) -> impl Fn(&str, &str) -> Option<config::node::NodeConfig> + 'a {
    let stack = stack_resolver(node_stack);
    move |name, tag| {
        stack(name, tag).or_else(|| {
            repo_resolved
                .get(&(name.to_owned(), tag.to_owned()))
                .cloned()
        })
    }
}

#[cfg(test)]
mod implements_tests {
    //! Exercises [`resolve_implements`]: the cache-loading, entry-driven
    //! resolution and Tier B coverage side of `manifest.implements`. The
    //! generator side (module nesting / wire-segment embedding) is verified
    //! by the integration tests in
    //! `crates/generator-internal/tests/{rust,python}/`.

    use super::*;
    use crate::services::repo::cache::test_support::{init_repo_with_file, peppy_dirs_with_cache};
    use config::failure_kind::MemberSection;
    use config::node::{Interfaces, Manifest};
    use generator::InterfaceVariant;
    use std::assert_matches;
    use std::fs;
    use tempfile::TempDir;

    /// Writes a contract manifest to `dir/{name}_{tag}.json5` and seeds the
    /// returned `ContractCacheEntry` with the matching sha256. Returns
    /// `(entry, abs_path)` so callers can either keep or mutate the entry
    /// (e.g. for the drift test).
    pub(super) fn seed_contract(
        dir: &std::path::Path,
        name: &str,
        tag: &str,
        body: &str,
    ) -> repo_cache::ContractCacheEntry {
        let file_name = format!("{name}_{tag}.json5");
        let path = dir.join(&file_name);
        fs::write(&path, body).expect("write contract file");
        repo_cache::ContractCacheEntry {
            contract_name: daemon_config::repository::ItemName::parse(name)
                .expect("test name is valid"),
            tag: daemon_config::repository::ItemTag::parse(tag).expect("test tag is valid"),
            sha256: daemon_config::repository::ManifestFingerprint::of_bytes(body.as_bytes()),
            origin: repo_cache::EntryOrigin::Fs { path },
            repo_id: 0,
            descriptions: crate::services::repo::cache::test_support::descriptions("test contract"),
        }
    }

    const DEPTH_V1_BODY: &str = r#"{
        peppy_schema: "contract/v1",
        manifest: { name: "depth_camera", tag: "v1", description: ["A test contract."] },
        interfaces: {
            topics: [
                { name: "video_stream", description: "A test topic.", qos_profile: "sensor_data" }
            ]
        }
    }"#;

    fn manifest_with_implements(implements: &str) -> Manifest {
        json5::from_str(&format!(
            r#"{{ name: "camera_node", tag: "v1", description: ["A test node."], implements: [{implements}] }}"#
        ))
        .expect("manifest parses")
    }

    fn interfaces_from(json5: &str) -> Interfaces {
        json5::from_str(json5).expect("interfaces parses")
    }

    #[test]
    fn returns_empty_when_no_implements() {
        let dirs = PeppyDirs::new(TempDir::new().unwrap().path().to_path_buf());
        let manifest: Manifest =
            json5::from_str(r#"{ name: "plain", tag: "v1", description: ["A test node."] }"#)
                .unwrap();
        let out = resolve_implements(&manifest, &Interfaces::default(), &dirs, None, &|_| {})
            .expect("ok");
        assert!(out.is_empty());
    }

    /// A producer that implements a contract publishes the contract topic
    /// with the retention the contract declares.
    #[test]
    fn a_contract_backed_emit_takes_the_retention_its_contract_declares() {
        let tmp = TempDir::new().unwrap();
        let entry = seed_contract(
            tmp.path(),
            "robot_state",
            "v1",
            r#"{
                peppy_schema: "contract/v1",
                manifest: { name: "robot_state", tag: "v1", description: ["A test contract."] },
                interfaces: {
                    topics: [
                        { name: "robot_mode", description: "A test topic.", retention: { latest: 3 }, message_format: { mode: "string" } },
                    ]
                }
            }"#,
        );
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[entry]);
        let manifest =
            manifest_with_implements(r#"{ name: "robot_state", tag: "v1", link_id: "robot" }"#);
        let interfaces =
            interfaces_from(r#"{ topics: { emits: [{ link_id: "robot", name: "robot_mode" }] } }"#);

        let out = resolve_implements(&manifest, &interfaces, &dirs, None, &|_| {})
            .expect("the contract-backed emit resolves");

        let [emitted] = out.as_slice() else {
            panic!("expected the one robot_mode topic, got {out:?}");
        };
        let InterfaceVariant::EmittedTopic { topic, .. } = emitted.interface() else {
            panic!("expected EmittedTopic, got {:?}", emitted.interface());
        };
        assert_eq!(
            topic.retention,
            config::node::TopicRetention::latest(3).expect("a depth in range")
        );
    }

    /// Happy path: a full-coverage manifest yields one `DeploymentInterface`
    /// per contract-backed entry, each carrying the member's shape from the
    /// contract document and a `ContractOrigin` pointing back at the source
    /// contract.
    #[test]
    fn resolves_full_coverage_with_origin() {
        let tmp = TempDir::new().unwrap();
        let entry = seed_contract(tmp.path(), "depth_camera", "v1", DEPTH_V1_BODY);
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[entry]);

        let manifest =
            manifest_with_implements(r#"{ name: "depth_camera", tag: "v1", link_id: "cam" }"#);
        let interfaces =
            interfaces_from(r#"{ topics: { emits: [{ link_id: "cam", name: "video_stream" }] } }"#);

        let out =
            resolve_implements(&manifest, &interfaces, &dirs, None, &|_| {}).expect("happy path");
        assert_eq!(out.len(), 1, "should pull the one video_stream topic");
        match out[0].interface() {
            InterfaceVariant::EmittedTopic {
                topic,
                origin: Some(o),
            } => {
                assert_eq!(topic.name, "video_stream");
                assert_eq!(
                    topic.qos_profile,
                    config::node::QoSProfile::SensorData,
                    "shape and qos come from the contract document"
                );
                assert_eq!(o.contract_name, "depth_camera");
                assert_eq!(o.contract_tag, "v1");
            }
            other => panic!("expected EmittedTopic with origin, got {other:?}"),
        }
    }

    #[test]
    fn partial_coverage_rejected_with_aggregated_diff() {
        const UVC_BODY: &str = r#"{
            peppy_schema: "contract/v1",
            manifest: { name: "uvc_camera", tag: "v1", description: ["A test contract."] },
            interfaces: {
                topics: [ { name: "video_stream", description: "A test topic." } ],
                services: [ { name: "video_stream_info", description: "A test service." }, { name: "set_contrast", description: "A test service." } ]
            }
        }"#;
        let tmp = TempDir::new().unwrap();
        let entry = seed_contract(tmp.path(), "uvc_camera", "v1", UVC_BODY);
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[entry]);

        let manifest =
            manifest_with_implements(r#"{ name: "uvc_camera", tag: "v1", link_id: "cam" }"#);
        // Missing both services; carries one unknown extra.
        let interfaces = interfaces_from(
            r#"{
                topics: { emits: [
                    { link_id: "cam", name: "video_stream" },
                    { link_id: "cam", name: "not_in_contract" },
                ] },
            }"#,
        );

        let err = resolve_implements(&manifest, &interfaces, &dirs, None, &|_| {})
            .expect_err("partial coverage must error");
        let ImplementsError::Coverage(mismatches) = &err else {
            panic!("coverage failure must carry structured mismatches, got {err:?}");
        };
        assert_eq!(mismatches.len(), 1, "one broken slot, one mismatch");
        let err = err.to_string();
        assert!(
            err.contains("uvc_camera:v1") && err.contains("cam"),
            "error should name the contract and slot, got: {err}"
        );
        assert!(
            err.contains("video_stream_info") && err.contains("set_contrast"),
            "error should list every missing member at once, got: {err}"
        );
        assert!(
            err.contains("not_in_contract"),
            "error should list unknown names, got: {err}"
        );
    }

    #[test]
    fn wrong_kind_entry_reported_in_diff() {
        let tmp = TempDir::new().unwrap();
        let entry = seed_contract(tmp.path(), "depth_camera", "v1", DEPTH_V1_BODY);
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[entry]);

        let manifest =
            manifest_with_implements(r#"{ name: "depth_camera", tag: "v1", link_id: "cam" }"#);
        // The contract's one topic listed under services.exposes.
        let interfaces = interfaces_from(
            r#"{ services: { exposes: [{ link_id: "cam", name: "video_stream" }] } }"#,
        );

        let err = resolve_implements(&manifest, &interfaces, &dirs, None, &|_| {})
            .expect_err("wrong-kind entry must error")
            .to_string();
        assert!(
            err.contains("video_stream") && err.contains("wrong kind"),
            "error should flag the wrong-kind entry, got: {err}"
        );
        assert!(
            err.contains("declared as service, contract declares topic"),
            "error should say which kinds are involved, got: {err}"
        );
    }

    /// One complete slot + one broken slot: the error names only the broken
    /// one.
    #[test]
    fn multi_slot_error_names_only_the_broken_slot() {
        const IMU_BODY: &str = r#"{
            peppy_schema: "contract/v1",
            manifest: { name: "imu", tag: "v1", description: ["A test contract."] },
            interfaces: { topics: [ { name: "orientation", description: "A test topic." } ] }
        }"#;
        let tmp = TempDir::new().unwrap();
        let depth = seed_contract(tmp.path(), "depth_camera", "v1", DEPTH_V1_BODY);
        let imu = seed_contract(tmp.path(), "imu", "v1", IMU_BODY);
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[depth, imu]);

        let manifest = manifest_with_implements(
            r#"{ name: "depth_camera", tag: "v1", link_id: "cam" },
               { name: "imu", tag: "v1", link_id: "motion" }"#,
        );
        // cam fully covered; motion missing its one topic.
        let interfaces =
            interfaces_from(r#"{ topics: { emits: [{ link_id: "cam", name: "video_stream" }] } }"#);

        let err = resolve_implements(&manifest, &interfaces, &dirs, None, &|_| {})
            .expect_err("broken slot must error")
            .to_string();
        assert!(
            err.contains("imu:v1") && err.contains("motion") && err.contains("orientation"),
            "error should name the broken slot and its missing member, got: {err}"
        );
        assert!(
            !err.contains("depth_camera:v1"),
            "the complete slot must not be flagged, got: {err}"
        );
    }

    /// A zero-member contract with zero entries is degenerately
    /// coverage-complete.
    #[test]
    fn zero_member_contract_with_zero_entries_passes() {
        const EMPTY_BODY: &str = r#"{
            peppy_schema: "contract/v1",
            manifest: { name: "empty_contract", tag: "v1", description: ["A test contract."] },
            interfaces: {}
        }"#;
        let tmp = TempDir::new().unwrap();
        let entry = seed_contract(tmp.path(), "empty_contract", "v1", EMPTY_BODY);
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[entry]);

        let manifest =
            manifest_with_implements(r#"{ name: "empty_contract", tag: "v1", link_id: "noop" }"#);
        let out = resolve_implements(&manifest, &Interfaces::default(), &dirs, None, &|_| {})
            .expect("degenerate coverage passes");
        assert!(out.is_empty());
    }

    #[test]
    fn cache_miss_suggests_repo_refresh() {
        // Empty cache; any lookup misses.
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache::<repo_cache::ContractCacheEntry>(&[]);
        let manifest =
            manifest_with_implements(r#"{ name: "depth_camera", tag: "v1", link_id: "cam" }"#);

        let err = resolve_implements(&manifest, &Interfaces::default(), &dirs, None, &|_| {})
            .expect_err("miss must error")
            .to_string();
        assert!(
            err.contains("`depth_camera:v1`") && err.contains("peppy repo refresh"),
            "missing-from-cache error should name the entry and suggest refresh, got: {err}"
        );
    }

    /// Services and actions resolve through the same entry-driven path with
    /// origins stamped, including the contract-declared action shape and the
    /// failure kinds that each member of the contract lists.
    #[test]
    fn resolves_service_and_action_members_with_origin() {
        const ARM_BODY: &str = r#"{
            peppy_schema: "contract/v1",
            manifest: { name: "arm", tag: "v1", description: ["A test contract."] },
            failure_kinds: { leader_streaming: "A leader streams a limb of the goal" },
            interfaces: {
                services: [ { name: "control", description: "A test service." } ],
                actions: [ { name: "move_arm", description: "A test action.", failure_kinds: ["leader_streaming"] } ]
            }
        }"#;
        let tmp = TempDir::new().unwrap();
        let entry = seed_contract(tmp.path(), "arm", "v1", ARM_BODY);
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[entry]);

        let manifest = manifest_with_implements(r#"{ name: "arm", tag: "v1", link_id: "arm" }"#);
        let interfaces = interfaces_from(
            r#"{
                services: { exposes: [{ link_id: "arm", name: "control" }] },
                actions: { exposes: [{ link_id: "arm", name: "move_arm" }] },
            }"#,
        );

        let out =
            resolve_implements(&manifest, &interfaces, &dirs, None, &|_| {}).expect("happy path");

        let mut saw_service = false;
        let mut saw_action = false;
        for entry in &out {
            match entry.interface() {
                InterfaceVariant::ExposedService {
                    service,
                    origin: Some(o),
                } => {
                    assert_eq!(service.name, "control");
                    assert_eq!(o.contract_name, "arm");
                    assert_eq!(o.contract_tag, "v1");
                    assert!(
                        !o.failure_kinds
                            .of(MemberSection::Service, "control")
                            .allows("leader_streaming"),
                        "a member that lists no kind gives the kinds of peppy"
                    );
                    saw_service = true;
                }
                InterfaceVariant::ExposedAction {
                    action,
                    origin: Some(o),
                } => {
                    assert_eq!(action.name, "move_arm");
                    assert_eq!(o.contract_name, "arm");
                    assert_eq!(o.contract_tag, "v1");
                    assert!(
                        o.failure_kinds
                            .of(MemberSection::Action, "move_arm")
                            .allows("leader_streaming")
                    );
                    saw_action = true;
                }
                other => panic!("unexpected resolved variant: {other:?}"),
            }
        }
        assert!(saw_service, "service should be resolved with origin");
        assert!(saw_action, "action should be resolved with origin");
    }

    /// A contract keeping its joint vectors generic, with one array it pins
    /// itself (`position`), so tests can tell a pin that lands from one the
    /// document refuses.
    const LIMB_MOTION_V1_BODY: &str = r#"{
        peppy_schema: "contract/v1",
        manifest: { name: "limb_motion", tag: "v1", description: ["A test contract."] },
        interfaces: {
            topics: [
                {
                    name: "joint_states",
                    description: "A test topic.",
                    message_format: { positions: { $type: "array", $items: "f64" } }
                }
            ],
            actions: [
                {
                    name: "move_arm_joints",
                    description: "A test action.",
                    goal_service: {
                        request_message_format: {
                            arm_id: "u8",
                            joint_positions: { $type: "array", $items: "f64" },
                        }
                    },
                    result_service: {
                        response_message_format: {
                            final_joint_positions: { $type: "array", $items: "f64" },
                            position: { $type: "array", $items: "f64", $length: 3 },
                        }
                    }
                }
            ]
        }
    }"#;

    fn array_length(format: Option<&config::node::MessageFormat>, field: &str) -> Option<usize> {
        let format = format.expect("the format is declared");
        let config::node::SchemaType::Array(array) = &format.0[field] else {
            panic!("`{field}` should be an array");
        };
        array.length
    }

    fn refinement_mismatches(err: ImplementsError) -> Vec<RefinementMismatch> {
        match err {
            ImplementsError::Refinement(mismatches) => mismatches,
            other => panic!("expected refinement mismatches, got: {other}"),
        }
    }

    /// The entry's `refine` block lands on the resolved member: the pinned
    /// arrays gain their length, every other field stays as the contract
    /// declares it, and the origin is stamped as for an unrefined entry.
    #[test]
    fn refine_pins_generic_arrays_of_the_resolved_member() {
        let tmp = TempDir::new().unwrap();
        let entry = seed_contract(tmp.path(), "limb_motion", "v1", LIMB_MOTION_V1_BODY);
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[entry]);

        let manifest =
            manifest_with_implements(r#"{ name: "limb_motion", tag: "v1", link_id: "moves" }"#);
        let interfaces = interfaces_from(
            r#"{
                topics: { emits: [
                    { link_id: "moves", name: "joint_states", refine: { message_format: { positions: { $length: 7 } } } },
                ] },
                actions: { exposes: [
                    {
                        link_id: "moves",
                        name: "move_arm_joints",
                        refine: {
                            goal_service: { request_message_format: { joint_positions: { $length: 7 } } },
                            result_service: { response_message_format: { final_joint_positions: { $length: 7 } } },
                        },
                    },
                ] },
            }"#,
        );

        let out = resolve_implements(&manifest, &interfaces, &dirs, None, &|_| {})
            .expect("admissible refinements resolve");
        assert_eq!(out.len(), 2);
        for resolved in &out {
            match resolved.interface() {
                InterfaceVariant::EmittedTopic {
                    topic,
                    origin: Some(origin),
                } => {
                    assert_eq!(
                        array_length(topic.message_format.as_ref(), "positions"),
                        Some(7)
                    );
                    assert_eq!(origin.link_id, "moves");
                }
                InterfaceVariant::ExposedAction {
                    action,
                    origin: Some(origin),
                } => {
                    let goal = action.goal_service.as_ref().unwrap();
                    let request = goal.request_message_format.as_ref();
                    assert_eq!(array_length(request, "joint_positions"), Some(7));
                    assert_matches!(
                        request.unwrap().0["arm_id"],
                        config::node::SchemaType::Type(config::node::TypeToken::U8),
                        "unpinned fields stay as the contract declares them"
                    );
                    let response = action
                        .result_service
                        .as_ref()
                        .unwrap()
                        .response_message_format
                        .as_ref();
                    assert_eq!(array_length(response, "final_joint_positions"), Some(7));
                    assert_eq!(array_length(response, "position"), Some(3));
                    assert_eq!(origin.contract_name, "limb_motion");
                }
                other => panic!("unexpected resolved variant: {other:?}"),
            }
        }
    }

    /// Every pin the member refuses is reported for the entry at once, with
    /// the path inside the member, and the report names the contract and
    /// slot the entry resolved through.
    #[test]
    fn inadmissible_refine_is_reported_per_entry_with_every_problem() {
        use config::node::RefinementProblemKind;

        let tmp = TempDir::new().unwrap();
        let entry = seed_contract(tmp.path(), "limb_motion", "v1", LIMB_MOTION_V1_BODY);
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[entry]);

        let manifest =
            manifest_with_implements(r#"{ name: "limb_motion", tag: "v1", link_id: "moves" }"#);
        let interfaces = interfaces_from(
            r#"{
                topics: { emits: [{ link_id: "moves", name: "joint_states" }] },
                actions: { exposes: [
                    {
                        link_id: "moves",
                        name: "move_arm_joints",
                        refine: {
                            goal_service: { request_message_format: {
                                arm_id: { $length: 1 },
                                joint_positions: { $length: 7 },
                                missing: { $length: 2 },
                            } },
                            result_service: { response_message_format: { position: { $length: 3 } } },
                        },
                    },
                ] },
            }"#,
        );

        let mismatches = refinement_mismatches(
            resolve_implements(&manifest, &interfaces, &dirs, None, &|_| {})
                .expect_err("inadmissible pins must be rejected"),
        );
        assert_eq!(mismatches.len(), 1);
        let mismatch = &mismatches[0];
        assert_eq!(mismatch.name, "move_arm_joints");
        assert_eq!(mismatch.link_id, "moves");
        assert_eq!(mismatch.document, "contract `limb_motion:v1`");
        let reported: Vec<(&str, &RefinementProblemKind)> = mismatch
            .problems
            .iter()
            .map(|problem| (problem.path.as_str(), &problem.kind))
            .collect();
        assert_eq!(
            reported,
            vec![
                (
                    "goal_service.request_message_format.arm_id",
                    &RefinementProblemKind::NotAnArray {
                        declared: "a `u8`".to_string()
                    }
                ),
                (
                    "goal_service.request_message_format.missing",
                    &RefinementProblemKind::UnknownField
                ),
                (
                    "result_service.response_message_format.position",
                    &RefinementProblemKind::AlreadyFixed { length: 3 }
                ),
            ]
        );
        let rendered = mismatch.to_string();
        for needle in [
            "entry `move_arm_joints` (link_id `moves`) refines contract `limb_motion:v1`",
            "`goal_service.request_message_format.arm_id`: `$length` and `$items` apply to arrays, but the document declares a `u8`",
            "`result_service.response_message_format.position`: the document already fixes the length at 3",
        ] {
            assert!(
                rendered.contains(needle),
                "expected `{needle}` in: {rendered}"
            );
        }
    }

    /// A refined entry still counts toward coverage, and a coverage failure
    /// is what gets reported while one exists: the refinement report waits
    /// until the slot lists the right members.
    #[test]
    fn coverage_is_reported_before_refinement_problems() {
        let tmp = TempDir::new().unwrap();
        let entry = seed_contract(tmp.path(), "limb_motion", "v1", LIMB_MOTION_V1_BODY);
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[entry]);

        let manifest =
            manifest_with_implements(r#"{ name: "limb_motion", tag: "v1", link_id: "moves" }"#);
        // `joint_states` is missing, and the one entry present pins a field
        // the contract does not declare.
        let interfaces = interfaces_from(
            r#"{ actions: { exposes: [
                {
                    link_id: "moves",
                    name: "move_arm_joints",
                    refine: { goal_service: { request_message_format: { missing: { $length: 2 } } } },
                },
            ] } }"#,
        );

        let err = resolve_implements(&manifest, &interfaces, &dirs, None, &|_| {})
            .expect_err("the slot is not fully implemented");
        let ImplementsError::Coverage(mismatches) = err else {
            panic!("coverage must be reported first, got: {err}");
        };
        assert_eq!(mismatches.len(), 1);
        assert_eq!(mismatches[0].missing, vec!["joint_states (topic)"]);
        assert!(
            mismatches[0].duplicated.is_empty() && mismatches[0].unknown.is_empty(),
            "the refined entry counts as visiting its member: {:?}",
            mismatches[0]
        );
    }

    #[test]
    fn sha256_drift_is_rejected() {
        let tmp = TempDir::new().unwrap();
        let entry = seed_contract(tmp.path(), "depth_camera", "v1", DEPTH_V1_BODY);
        // Rewrite the underlying file so its fingerprint no longer matches
        // the cache's `sha256`, i.e. the cache thinks the file is X but it
        // is now Y. resolve_implements must catch this.
        fs::write(
            entry.origin.path_str().as_ref(),
            DEPTH_V1_BODY.replace("video_stream", "video_stream_v2"),
        )
        .unwrap();
        // Keep the stale (pre-rewrite) sha256 in the cache entry. We need to
        // ensure load_contract_cache trusts it.
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[entry]);

        let manifest =
            manifest_with_implements(r#"{ name: "depth_camera", tag: "v1", link_id: "cam" }"#);
        let interfaces =
            interfaces_from(r#"{ topics: { emits: [{ link_id: "cam", name: "video_stream" }] } }"#);
        let err = resolve_implements(&manifest, &interfaces, &dirs, None, &|_| {})
            .expect_err("drift must error")
            .to_string();
        assert!(
            err.contains("drifted") && err.contains("peppy repo refresh"),
            "drift error should mention drift + refresh, got: {err}"
        );
    }

    /// A contract cache holding `depth_camera:v1` with fingerprint `sha256`,
    /// sourced from a local git repository that commits [`DEPTH_V1_BODY`] at
    /// `cameras/depth_camera.json5`. Returns the peppy root after the temp
    /// dirs that hold it and the repository, which must outlive the test.
    fn git_sourced_depth_camera(
        sha256: daemon_config::repository::ManifestFingerprint,
    ) -> (TempDir, TempDir, PeppyDirs) {
        let source_parent = TempDir::new().unwrap();
        let source_repo_dir = source_parent.path().join("contracts_hub");
        fs::create_dir_all(&source_repo_dir).expect("create source repo dir");
        let (branch, commit) = init_repo_with_file(
            &source_repo_dir,
            "cameras/depth_camera.json5",
            DEPTH_V1_BODY,
        );
        let entry = repo_cache::ContractCacheEntry {
            contract_name: daemon_config::repository::ItemName::parse("depth_camera").unwrap(),
            tag: daemon_config::repository::ItemTag::parse("v1").unwrap(),
            sha256,
            origin: repo_cache::EntryOrigin::Git {
                repo_url: source_repo_dir.display().to_string(),
                read_ref: Some(core_node_api::encoding::ReadRef::Named(branch.clone())),
                repo_ref: Some(branch),
                commit,
                path: daemon_config::repository::RepoRelativePath::parse(
                    "cameras/depth_camera.json5",
                )
                .unwrap(),
            },
            repo_id: 0,
            descriptions: crate::services::repo::cache::test_support::descriptions("test contract"),
        };
        let (peppy_tmp, dirs) = peppy_dirs_with_cache(&[entry]);
        (peppy_tmp, source_parent, dirs)
    }

    /// A `manifest.implements` slot whose cache record is git-sourced (so
    /// `entry.path` is repo-relative) must materialize the checkout via
    /// `ensure_checkout` and read from the joined absolute path, not from
    /// CWD.
    #[test]
    fn resolve_implements_git_sourced_contract_reads_from_checkout() {
        let (_peppy_tmp, _source_parent, dirs) = git_sourced_depth_camera(
            daemon_config::repository::ManifestFingerprint::of_bytes(DEPTH_V1_BODY.as_bytes()),
        );

        let manifest =
            manifest_with_implements(r#"{ name: "depth_camera", tag: "v1", link_id: "cam" }"#);
        let interfaces =
            interfaces_from(r#"{ topics: { emits: [{ link_id: "cam", name: "video_stream" }] } }"#);

        let out = resolve_implements(&manifest, &interfaces, &dirs, None, &|_| {})
            .expect("git-sourced implements should resolve");
        assert_eq!(out.len(), 1, "should pull the one video_stream topic");
        match out[0].interface() {
            InterfaceVariant::EmittedTopic {
                topic,
                origin: Some(o),
            } => {
                assert_eq!(topic.name, "video_stream");
                assert_eq!(o.contract_name, "depth_camera");
                assert_eq!(o.contract_tag, "v1");
            }
            other => panic!("expected EmittedTopic with origin, got {other:?}"),
        }
    }

    /// Companion to the git happy-path test: proves the drift fingerprint
    /// check runs against the *resolved* (checkout-joined) path, not just
    /// the cache record. Pinning a stale sha256 in the cache must still
    /// trigger the drift error even when the on-disk content lives in a
    /// git checkout the resolver has to materialize first.
    #[test]
    fn resolve_implements_git_sourced_drift_detected() {
        // Deliberately wrong fingerprint; must trigger drift detection.
        let (_peppy_tmp, _source_parent, dirs) = git_sourced_depth_camera(
            daemon_config::repository::ManifestFingerprint::parse(&"0".repeat(64)).unwrap(),
        );

        let manifest =
            manifest_with_implements(r#"{ name: "depth_camera", tag: "v1", link_id: "cam" }"#);
        let interfaces =
            interfaces_from(r#"{ topics: { emits: [{ link_id: "cam", name: "video_stream" }] } }"#);

        let err = resolve_implements(&manifest, &interfaces, &dirs, None, &|_| {})
            .expect_err("git-sourced drift must error")
            .to_string();
        assert!(
            err.contains("drifted") && err.contains("peppy repo refresh"),
            "drift error should mention drift + refresh, got: {err}"
        );
    }

    #[test]
    fn consumed_service_with_response_only_format_resolves() {
        const UVC_V1_BODY: &str = r#"{
            peppy_schema: "contract/v1",
            manifest: { name: "uvc_camera", tag: "v1", description: ["A test contract."] },
            interfaces: {
                services: [
                    {
                        name: "video_stream_info",
                        description: "A test service.",
                        response_message_format: {
                            width: "u32",
                            height: "u32",
                            frames_per_second: "u8",
                        }
                    }
                ]
            }
        }"#;

        let tmp = TempDir::new().unwrap();
        let entry = seed_contract(tmp.path(), "uvc_camera", "v1", UVC_V1_BODY);
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[entry]);

        let manifest: Manifest = json5::from_str(
            r#"{
                name: "uvc_consumer",
                tag: "v1",
                description: ["A test node."],
                depends_on: {
                    contracts: [
                        { name: "uvc_camera", tag: "v1", link_id: "camera" }
                    ]
                }
            }"#,
        )
        .expect("manifest parses");
        let cfg: Interfaces = json5::from_str(
            r#"{
                services: {
                    consumes: [
                        { link_id: "camera", name: "video_stream_info" }
                    ]
                }
            }"#,
        )
        .expect("interfaces parses");

        let out = collect_consumed_interfaces(&manifest, &cfg, |_, _| None, &dirs, None, &|_| {})
            .expect("response-only service must resolve");

        assert_eq!(
            out.len(),
            1,
            "expected exactly one ConsumedService, got {} entries (a response-only \
             service must not be dropped)",
            out.len()
        );
        match out[0].interface() {
            InterfaceVariant::ConsumedService {
                service,
                request_format,
                response_format,
                ..
            } => {
                assert_eq!(service.name, "video_stream_info");
                assert!(
                    request_format.0.is_empty(),
                    "response-only service should have empty request format"
                );
                assert_eq!(
                    response_format.0.len(),
                    3,
                    "response format should preserve all three declared fields"
                );
            }
            other => panic!("expected ConsumedService variant, got {other:?}"),
        }
    }

    /// The category partition, end to end: a node holding a pairing slot AND
    /// a contract dependency must route each entry to exactly one collector.
    ///
    /// This is the regression this whole design is most exposed to. Admitting
    /// pairing `link_ids` into the consumed collector would either drop them
    /// (the consumed dependency lookup knows only node and contract kinds) or
    /// land them in the flat `consumed_topics` namespace, splitting a slot's
    /// two directions across unrelated module trees.
    #[test]
    fn pairing_and_contract_entries_route_to_separate_collectors() {
        const ARM_LINK_BODY: &str = r#"{
            peppy_schema: "pairing/v1",
            manifest: { name: "arm_link", tag: "v1", description: ["A test pairing."] },
            roles: ["controller", "arm"],
            topics: [
                { emitted_by: "controller", name: "joint_commands", description: "A test topic." },
                { emitted_by: "arm", name: "joint_states", description: "A test topic." }
            ]
        }"#;

        // One PeppyDirs holding both caches, so `collect_all_deployment_interfaces`
        // can resolve the contract and the pairing document in one pass.
        let tmp = TempDir::new().unwrap();
        let contract = seed_contract(tmp.path(), "depth_camera", "v1", DEPTH_V1_BODY);
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[contract]);
        let pairing_path = tmp.path().join("arm_link_v1.json5");
        fs::write(&pairing_path, ARM_LINK_BODY).expect("write pairing doc");
        let pairing_entry = repo_cache::PairingCacheEntry {
            pairing_name: daemon_config::repository::ItemName::parse("arm_link").unwrap(),
            tag: daemon_config::repository::ItemTag::parse("v1").unwrap(),
            sha256: daemon_config::repository::ManifestFingerprint::of_bytes(
                ARM_LINK_BODY.as_bytes(),
            ),
            origin: repo_cache::EntryOrigin::Fs { path: pairing_path },
            repo_id: 0,
            descriptions: crate::services::repo::cache::test_support::descriptions("test pairing"),
        };
        repo_cache::write_repo_cache(&dirs, &[pairing_entry]).expect("write pairing cache");

        // The relay shape plus a pairing: one implements slot, one contract
        // dependency on the same contract, and one pairing slot. All three
        // collectors run, and each must claim exactly its own entries.
        let manifest: Manifest = json5::from_str(
            r#"{
                name: "robot_arm", tag: "v1", description: ["A test node."],
                implements: [{ name: "depth_camera", tag: "v1", link_id: "cam_out" }],
                depends_on: {
                    contracts: [{ name: "depth_camera", tag: "v1", link_id: "cam_in" }],
                    pairings: [{ name: "arm_link", tag: "v1", role: "arm", link_id: "controller" }]
                }
            }"#,
        )
        .expect("manifest parses");
        let cfg = interfaces_from(
            r#"{ topics: {
                emits: [
                    { link_id: "cam_out", name: "video_stream" },
                    { link_id: "controller", name: "joint_states" },
                ],
                consumes: [
                    { link_id: "controller", name: "joint_commands" },
                    { link_id: "cam_in", name: "video_stream" },
                ],
            } }"#,
        );

        let out =
            collect_all_deployment_interfaces(&manifest, &cfg, |_, _| None, &dirs, None, &|_| {})
                .expect("all three kinds resolve together");

        let mut emitted_topics = Vec::new();
        let mut peer_emitted = Vec::new();
        let mut peer_consumed = Vec::new();
        let mut consumed_topics = Vec::new();
        for interface in &out {
            match interface.interface() {
                InterfaceVariant::EmittedTopic { topic, .. } => {
                    emitted_topics.push(topic.name.as_str());
                }
                InterfaceVariant::PeerEmittedTopic { topic, .. } => {
                    peer_emitted.push(topic.name.as_str());
                }
                InterfaceVariant::PeerConsumedTopic { topic, .. } => {
                    peer_consumed.push(topic.name.as_str());
                }
                InterfaceVariant::ConsumedTopic { topic, .. } => {
                    consumed_topics.push(topic.name.as_str());
                }
                other => panic!("unexpected variant {other:?}"),
            }
        }
        assert_eq!(peer_emitted, vec!["joint_states"]);
        assert_eq!(peer_consumed, vec!["joint_commands"]);
        assert_eq!(
            emitted_topics,
            vec!["video_stream"],
            "the pairing emit must not be counted against the implements slot"
        );
        assert_eq!(
            consumed_topics,
            vec!["video_stream"],
            "the contract topic is the ONLY entry that may reach the consumed collector"
        );
        assert_eq!(out.len(), 4, "no entry may be collected twice: {out:?}");
    }

    /// A consumed entry naming no member of its contract is refused, not
    /// dropped, so a typo cannot produce a missing module and a successful
    /// sync. Nothing upstream sees contract `link_ids`, so this is the only
    /// place it can be reported.
    #[test]
    fn consumed_entry_absent_from_contract_is_rejected() {
        let tmp = TempDir::new().unwrap();
        let entry = seed_contract(tmp.path(), "depth_camera", "v1", DEPTH_V1_BODY);
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[entry]);

        let manifest: Manifest = json5::from_str(
            r#"{
                name: "camera_consumer", tag: "v1", description: ["A test node."],
                depends_on: {
                    contracts: [{ name: "depth_camera", tag: "v1", link_id: "cam" }]
                }
            }"#,
        )
        .expect("manifest parses");
        let cfg = interfaces_from(
            r#"{ topics: { consumes: [{ link_id: "cam", name: "video_strem" }] } }"#,
        );

        let err = collect_consumed_interfaces(&manifest, &cfg, |_, _| None, &dirs, None, &|_| {})
            .expect_err("a name absent from the contract must not be dropped silently");
        for needle in [
            "video_strem",
            "cam",
            "depth_camera",
            "v1",
            "topics.consumes",
        ] {
            assert!(
                err.contains(needle),
                "error must name the entry, the slot and the document, missing {needle}: {err}"
            );
        }
    }

    /// The retention a producer declares reaches the consumer's generated
    /// subscription, through a contract and through a node dependency.
    #[test]
    fn a_consumed_topic_takes_the_retention_its_producer_declares() {
        let tmp = TempDir::new().unwrap();
        let entry = seed_contract(
            tmp.path(),
            "robot_state",
            "v1",
            r#"{
                peppy_schema: "contract/v1",
                manifest: { name: "robot_state", tag: "v1", description: ["A test contract."] },
                interfaces: {
                    topics: [
                        { name: "robot_mode", description: "A test topic.", retention: { latest: 3 }, message_format: { mode: "string" } },
                        { name: "joint_state", description: "A test topic.", message_format: { position: "f64" } },
                    ]
                }
            }"#,
        );
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[entry]);
        let arm: config::node::NodeConfig = config::node::NodeConfigParser::from_content(
            r#"{
                peppy_schema: "node/v1",
                manifest: { name: "arm", tag: "v1", description: ["A test node."] },
                interfaces: {
                    topics: { emits: [
                        { name: "calibration", description: "A test topic.", retention: { latest: 1 }, message_format: { offset: "f64" } },
                        { name: "telemetry", description: "A test topic.", message_format: { load: "f64" } },
                    ] },
                },
                execution: { language: "rust", run_cmd: ["./bin"] },
            }"#,
        )
        .expect("producer parses");
        let manifest: Manifest = json5::from_str(
            r#"{
                name: "panel", tag: "v1", description: ["A test node."],
                depends_on: {
                    nodes: [{ name: "arm", tag: "v1", link_id: "arm" }],
                    contracts: [{ name: "robot_state", tag: "v1", link_id: "robot" }]
                }
            }"#,
        )
        .expect("manifest parses");
        let cfg = interfaces_from(
            r#"{ topics: { consumes: [
                { link_id: "robot", name: "robot_mode" },
                { link_id: "robot", name: "joint_state" },
                { link_id: "arm", name: "calibration" },
                { link_id: "arm", name: "telemetry" },
            ] } }"#,
        );

        let out = collect_consumed_interfaces(
            &manifest,
            &cfg,
            |name, _| (name == "arm").then(|| arm.clone()),
            &dirs,
            None,
            &|_| {},
        )
        .expect("every consumed topic resolves");

        let retentions: Vec<(&str, config::node::TopicRetention)> = out
            .iter()
            .map(|interface| match interface.interface() {
                InterfaceVariant::ConsumedTopic {
                    topic, retention, ..
                } => (topic.name.as_str(), *retention),
                other => panic!("expected ConsumedTopic, got {other:?}"),
            })
            .collect();
        let latest = |depth| config::node::TopicRetention::latest(depth).expect("a depth in range");
        assert_eq!(
            retentions,
            [
                ("robot_mode", latest(3)),
                ("joint_state", config::node::TopicRetention::LiveOnly),
                ("calibration", latest(1)),
                ("telemetry", config::node::TopicRetention::LiveOnly),
            ]
        );
    }

    /// Contract fixture for the consumed-action tests: one full member
    /// (goal request/response, feedback, result) and one minimal member
    /// (goal request and result only).
    const ARM_ACTIONS_V1_BODY: &str = r#"{
        peppy_schema: "contract/v1",
        manifest: { name: "arm_actions", tag: "v1", description: ["A test contract."] },
        failure_kinds: { unreachable: "No plan to the target" },
        interfaces: {
            actions: [
                {
                    name: "move_arm",
                    description: "A test action.",
                    goal_service: {
                        request_message_format: { task: "string" },
                        response_message_format: { accepted: "bool" }
                    },
                    feedback_topic: {
                        qos_profile: "standard",
                        message_format: { frames_done: "u64" }
                    },
                    result_service: {
                        response_message_format: { success: "bool" }
                    },
                    failure_kinds: ["unreachable"]
                },
                {
                    name: "wave",
                    description: "A test action.",
                    goal_service: {
                        request_message_format: { times: "u8" }
                    },
                    result_service: {
                        response_message_format: { success: "bool" }
                    }
                }
            ]
        }
    }"#;

    /// The consumer-side contract action path: a `depends_on.contracts` slot
    /// consuming a contract-declared action must resolve every action message
    /// format (goal request/response, feedback, result) from the contract
    /// document, and carry a contract-origin dependency so codegen addresses
    /// the producer as a contract.
    #[test]
    fn consumed_action_via_contract_resolves() {
        let tmp = TempDir::new().unwrap();
        let entry = seed_contract(tmp.path(), "arm_actions", "v1", ARM_ACTIONS_V1_BODY);
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[entry]);

        let manifest = arm_actions_consumer_manifest();
        let cfg =
            interfaces_from(r#"{ actions: { consumes: [{ link_id: "arm", name: "move_arm" }] } }"#);

        let out = collect_consumed_interfaces(&manifest, &cfg, |_, _| None, &dirs, None, &|_| {})
            .expect("contract-declared action must resolve");

        assert_eq!(out.len(), 1, "expected exactly one ConsumedAction: {out:?}");
        match out[0].interface() {
            InterfaceVariant::ConsumedAction {
                action,
                messages,
                dependency,
            } => {
                assert_eq!(action.name, "move_arm");
                let goal_request = messages
                    .goal_request
                    .as_ref()
                    .expect("goal request format must come from the contract");
                assert_eq!(goal_request.0.len(), 1, "goal request should carry `task`");
                assert!(
                    messages.goal_response.is_some(),
                    "goal response format must come from the contract"
                );
                assert!(
                    messages.feedback.is_some(),
                    "feedback format must come from the contract"
                );
                assert!(
                    messages.result_response.is_some(),
                    "result format must come from the contract"
                );
                let origin = dependency
                    .origin
                    .as_ref()
                    .expect("a contract slot must resolve to a contract-origin dependency");
                assert_eq!(origin.contract_name, "arm_actions");
                assert_eq!(origin.contract_tag, "v1");
                let kinds = dependency.member_failure_kinds(MemberSection::Action, "move_arm");
                assert!(
                    kinds.allows("unreachable"),
                    "the consumed member takes the failure kinds of its contract that it lists"
                );
                assert!(kinds.allows("rejected"), "and the kinds of peppy");
                assert!(
                    !dependency
                        .member_failure_kinds(MemberSection::Action, "wave")
                        .allows("unreachable"),
                    "a member that lists no kind gives the kinds of peppy only"
                );
            }
            other => panic!("expected ConsumedAction variant, got {other:?}"),
        }
    }

    fn arm_actions_consumer_manifest() -> Manifest {
        json5::from_str(
            r#"{
                name: "arm_consumer", tag: "v1", description: ["A test node."],
                depends_on: {
                    contracts: [{ name: "arm_actions", tag: "v1", link_id: "arm" }]
                }
            }"#,
        )
        .expect("manifest parses")
    }

    fn limb_motion_consumer_manifest() -> Manifest {
        json5::from_str(
            r#"{
                name: "arm_consumer", tag: "v1", description: ["A test node."],
                depends_on: {
                    contracts: [{ name: "limb_motion", tag: "v1", link_id: "arm" }]
                }
            }"#,
        )
        .expect("manifest parses")
    }

    /// A consumer that knows the arm it is bound to pins the contract's
    /// generic arrays the same way an implementer does, on each consumed
    /// kind.
    #[test]
    fn consumed_contract_entries_apply_their_refine_blocks() {
        let tmp = TempDir::new().unwrap();
        let entry = seed_contract(tmp.path(), "limb_motion", "v1", LIMB_MOTION_V1_BODY);
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[entry]);
        let cfg = interfaces_from(
            r#"{
                topics: { consumes: [
                    { link_id: "arm", name: "joint_states", refine: { message_format: { positions: { $length: 7 } } } },
                ] },
                actions: { consumes: [
                    {
                        link_id: "arm",
                        name: "move_arm_joints",
                        refine: { goal_service: { request_message_format: { joint_positions: { $length: 7 } } } },
                    },
                ] },
            }"#,
        );

        let out = collect_consumed_interfaces(
            &limb_motion_consumer_manifest(),
            &cfg,
            |_, _| None,
            &dirs,
            None,
            &|_| {},
        )
        .expect("admissible refinements resolve");
        assert_eq!(out.len(), 2, "{out:?}");
        for resolved in &out {
            match resolved.interface() {
                InterfaceVariant::ConsumedTopic { message_format, .. } => {
                    assert_eq!(array_length(Some(message_format), "positions"), Some(7));
                }
                InterfaceVariant::ConsumedAction { messages, .. } => {
                    assert_eq!(
                        array_length(messages.goal_request.as_ref(), "joint_positions"),
                        Some(7)
                    );
                    assert_eq!(
                        array_length(messages.result_response.as_ref(), "final_joint_positions"),
                        None,
                        "an endpoint the block does not name stays generic"
                    );
                }
                other => panic!("unexpected resolved variant: {other:?}"),
            }
        }
    }

    /// Like a name absent from the contract, an inadmissible pin has no
    /// reporter upstream of this collector, so it is reported here with the
    /// entry, slot, contract, and every problem named.
    #[test]
    fn consumed_contract_entry_with_inadmissible_refine_is_rejected() {
        let tmp = TempDir::new().unwrap();
        let entry = seed_contract(tmp.path(), "limb_motion", "v1", LIMB_MOTION_V1_BODY);
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[entry]);
        let cfg = interfaces_from(
            r#"{ topics: { consumes: [
                { link_id: "arm", name: "joint_states", refine: { message_format: { positions: { $length: 7 }, nope: { $length: 1 } } } },
            ] } }"#,
        );

        let err = collect_consumed_interfaces(
            &limb_motion_consumer_manifest(),
            &cfg,
            |_, _| None,
            &dirs,
            None,
            &|_| {},
        )
        .expect_err("an inadmissible pin must not be dropped silently");
        for needle in [
            "entry `joint_states` (link_id `arm`) refines contract `limb_motion:v1`",
            "`message_format.nope`: the document declares no such field",
        ] {
            assert!(err.contains(needle), "expected `{needle}` in: {err}");
        }
    }

    /// A contract action without a feedback topic (and without a goal
    /// response) resolves with those formats absent instead of inventing
    /// them, so the generated consumer exposes no feedback API for a
    /// progress-free member.
    #[test]
    fn consumed_feedbackless_action_via_contract_resolves_without_feedback() {
        let tmp = TempDir::new().unwrap();
        let entry = seed_contract(tmp.path(), "arm_actions", "v1", ARM_ACTIONS_V1_BODY);
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[entry]);

        let manifest = arm_actions_consumer_manifest();
        let cfg =
            interfaces_from(r#"{ actions: { consumes: [{ link_id: "arm", name: "wave" }] } }"#);

        let out = collect_consumed_interfaces(&manifest, &cfg, |_, _| None, &dirs, None, &|_| {})
            .expect("feedback-less contract action must resolve");

        assert_eq!(out.len(), 1, "expected exactly one ConsumedAction: {out:?}");
        match out[0].interface() {
            InterfaceVariant::ConsumedAction {
                action, messages, ..
            } => {
                assert_eq!(action.name, "wave");
                assert!(messages.goal_request.is_some());
                assert!(
                    messages.goal_response.is_none(),
                    "an absent goal response must stay absent"
                );
                assert!(
                    messages.feedback.is_none(),
                    "an absent feedback topic must stay absent"
                );
                assert!(messages.result_response.is_some());
            }
            other => panic!("expected ConsumedAction variant, got {other:?}"),
        }
    }

    /// A consumed action naming no member of its contract is rejected with
    /// the same error shape as topics and services; nothing upstream sees
    /// contract `link_ids`, so this is the only place it can be reported.
    #[test]
    fn consumed_action_absent_from_contract_is_rejected() {
        let tmp = TempDir::new().unwrap();
        let entry = seed_contract(tmp.path(), "arm_actions", "v1", ARM_ACTIONS_V1_BODY);
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache(&[entry]);

        let manifest = arm_actions_consumer_manifest();
        let cfg =
            interfaces_from(r#"{ actions: { consumes: [{ link_id: "arm", name: "move_leg" }] } }"#);

        let err = collect_consumed_interfaces(&manifest, &cfg, |_, _| None, &dirs, None, &|_| {})
            .expect_err("a name absent from the contract must not be dropped silently");
        for needle in ["move_leg", "arm", "arm_actions", "v1", "actions.consumes"] {
            assert!(
                err.contains(needle),
                "error must name the entry, the slot and the document, missing {needle}: {err}"
            );
        }
    }

    /// The same typo against a NODE dependency is reported once, by
    /// `validate_dependency_specs` upstream. This collector stays silent so
    /// the user does not see it twice.
    #[test]
    fn unknown_node_dep_name_is_left_to_the_upstream_reporter() {
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache::<repo_cache::ContractCacheEntry>(&[]);

        let producer: config::node::NodeConfig = config::node::NodeConfigParser::from_content(
            r#"{
                peppy_schema: "node/v1",
                manifest: { name: "producer_node", tag: "v1", description: ["A test node."] },
                interfaces: {
                    topics: { emits: [{ name: "debug_stream", description: "A test topic.", message_format: { x: "f64" } }] },
                },
                execution: { language: "rust", run_cmd: ["./bin"] },
            }"#,
        )
        .expect("producer parses");
        let manifest: Manifest = json5::from_str(
            r#"{
                name: "consumer", tag: "v1", description: ["A test node."],
                depends_on: { nodes: [{ name: "producer_node", tag: "v1", link_id: "producer" }] }
            }"#,
        )
        .expect("manifest parses");
        let cfg = interfaces_from(
            r#"{ topics: { consumes: [{ link_id: "producer", name: "debug_strem" }] } }"#,
        );

        let out = collect_consumed_interfaces(
            &manifest,
            &cfg,
            |name, _| (name == "producer_node").then(|| producer.clone()),
            &dirs,
            None,
            &|_| {},
        )
        .expect("collection itself must not fail for a node dep");
        assert!(out.is_empty(), "nothing resolves, and nothing is reported");

        let upstream = config::node::validate_dependency_specs(
            &manifest,
            &cfg,
            "consumer",
            "v1",
            config::node::MissingDependencyPolicy::RequireResolvable,
            |name, _| (name == "producer_node").then(|| producer.clone()),
        );
        assert_eq!(
            upstream.len(),
            1,
            "exactly one reporter owns this error: {upstream:?}"
        );
    }

    /// Node-dependency consumption resolves the producer's NATIVE entries
    /// only; the same interface consumed via a contract dep is
    /// contract-addressed.
    #[test]
    fn node_dep_consumption_is_native_only() {
        let (_tmp_dirs, dirs) = peppy_dirs_with_cache::<repo_cache::ContractCacheEntry>(&[]);

        let producer: config::node::NodeConfig = config::node::NodeConfigParser::from_content(
            r#"{
                peppy_schema: "node/v1",
                manifest: {
                    name: "hybrid", tag: "v1", description: ["A test node."],
                    implements: [{ name: "depth_camera", tag: "v1", link_id: "cam" }],
                },
                interfaces: {
                    topics: { emits: [
                        { link_id: "cam", name: "video_stream" },
                        { name: "debug_stream", description: "A test topic.", message_format: { x: "f64" } },
                    ] },
                },
                execution: { language: "rust", run_cmd: ["./bin"] },
            }"#,
        )
        .expect("producer parses");

        let manifest: Manifest = json5::from_str(
            r#"{
                name: "consumer",
                tag: "v1",
                description: ["A test node."],
                depends_on: {
                    nodes: [ { name: "hybrid", tag: "v1", link_id: "producer" } ]
                }
            }"#,
        )
        .expect("manifest parses");

        // Native name resolves, node-addressed.
        let native_cfg: Interfaces = json5::from_str(
            r#"{ topics: { consumes: [{ link_id: "producer", name: "debug_stream" }] } }"#,
        )
        .unwrap();
        let out = collect_consumed_interfaces(
            &manifest,
            &native_cfg,
            |name, _| (name == "hybrid").then(|| producer.clone()),
            &dirs,
            None,
            &|_| {},
        )
        .expect("native consumption resolves");
        assert_eq!(out.len(), 1);
        match out[0].interface() {
            InterfaceVariant::ConsumedTopic { dependency, .. } => {
                assert!(
                    dependency.origin.is_none(),
                    "node-dep consumption must be node-addressed"
                );
                assert_eq!(
                    dependency.member_failure_kinds(MemberSection::Service, "hybrid"),
                    config::failure_kind::MemberFailureKinds::peppy_only(),
                    "a native member gives the kinds of peppy only"
                );
            }
            other => panic!("expected ConsumedTopic, got {other:?}"),
        }

        // Contract-backed-only name does not resolve through the node dep
        // (validate_dependency_specs reports the dedicated error upstream;
        // resolution simply finds no native offering here).
        let contract_backed_cfg: Interfaces = json5::from_str(
            r#"{ topics: { consumes: [{ link_id: "producer", name: "video_stream" }] } }"#,
        )
        .unwrap();
        let out = collect_consumed_interfaces(
            &manifest,
            &contract_backed_cfg,
            |name, _| (name == "hybrid").then(|| producer.clone()),
            &dirs,
            None,
            &|_| {},
        )
        .expect("collection itself does not fail");
        assert!(
            out.is_empty(),
            "a contract-backed-only name must not resolve through a node dep"
        );
    }
}

#[cfg(test)]
mod daemon_target_tests {
    //! Exercises the consumed side of a daemon target: a `depends_on.daemon`
    //! slot resolves to the document of its daemon interface as compiled
    //! into peppy, whatever the contract cache and the documents of an add
    //! hold, and its members resolve as the members of a contract slot do.

    use super::*;
    use crate::services::repo::cache::test_support::peppy_dirs_with_cache;
    use config::failure_kind::MemberSection;
    use config::node::{Interfaces, Manifest};
    use daemon_config::daemon_interface::DaemonInterface;
    use generator::InterfaceVariant;
    use tempfile::TempDir;

    /// A manifest whose daemon target `fleet` names the interface `name:tag`.
    fn director(name_and_tag: &str) -> Manifest {
        json5::from_str(&format!(
            r#"{{ name: "director", tag: "v1", description: ["A test node."], depends_on: {{
                daemon: [{{ {name_and_tag}, link_id: "fleet" }}]
            }} }}"#
        ))
        .expect("manifest parses")
    }

    /// `list` and `take` of `robot_leases:v1`, and its action `lease`.
    fn lease_holder() -> Interfaces {
        json5::from_str(
            r#"{
                services: { consumes: [
                    { link_id: "fleet", name: "list" },
                    { link_id: "fleet", name: "take" },
                ] },
                actions: { consumes: [{ link_id: "fleet", name: "lease" }] },
            }"#,
        )
        .expect("interfaces parse")
    }

    /// A contract cache that holds a document named `robot_leases:v1` whose one
    /// service is `list`, with another response: a daemon target never
    /// reads it.
    fn cache_with_a_robot_leases_contract(dir: &std::path::Path) -> (TempDir, PeppyDirs) {
        let body = r#"{
            peppy_schema: "contract/v1",
            manifest: { name: "robot_leases", tag: "v1", description: ["A test contract."] },
            interfaces: { services: [{ name: "list", description: "A test service.", response_message_format: { other: "u8" } }] },
        }"#;
        let path = dir.join("robot_leases_v1.json5");
        std::fs::write(&path, body).expect("write the contract");
        peppy_dirs_with_cache(&[repo_cache::ContractCacheEntry {
            contract_name: daemon_config::repository::ItemName::parse("robot_leases").unwrap(),
            tag: daemon_config::repository::ItemTag::parse("v1").unwrap(),
            sha256: daemon_config::repository::ManifestFingerprint::of_bytes(body.as_bytes()),
            origin: repo_cache::EntryOrigin::Fs { path },
            repo_id: 0,
            descriptions: crate::services::repo::cache::test_support::descriptions("test contract"),
        }])
    }

    /// The consumed members of a daemon target take their formats and their
    /// failure kinds from the compiled-in document of its interface, and
    /// address the daemon as the provider of `robot_leases:v1`, on a sync
    /// with the local caches and on an add with its documents alike.
    #[test]
    fn a_daemon_target_resolves_the_compiled_in_document_of_its_interface() {
        let tmp = TempDir::new().unwrap();
        let (_cache, dirs) = cache_with_a_robot_leases_contract(tmp.path());
        let manifest = director(r#"name: "robot_leases", tag: "v1""#);
        let document = DaemonInterface::RobotLeases.document();
        let added =
            crate::services::node::pins::ManifestDocuments::read(&dirs, &[], &manifest, &|_| {})
                .expect("a daemon target names no document that an add pins");

        for documents in [None, Some(&added)] {
            let out = collect_consumed_interfaces(
                &manifest,
                &lease_holder(),
                |_, _| None,
                &dirs,
                documents,
                &|_| {},
            )
            .expect("the members of robot_leases:v1 resolve");
            assert_eq!(out.len(), 3, "{out:?}");
            for interface in &out {
                let (name, dependency) = match interface.interface() {
                    InterfaceVariant::ConsumedService {
                        service,
                        request_format,
                        response_format,
                        dependency,
                    } => {
                        let declared = document
                            .interfaces
                            .services
                            .iter()
                            .find(|member| member.name == service.name)
                            .expect("a member of the document");
                        assert_eq!(
                            (request_format, response_format),
                            (
                                &declared.request_message_format.clone().unwrap_or_default(),
                                &declared.response_message_format.clone().unwrap_or_default(),
                            ),
                            "`{}` takes the formats of the compiled-in document",
                            service.name
                        );
                        (service.name.as_str(), dependency)
                    }
                    InterfaceVariant::ConsumedAction {
                        action,
                        messages,
                        dependency,
                    } => {
                        assert!(
                            messages.feedback.is_some(),
                            "the feedback of `lease` comes from the document"
                        );
                        (action.name.as_str(), dependency)
                    }
                    other => panic!("expected a consumed member, got {other:?}"),
                };
                let origin = dependency
                    .origin
                    .as_ref()
                    .expect("a daemon target addresses its producer as a contract provider");
                assert_eq!(
                    (
                        origin.link_id.as_str(),
                        origin.contract_name.as_str(),
                        origin.contract_tag.as_str()
                    ),
                    ("fleet", "robot_leases", "v1"),
                    "{name}"
                );
                assert_eq!(dependency.cardinality, config::node::Cardinality::One);
            }
            let take = out
                .iter()
                .find_map(|interface| match interface.interface() {
                    InterfaceVariant::ConsumedService {
                        service,
                        dependency,
                        ..
                    } if service.name == "take" => Some(dependency),
                    _ => None,
                })
                .expect("take resolves");
            let kinds = take.member_failure_kinds(MemberSection::Service, "take");
            assert!(
                kinds.allows("halted") && kinds.allows("leased"),
                "take gives the failure kinds of robot_leases:v1 that it lists"
            );
        }
    }

    /// A daemon target that names an interface this peppy does not serve is
    /// refused with the message of the registry, never looked up in the
    /// contract cache.
    #[test]
    fn a_daemon_target_of_an_unserved_interface_is_refused() {
        let tmp = TempDir::new().unwrap();
        let (_cache, dirs) = cache_with_a_robot_leases_contract(tmp.path());
        for (name_and_tag, expected) in [
            (
                r#"name: "robot_leases", tag: "v2""#,
                "daemon target `fleet`: daemon interface `robot_leases:v2` is not one this peppy \
                 serves; it serves `robot_leases` at tag `v1` only",
            ),
            (
                r#"name: "robots", tag: "v1""#,
                "daemon target `fleet`: daemon interface `robots:v1` is not one this peppy \
                 serves; it serves `robot_membership:v1`, `robot_leases:v1`",
            ),
        ] {
            let err = collect_consumed_interfaces(
                &director(name_and_tag),
                &lease_holder(),
                |_, _| None,
                &dirs,
                None,
                &|_| {},
            )
            .expect_err("the interface is refused");
            assert!(err.contains(expected), "`{expected}` is not in: {err}");
        }
    }

    /// A consumed entry naming no member of the daemon interface is refused
    /// and names the interface.
    #[test]
    fn a_consumed_entry_absent_from_the_daemon_interface_is_rejected() {
        let dirs = PeppyDirs::new(TempDir::new().unwrap().path().to_path_buf());
        let interfaces: Interfaces = json5::from_str(
            r#"{ services: { consumes: [{ link_id: "fleet", name: "take_all" }] } }"#,
        )
        .expect("interfaces parse");
        let err = collect_consumed_interfaces(
            &director(r#"name: "robot_leases", tag: "v1""#),
            &interfaces,
            |_, _| None,
            &dirs,
            None,
            &|_| {},
        )
        .expect_err("a name absent from the interface must not be dropped");
        assert_eq!(
            err,
            "`services.consumes` entry `take_all` (link_id `fleet`) names no member of daemon \
             interface `robot_leases:v1`"
        );
    }
}

#[cfg(test)]
mod two_way_contract_tests {
    //! Exercises the topics that the consumers of a contract emit, from the
    //! side of the node that implements the contract and from the side of one
    //! that depends on it.

    use super::implements_tests::seed_contract;
    use super::*;
    use crate::services::repo::cache::test_support::peppy_dirs_with_cache;
    use config::node::{Interfaces, Manifest, WriteAccess};
    use generator::InterfaceVariant;
    use tempfile::TempDir;

    const DRIVE_LINK: &str = r#"{
        peppy_schema: "contract/v1",
        manifest: { name: "drive_link", tag: "v1", description: ["A test contract."] },
        interfaces: { topics: [
            { name: "drive_states", description: "A test topic.", message_format: { x: "f64" } },
            { name: "drive_setpoints", description: "A test topic.", emitted_by: "consumer", qos_profile: "sensor_data", message_format: { speeds: { $type: "array", $items: "f64" } } },
            { name: "drive_trims", description: "A test topic.", emitted_by: "consumer", message_format: { x: "f64" } },
        ] },
    }"#;

    /// Everything that sync generates for a node with these `manifest` slots
    /// and `topics`, against `contract` as `drive_link:v1`.
    fn collect(
        contract: &str,
        slots: &str,
        topics: &str,
    ) -> Result<Vec<DeploymentInterface>, String> {
        let tmp = TempDir::new().expect("a temporary directory");
        let entry = seed_contract(tmp.path(), "drive_link", "v1", contract);
        let (_cache, dirs) = peppy_dirs_with_cache(&[entry]);
        let manifest: Manifest = json5::from_str(&format!(
            r#"{{ name: "a_node", tag: "v1", description: ["A test node."], {slots} }}"#
        ))
        .expect("the manifest parses");
        let interfaces: Interfaces =
            json5::from_str(&format!("{{ topics: {topics} }}")).expect("the interfaces parse");
        collect_all_deployment_interfaces(&manifest, &interfaces, |_, _| None, &dirs, None, &|_| {})
    }

    const IMPLEMENTS: &str = r#"implements: [{ name: "drive_link", tag: "v1", link_id: "base" }]"#;
    const DEPENDS: &str =
        r#"depends_on: { contracts: [{ name: "drive_link", tag: "v1", link_id: "base" }] }"#;

    fn names(topics: &[CommandTopic]) -> Vec<&str> {
        topics.iter().map(|topic| topic.name.as_str()).collect()
    }

    #[test]
    fn an_implementer_takes_every_command_of_its_contract_in_one_slot() {
        let out = collect(
            DRIVE_LINK,
            IMPLEMENTS,
            r#"{
                emits: [{ link_id: "base", name: "drive_states" }],
                consumes: [
                    { link_id: "base", name: "drive_setpoints", refine: { message_format: { speeds: { $length: 6 } } } },
                    { link_id: "base", name: "drive_trims" },
                ],
            }"#,
        )
        .expect("both sides of the contract are declared");

        let [emitted, device] = out.as_slice() else {
            panic!("expected the measurement and one device slot, got {out:?}");
        };
        assert!(
            matches!(emitted.interface(), InterfaceVariant::EmittedTopic { topic, origin: Some(_) } if topic.name == "drive_states"),
            "{emitted:?}"
        );
        let InterfaceVariant::DeviceSlot(slot) = device.interface() else {
            panic!("expected a device slot, got {device:?}");
        };
        assert_eq!(slot.origin.link_id, "base");
        assert_eq!(slot.origin.contract_name, "drive_link");
        assert_eq!(names(&slot.commands), ["drive_setpoints", "drive_trims"]);
        let setpoints = &slot.commands[0];
        assert_eq!(setpoints.qos_profile, config::node::QoSProfile::SensorData);
        assert!(
            matches!(
                setpoints.message_format.0.get("speeds"),
                Some(config::node::SchemaType::Array(array)) if array.length == Some(6)
            ),
            "the `refine` block pins the length: {setpoints:?}"
        );
    }

    #[test]
    fn an_implementer_declares_each_topic_on_the_side_that_uses_it() {
        let error = collect(
            DRIVE_LINK,
            IMPLEMENTS,
            r#"{
                emits: [{ link_id: "base", name: "drive_setpoints" }],
                consumes: [
                    { link_id: "base", name: "drive_states" },
                    { link_id: "base", name: "drive_horns" },
                ],
            }"#,
        )
        .expect_err("two topics on the wrong side, one unknown, one missing");
        for problem in [
            "missing: [drive_trims (topic)]",
            "unknown: [drive_horns]",
            "drive_setpoints (the consumers of the contract emit it, so it belongs in `topics.consumes`)",
            "drive_states (the node that implements the contract emits it, so it belongs in `topics.emits`)",
        ] {
            assert!(error.contains(problem), "{problem}: {error}");
        }
    }

    #[test]
    fn a_consumer_writes_and_reads_the_commands_that_it_declares() {
        for (write_access, expected) in [
            ("", WriteAccess::WhileLinked),
            (r#", write_access: "on_demand""#, WriteAccess::OnDemand),
        ] {
            let out = collect(
                DRIVE_LINK,
                &format!(
                    r#"depends_on: {{ contracts: [
                        {{ name: "drive_link", tag: "v1", link_id: "base"{write_access} }},
                        {{ name: "drive_link", tag: "v1", link_id: "watched" }},
                    ] }}"#
                ),
                r#"{
                    emits: [{ link_id: "base", name: "drive_setpoints" }],
                    consumes: [
                        { link_id: "base", name: "drive_states" },
                        { link_id: "base", name: "drive_trims" },
                        { link_id: "watched", name: "drive_setpoints" },
                    ],
                }"#,
            )
            .expect("a consumer declares what it uses");

            let [states, base, watched] = out.as_slice() else {
                panic!("expected the measurement and one slot per link, got {out:?}");
            };
            assert!(
                matches!(states.interface(), InterfaceVariant::ConsumedTopic { topic, .. } if topic.name == "drive_states"),
                "{states:?}"
            );
            let InterfaceVariant::CommandSlot(base) = base.interface() else {
                panic!("expected a command slot, got {base:?}");
            };
            let written = base.written.as_ref().expect("the slot emits");
            assert_eq!(written.access, expected);
            assert_eq!(names(&written.topics), ["drive_setpoints"]);
            assert_eq!(names(&base.read), ["drive_trims"]);
            let InterfaceVariant::CommandSlot(watched) = watched.interface() else {
                panic!("expected a command slot, got {watched:?}");
            };
            assert_eq!(watched.dependency.link_id, "watched");
            assert!(watched.written.is_none(), "a slot that emits nothing reads");
            assert_eq!(names(&watched.read), ["drive_setpoints"]);
        }
    }

    #[test]
    fn a_consumer_emits_the_topics_of_its_side_only() {
        for (topic, problem) in [
            ("drive_states", "read it through `topics.consumes`"),
            ("drive_horns", "names no member of contract `drive_link:v1`"),
        ] {
            let error = collect(
                DRIVE_LINK,
                DEPENDS,
                &format!(r#"{{ emits: [{{ link_id: "base", name: "{topic}" }}] }}"#),
            )
            .expect_err("the consumer does not emit this topic");
            assert!(
                error.contains(topic) && error.contains(problem),
                "{topic}: {error}"
            );
        }
    }

    /// A node may implement one contract and write to another one.
    #[test]
    fn an_implementer_may_also_write_to_a_dependency() {
        let out = collect(
            DRIVE_LINK,
            r#"implements: [{ name: "drive_link", tag: "v1", link_id: "own" }],
               depends_on: { contracts: [{ name: "drive_link", tag: "v1", link_id: "base" }] }"#,
            r#"{
                emits: [
                    { link_id: "own", name: "drive_states" },
                    { link_id: "base", name: "drive_setpoints" },
                ],
                consumes: [
                    { link_id: "own", name: "drive_setpoints" },
                    { link_id: "own", name: "drive_trims" },
                ],
            }"#,
        )
        .expect("each entry belongs to the slot that it names");
        let slots = |matches: fn(&InterfaceVariant) -> bool| {
            out.iter().filter(|i| matches(i.interface())).count()
        };
        assert_eq!(slots(|i| matches!(i, InterfaceVariant::DeviceSlot(_))), 1);
        assert_eq!(slots(|i| matches!(i, InterfaceVariant::CommandSlot(_))), 1);
        assert_eq!(
            slots(|i| matches!(i, InterfaceVariant::EmittedTopic { .. })),
            1
        );
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn a_command_needs_a_message_format() {
        let contract = r#"{
            peppy_schema: "contract/v1",
            manifest: { name: "drive_link", tag: "v1", description: ["A test contract."] },
            interfaces: { topics: [
                { name: "drive_setpoints", description: "A test topic.", emitted_by: "consumer" },
            ] },
        }"#;
        for (slots, topics) in [
            (
                IMPLEMENTS,
                r#"{ consumes: [{ link_id: "base", name: "drive_setpoints" }] }"#,
            ),
            (
                DEPENDS,
                r#"{ consumes: [{ link_id: "base", name: "drive_setpoints" }] }"#,
            ),
            (
                DEPENDS,
                r#"{ emits: [{ link_id: "base", name: "drive_setpoints" }] }"#,
            ),
        ] {
            let error =
                collect(contract, slots, topics).expect_err("nothing to decode a command with");
            assert!(
                error.contains("drive_setpoints") && error.contains("message_format"),
                "{topics}: {error}"
            );
        }
    }
}
