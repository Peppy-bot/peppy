//! The interfaces of one running instance, read from its pinned documents:
//! the members of the contracts its node implements and the members the node
//! declares itself, each with the message formats of its pinned manifest (a
//! contract's formats with the `refine` blocks of the manifest applied).
//! `peppy node call`, `echo` and `describe` read this model, never the code
//! of a node.

use crate::commands::{CALLER_INSTANCE_ID, request_failure_text};
use crate::context::DaemonConnection;
use crate::error::Error;
use config::RefinementMismatch;
use config::description::DocumentDescription;
use config::failure_kind::{MemberFailureKinds, MemberSection};
use config::mark::Marks;
use config::node::{
    InterfaceKind, LinkedMember, NativeEmittedTopic, NativeExposedAction, NativeExposedService,
    NodeConfig, NodeConfigParser,
};
use config::runtime::{EndpointMember, EndpointRef, Name};
use core_node_api::encoding::InstanceDocumentsRequest;
use core_node_api::encoding::{InstanceDocuments, PinnedDocument};
use daemon_config::format_quoted_list;
use peppy_codec::CodecError;
use peppy_codec::contract::{PeppyContract, PeppyContractParser, RefinedMember};
use peppylib::messaging::{ProducerRef, SenderTarget};
use serde::Serialize;
use serde::ser::{SerializeSeq, Serializer};
use std::collections::HashSet;
use std::time::Duration;

/// How long the daemon has to give the documents of an instance. It holds
/// them in memory, so this is the wait of `peppy node info`.
const DOCUMENTS_TIMEOUT: Duration = Duration::from_secs(30);

/// The interfaces of the instance `instance_id` of the daemon that `conn`
/// targets, read from the pinned documents the daemon gives. An instance
/// that the daemon does not run, or documents it cannot give, are errors of
/// the command.
pub(crate) async fn fetch(
    conn: &DaemonConnection<'_>,
    instance_id: &str,
) -> crate::error::Result<InstanceInterfaces> {
    let doing = format!("Failed to read the documents of instance `{instance_id}`");
    let documents = peppylib::core_node::transport::poll(
        &InstanceDocumentsRequest::new(instance_id),
        conn.messenger,
        &conn.core_node_name,
        CALLER_INSTANCE_ID,
        &conn.target_core_node,
        DOCUMENTS_TIMEOUT,
    )
    .await
    .map_err(|error| Error::ExecutionFailed(request_failure_text(&doing, &error)))?;
    InstanceInterfaces::from_documents(&documents)
        .map_err(|error| Error::ExecutionFailed(error.to_string()))
}

/// The interfaces of one instance, grouped by where each member comes from.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct InstanceInterfaces {
    pub instance_id: String,
    /// The daemon that runs the instance.
    pub core_node: String,
    /// The node, by its pinned manifest.
    pub node: DocumentIdentity,
    pub contracts: Vec<ContractInterfaces>,
    pub own_members: Vec<Member>,
}

/// A pinned document: its name, its tag, the SHA-256 of its content and
/// its description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct DocumentIdentity {
    pub name: String,
    pub tag: String,
    pub sha256: String,
    pub description: DocumentDescription,
}

impl DocumentIdentity {
    /// The identity of `document`, whose parsed form has `description`.
    fn new(document: &PinnedDocument, description: &DocumentDescription) -> Self {
        Self {
            name: document.name().to_owned(),
            tag: document.tag().to_owned(),
            sha256: document.sha256().to_owned(),
            description: description.clone(),
        }
    }
}

/// The members of one contract that the node implements through its slot
/// `link_id`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ContractInterfaces {
    #[serde(flatten)]
    pub contract: DocumentIdentity,
    pub link_id: Name,
    /// The named endpoints that the instance offers at the slot, each with the
    /// members of the contract. `None` for a slot that is one endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoints: Option<Vec<EndpointMember>>,
    pub members: Vec<Member>,
}

/// One topic, service or action, with the message formats of the pinned
/// manifest, in the shape a native entry of a manifest has.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Member {
    Topic(NativeEmittedTopic),
    Service(ServiceMember),
    Action(ActionMember),
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ServiceMember {
    #[serde(flatten)]
    pub service: NativeExposedService,
    /// The kinds of its contract that the service gives, beside the kinds
    /// of peppy.
    #[serde(serialize_with = "contract_kinds")]
    pub failure_kinds: MemberFailureKinds,
    /// The marks of the member in its contract, such as `moves_robot`.
    #[serde(skip_serializing_if = "Marks::is_empty")]
    pub marks: Marks,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ActionMember {
    #[serde(flatten)]
    pub action: NativeExposedAction,
    /// The kinds of its contract that the action gives, beside the kinds of
    /// peppy.
    #[serde(serialize_with = "contract_kinds")]
    pub failure_kinds: MemberFailureKinds,
    /// The marks of the member in its contract, such as `moves_robot`.
    #[serde(skip_serializing_if = "Marks::is_empty")]
    pub marks: Marks,
}

/// The kinds of the contract that a member gives, each with its meaning, in
/// the order of the contract. The kinds of peppy, which every member can
/// give, are not listed.
fn contract_kinds<S: Serializer>(
    kinds: &MemberFailureKinds,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Kind<'a> {
        kind: &'a str,
        meaning: &'a str,
    }
    let contract = kinds.contract_kinds();
    let mut seq = serializer.serialize_seq(Some(contract.iter().count()))?;
    for (kind, meaning) in contract.iter() {
        seq.serialize_element(&Kind {
            kind: kind.as_str(),
            meaning,
        })?;
    }
    seq.end()
}

impl Member {
    /// Whether the member has the mark `moves_robot` in its contract.
    pub(super) fn moves_robot(&self) -> bool {
        match self {
            Self::Topic(_) => false,
            Self::Service(service) => service.marks.moves_robot(),
            Self::Action(action) => action.marks.moves_robot(),
        }
    }

    pub(super) fn name(&self) -> &str {
        match self {
            Self::Topic(topic) => &topic.name,
            Self::Service(service) => &service.service.name,
            Self::Action(action) => &action.action.name,
        }
    }

    /// What the member does, as its contract or its node says.
    pub(super) fn description(&self) -> &config::description::Description {
        match self {
            Self::Topic(topic) => &topic.description,
            Self::Service(service) => &service.service.description,
            Self::Action(action) => &action.action.description,
        }
    }

    pub(super) fn kind(&self) -> InterfaceKind {
        match self {
            Self::Topic(_) => InterfaceKind::Topic,
            Self::Service(_) => InterfaceKind::Service,
            Self::Action(_) => InterfaceKind::Action,
        }
    }
}

impl ContractInterfaces {
    /// The endpoint of the slot that serves the members of `requested`, or of
    /// the slot itself when nothing is requested. `instance` offers the slot.
    fn endpoint(
        &self,
        instance: &str,
        requested: Option<&EndpointRef>,
    ) -> Result<EndpointRef, String> {
        let slot = &self.link_id;
        let member = requested.and_then(EndpointRef::member);
        let Some(offered) = &self.endpoints else {
            return match member {
                None => Ok(EndpointRef::of_slot(slot.clone())),
                Some(member) => Err(format!(
                    "slot `{slot}` of instance `{instance}` is one endpoint, so `{member}` names \
                     nothing there; name it as `{instance}/{slot}`"
                )),
            };
        };
        let offers = || match offered.as_slice() {
            [] => "it offers none now".to_owned(),
            offered => format!("it offers {}", format_quoted_list(offered)),
        };
        match member {
            Some(member) if offered.contains(member) => {
                Ok(EndpointRef::of_member(slot.clone(), member.clone()))
            }
            Some(member) => Err(format!(
                "instance `{instance}` offers no endpoint `{member}` at slot `{slot}`; {}",
                offers()
            )),
            None => Err(format!(
                "slot `{slot}` of instance `{instance}` offers named endpoints; name one, as in \
                 `{instance}/{slot}/<endpoint>`: {}",
                offers()
            )),
        }
    }
}

/// A member of the instance, with where it comes from.
#[derive(Clone, Copy)]
struct Candidate<'a> {
    source: Source<'a>,
    member: &'a Member,
}

#[derive(Clone, Copy)]
enum Source<'a> {
    Contract(&'a ContractInterfaces),
    Own,
}

impl<'a> Candidate<'a> {
    fn each(source: Source<'a>, members: &'a [Member]) -> impl Iterator<Item = Self> {
        members
            .iter()
            .map(move |member| Candidate { source, member })
    }

    /// The slot of the manifest that serves the member, none for a member of
    /// the node's own.
    fn slot(&self) -> Option<&str> {
        match self.source {
            Source::Contract(contract) => Some(contract.link_id.as_str()),
            Source::Own => None,
        }
    }

    fn full_name(&self) -> String {
        full_name(self.slot(), self.member.name())
    }
}

/// A member of the instance that a name selected, with how to reach it.
#[derive(Debug, Clone)]
pub(crate) struct SelectedMember<'a> {
    /// The name of the member that `peppy node call` and `echo` take (see
    /// [`full_name`]).
    pub full_name: String,
    pub member: &'a Member,
    /// The target that the member is served under.
    pub target: SenderTarget,
    pub producer: ProducerRef,
}

impl SelectedMember<'_> {
    /// The label of the codecs of the member, which seeds the file id of
    /// the schema of each side: its full name, with `_` in place of each
    /// character that is not ASCII alphanumeric.
    pub(super) fn codec_label(&self) -> String {
        self.full_name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect()
    }

    /// The error of a codec of the member that does not lay out from the
    /// format of the pinned manifest.
    pub(super) fn codec_error(&self, error: &CodecError) -> Error {
        Error::ExecutionFailed(format!("`{}`: {error}", self.full_name))
    }
}

/// The name of a member that `peppy node call` and `echo` take, the path of
/// the member in the code generated for its node: `<slot>.<name>` for a
/// member that the node serves through the slot `slot` of its manifest, and
/// the name alone for a member of the node's own. The slots of a manifest
/// have distinct names, so a member that two slots serve, such as a topic
/// of one contract that the node implements in two slots, has a full name
/// for each slot.
pub(crate) fn full_name(slot: Option<&str>, name: &str) -> String {
    match slot {
        Some(slot) => format!("{slot}.{name}"),
        None => name.to_owned(),
    }
}

/// Why the pinned documents of an instance do not give its interfaces.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DocumentsError {
    #[error("the manifest of instance `{instance}` does not parse: {reason}")]
    Manifest { instance: String, reason: String },
    #[error("contract `{name}:{tag}` of instance `{instance}` does not parse: {reason}")]
    Contract {
        instance: String,
        name: String,
        tag: String,
        reason: String,
    },
    #[error(
        "the daemon gave no contract `{name}:{tag}`, which the manifest of instance `{instance}` \
         names"
    )]
    Missing {
        instance: String,
        name: String,
        tag: String,
    },
    #[error(
        "the entry `{name}` ({entry_kind}) of slot `{link_id}` of instance `{instance}` does not \
         match its pinned document: {reason}"
    )]
    Entry {
        instance: String,
        link_id: String,
        name: String,
        entry_kind: InterfaceKind,
        reason: String,
    },
}

impl InstanceInterfaces {
    /// The interfaces of the instance whose pinned documents are
    /// `documents`.
    pub(super) fn from_documents(documents: &InstanceDocuments) -> Result<Self, DocumentsError> {
        let instance = documents.instance_id.as_str();
        let config = NodeConfigParser::from_content(documents.manifest.content()).map_err(|e| {
            DocumentsError::Manifest {
                instance: instance.to_owned(),
                reason: e.to_string(),
            }
        })?;
        let contracts = parse_contracts(instance, &documents.contracts)?;
        let builder = Builder {
            instance,
            config: &config,
            contracts: &contracts,
            offered: &documents.offered_endpoints,
        };
        Ok(Self {
            instance_id: documents.instance_id.clone(),
            core_node: documents.core_node.clone(),
            node: DocumentIdentity::new(&documents.manifest, &config.manifest.description),
            contracts: builder.contract_interfaces()?,
            own_members: builder.own_members(),
        })
    }

    /// The member that `name` selects among the members of the kinds
    /// `kinds`: the member whose full name it is (see [`full_name`]), else
    /// the one member that the node serves through a slot and whose name
    /// alone it is. A name that selects no member, or several, is refused
    /// with the full names that it could mean. A service and an action can
    /// have one full name: `kinds` then tells them apart. `at` keeps the
    /// members of one slot, and names one endpoint of a slot that offers
    /// several.
    pub(super) fn select(
        &self,
        at: Option<&EndpointRef>,
        name: &str,
        kinds: &[InterfaceKind],
    ) -> Result<SelectedMember<'_>, String> {
        let candidates: Vec<Candidate<'_>> = self
            .members()
            .filter(|candidate| kinds.contains(&candidate.member.kind()))
            .filter(|candidate| at.is_none_or(|at| candidate.slot() == Some(at.slot().as_str())))
            .collect();
        let by_full_name: Vec<&Candidate<'_>> = candidates
            .iter()
            .filter(|candidate| candidate.full_name() == name)
            .collect();
        let matches = if by_full_name.is_empty() {
            candidates
                .iter()
                .filter(|candidate| candidate.member.name() == name)
                .collect()
        } else {
            by_full_name
        };
        let what = kind_list(kinds);
        match matches.as_slice() {
            [selected] => self.reach(**selected, at),
            [] => {
                let slot = at.map_or_else(String::new, |at| format!("slot `{}` of ", at.slot()));
                Err(format!(
                    "{slot}instance `{}` has no {what} `{name}`; its {}: {}",
                    self.instance_id,
                    kinds_plural(kinds),
                    name_list(candidates.iter(), kinds)
                ))
            }
            several if differ_only_by_kind(several) => Err(format!(
                "`{name}` names more than one {what} of instance `{}`: {}; choose one with {}",
                self.instance_id,
                name_list(several.iter().copied(), kinds),
                several
                    .iter()
                    .map(|m| format!("`--kind {}`", m.member.kind()))
                    .collect::<Vec<_>>()
                    .join(" or ")
            )),
            several => Err(format!(
                "`{name}` names more than one {what} of instance `{}`: {}; name one of them",
                self.instance_id,
                name_list(several.iter().copied(), kinds)
            )),
        }
    }

    /// Every member of the instance: the contract members, then the own members.
    fn members(&self) -> impl Iterator<Item = Candidate<'_>> {
        self.contracts
            .iter()
            .flat_map(move |contract| {
                Candidate::each(Source::Contract(contract), &contract.members)
            })
            .chain(Candidate::each(Source::Own, &self.own_members))
    }

    /// `candidate` with how the wire reaches it, at the endpoint that `at` names
    /// for a member of a contract.
    fn reach<'s>(
        &'s self,
        candidate: Candidate<'s>,
        at: Option<&EndpointRef>,
    ) -> Result<SelectedMember<'s>, String> {
        let invalid = |e: peppylib::messaging::SenderTargetError| e.to_string();
        let instance = ProducerRef::new(self.core_node.clone(), self.instance_id.clone());
        let (target, producer) = match candidate.source {
            Source::Contract(contract) => {
                let endpoint = contract.endpoint(&self.instance_id, at)?;
                let target =
                    SenderTarget::contract(&contract.contract.name, &contract.contract.tag)
                        .map_err(invalid)?;
                (target, instance.at(endpoint))
            }
            Source::Own => {
                let target =
                    SenderTarget::node(&self.node.name, &self.node.tag).map_err(invalid)?;
                (target, instance)
            }
        };
        Ok(SelectedMember {
            full_name: candidate.full_name(),
            member: candidate.member,
            target,
            producer,
        })
    }
}

/// "topic", "service or action": the kinds a name may select.
fn kind_list(kinds: &[InterfaceKind]) -> String {
    kinds
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" or ")
}

/// "topics", "services and actions": the kinds a name may select, as the
/// members of an instance.
fn kinds_plural(kinds: &[InterfaceKind]) -> String {
    kinds
        .iter()
        .map(|kind| format!("{kind}s"))
        .collect::<Vec<_>>()
        .join(" and ")
}

/// Whether `members` share one full name and each is of a kind of its own,
/// such as a service and an action of one name: only their kind tells them
/// apart.
fn differ_only_by_kind(members: &[&Candidate<'_>]) -> bool {
    let kinds: HashSet<InterfaceKind> = members.iter().map(|m| m.member.kind()).collect();
    let first = members[0].full_name();
    kinds.len() == members.len() && members.iter().all(|m| m.full_name() == first)
}

/// The full names of `members`, or "none". Among several `kinds`, each
/// name comes after its kind.
fn name_list<'a, 'b: 'a>(
    members: impl Iterator<Item = &'a Candidate<'b>>,
    kinds: &[InterfaceKind],
) -> String {
    let names: Vec<String> = members
        .map(|m| match kinds {
            [_] => m.full_name(),
            _ => format!("{} {}", m.member.kind(), m.full_name()),
        })
        .collect();
    if names.is_empty() {
        return "none".to_owned();
    }
    names.join(", ")
}

/// Each contract of `documents` parsed, with its identity.
fn parse_contracts(
    instance: &str,
    documents: &[PinnedDocument],
) -> Result<Vec<(DocumentIdentity, PeppyContract)>, DocumentsError> {
    documents
        .iter()
        .map(|document| {
            let contract =
                PeppyContractParser::from_content(document.content()).map_err(|error| {
                    DocumentsError::Contract {
                        instance: instance.to_owned(),
                        name: document.name().to_owned(),
                        tag: document.tag().to_owned(),
                        reason: error.to_string(),
                    }
                })?;
            let identity = DocumentIdentity::new(document, contract.description());
            Ok((identity, contract))
        })
        .collect()
}

/// Builds the groups of [`InstanceInterfaces`] from a parsed manifest and
/// its parsed documents.
struct Builder<'a> {
    instance: &'a str,
    config: &'a NodeConfig,
    contracts: &'a [(DocumentIdentity, PeppyContract)],
    /// The named endpoints that the instance offers.
    offered: &'a [EndpointRef],
}

impl Builder<'_> {
    /// One group per `manifest.implements` slot, holding the members its
    /// entries select, in manifest order.
    fn contract_interfaces(&self) -> Result<Vec<ContractInterfaces>, DocumentsError> {
        let mut groups = Vec::with_capacity(self.config.manifest.implements.len());
        for slot in &self.config.manifest.implements {
            let (identity, contract) = self.contract(slot.name.as_str(), &slot.tag)?;
            let mut members = Vec::new();
            for entry in self.config.interfaces.linked_entries() {
                if entry.link_id() != slot.link_id {
                    continue;
                }
                let link_id = slot.link_id.as_str();
                members.push(self.contract_member((identity, contract), link_id, entry)?);
            }
            let offered = || {
                self.offered
                    .iter()
                    .filter(|endpoint| *endpoint.slot() == slot.link_id)
                    .filter_map(EndpointRef::member)
                    .cloned()
                    .collect()
            };
            groups.push(ContractInterfaces {
                contract: identity.clone(),
                link_id: slot.link_id.clone(),
                endpoints: slot.has_members().then(offered),
                members,
            });
        }
        Ok(groups)
    }

    /// The member of `contract` that `entry` selects, refined as the entry
    /// says, with the kinds of the contract it gives.
    fn contract_member(
        &self,
        contract: (&DocumentIdentity, &PeppyContract),
        link_id: &str,
        entry: LinkedMember<'_>,
    ) -> Result<Member, DocumentsError> {
        let (identity, contract) = contract;
        let mismatch = |reason: String| DocumentsError::Entry {
            instance: self.instance.to_owned(),
            link_id: link_id.to_owned(),
            name: entry.name().to_owned(),
            entry_kind: entry.kind(),
            reason,
        };
        let refined = contract
            .refined_member(entry)
            .ok_or_else(|| mismatch("the contract declares no such member".to_owned()))?
            .map_err(|problems| {
                let pinned = (identity.name.as_str(), identity.tag.as_str());
                mismatch(
                    RefinementMismatch::new(pinned, link_id, entry.name(), problems).to_string(),
                )
            })?;
        let kinds = &contract.failure_kinds;
        let marks = &contract.marks;
        Ok(match refined {
            RefinedMember::Topic(topic) => Member::Topic(topic),
            RefinedMember::Service(service) => Member::Service(ServiceMember {
                failure_kinds: kinds.of(MemberSection::Service, &service.name),
                marks: marks.of(InterfaceKind::Service, &service.name),
                service,
            }),
            RefinedMember::Action(action) => Member::Action(ActionMember {
                failure_kinds: kinds.of(MemberSection::Action, &action.name),
                marks: marks.of(InterfaceKind::Action, &action.name),
                action: *action,
            }),
        })
    }

    /// The members the node declares itself, topics then services then
    /// actions, in manifest order. They give the kinds of peppy only.
    fn own_members(&self) -> Vec<Member> {
        let interfaces = &self.config.interfaces;
        let topics = interfaces.native_emits().cloned().map(Member::Topic);
        let services = interfaces.native_service_exposes().map(|service| {
            Member::Service(ServiceMember {
                service: service.clone(),
                failure_kinds: MemberFailureKinds::peppy_only(),
                marks: Marks::default(),
            })
        });
        let actions = interfaces.native_action_exposes().map(|action| {
            Member::Action(ActionMember {
                action: action.clone(),
                failure_kinds: MemberFailureKinds::peppy_only(),
                marks: Marks::default(),
            })
        });
        topics.chain(services).chain(actions).collect()
    }

    /// The pinned contract `name:tag`.
    fn contract(
        &self,
        name: &str,
        tag: &str,
    ) -> Result<&(DocumentIdentity, PeppyContract), DocumentsError> {
        self.contracts
            .iter()
            .find(|(identity, _)| identity.name == name && identity.tag == tag)
            .ok_or_else(|| DocumentsError::Missing {
                instance: self.instance.to_owned(),
                name: name.to_owned(),
                tag: tag.to_owned(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::{
        CORE_NODE, INSTANCE, documents, documents_offering, endpoint,
    };
    use super::*;
    use serde_json::json;

    fn interfaces() -> InstanceInterfaces {
        InstanceInterfaces::from_documents(&documents()).expect("the documents give the interfaces")
    }

    /// Each member comes with the formats of the pinned manifest: the
    /// contract's, with the `refine` block of the manifest applied, and the
    /// kinds of its contract that it gives.
    #[test]
    fn the_documents_give_each_member_with_the_formats_of_the_pinned_manifest() {
        let described = serde_json::to_value(interfaces()).expect("the model serializes");
        let documents = documents();
        assert_eq!(described["instance_id"], INSTANCE);
        assert_eq!(described["core_node"], CORE_NODE);
        assert_eq!(
            described["node"],
            json!({
                "name": "arm",
                "tag": "v1",
                "sha256": documents.manifest.sha256(),
                "description": ["An arm on a bench."],
            })
        );

        let contract = &described["contracts"][0];
        assert_eq!(contract["name"], "limb_motion");
        assert_eq!(
            contract["description"],
            json!(["The motion of a limb.", "Joints are in radians."])
        );
        assert_eq!(contract["sha256"], documents.contracts[0].sha256());
        assert_eq!(contract["link_id"], "motion");
        let members = contract["members"].as_array().expect("a list of members");
        let kinds_and_names: Vec<(&str, &str)> = members
            .iter()
            .map(|m| (m["kind"].as_str().unwrap(), m["name"].as_str().unwrap()))
            .collect();
        assert_eq!(
            kinds_and_names,
            [
                ("topic", "limb_states"),
                ("service", "check_move"),
                ("action", "move_to")
            ]
        );
        assert_eq!(
            members[2]["goal_service"]["request_message_format"]["joints"],
            json!({"$type": "array", "$items": "f64", "$length": 3}),
            "the refine block of the manifest pins the length"
        );
        assert_eq!(
            members[1]["request_message_format"]["joints"],
            json!({"$type": "array", "$items": "f64"}),
            "a member the manifest does not refine keeps the contract's format"
        );
        let unreachable = json!([{"kind": "unreachable", "meaning": "No plan to the target"}]);
        assert_eq!(members[1]["failure_kinds"], unreachable);
        assert_eq!(members[2]["failure_kinds"], unreachable);

        let own = described["own_members"]
            .as_array()
            .expect("a list of members");
        assert_eq!(own[0]["kind"], "topic");
        assert_eq!(own[0]["name"], "heartbeat");
        assert_eq!(own[1]["kind"], "service");
        assert_eq!(own[1]["name"], "set_gain");
        assert_eq!(own[1]["failure_kinds"], json!([]));

        let two_way = &described["contracts"][1];
        assert_eq!(two_way["name"], "arm_link");
        assert_eq!(two_way["link_id"], "controller");
        assert_eq!(two_way["members"][0]["name"], "joint_states");
        assert_eq!(two_way["members"][0]["qos_profile"], "sensor_data");
        assert_eq!(
            two_way["members"].as_array().map(Vec::len),
            Some(1),
            "the node takes the command of the contract, it does not serve it"
        );
    }

    /// A name selects a member by its full name, or by its name alone when
    /// one member has it, with the target and the producer the wire reaches
    /// it at.
    #[test]
    fn a_name_selects_one_member_with_its_address() {
        let interfaces = interfaces();
        let instance = ProducerRef::new(CORE_NODE, INSTANCE);
        let calls = [InterfaceKind::Service, InterfaceKind::Action];

        let move_to = interfaces.select(None, "move_to", &calls).expect("unique");
        assert_eq!(move_to.full_name, "motion.move_to");
        assert_eq!(
            move_to.target,
            SenderTarget::contract("limb_motion", "v1").unwrap()
        );
        assert_eq!(move_to.producer, instance.clone().at(endpoint("motion")));
        assert_eq!(
            interfaces
                .select(None, "motion.move_to", &calls)
                .expect("the full name")
                .full_name,
            "motion.move_to"
        );

        let set_gain = interfaces
            .select(None, "set_gain", &calls)
            .expect("own member");
        assert_eq!(set_gain.full_name, "set_gain");
        assert_eq!(set_gain.target, SenderTarget::node("arm", "v1").unwrap());
        assert_eq!(set_gain.producer, instance);

        let joint_states = interfaces
            .select(None, "joint_states", &[InterfaceKind::Topic])
            .expect("unique");
        assert_eq!(joint_states.full_name, "controller.joint_states");
        assert_eq!(
            joint_states.target,
            SenderTarget::contract("arm_link", "v1").unwrap()
        );
        assert_eq!(joint_states.producer, instance.at(endpoint("controller")));
    }

    /// A slot keeps its members only, and a slot that is one endpoint takes no
    /// name of one.
    #[test]
    fn a_named_slot_selects_among_its_members() {
        let interfaces = interfaces();
        let calls = [InterfaceKind::Service, InterfaceKind::Action];
        let selected = interfaces
            .select(Some(&endpoint("motion")), "move_to", &calls)
            .expect("a member of the slot");
        assert_eq!(selected.full_name, "motion.move_to");
        assert_eq!(
            selected.producer,
            ProducerRef::new(CORE_NODE, INSTANCE).at(endpoint("motion"))
        );

        let refusal = |at: &str, name: &str, kinds: &[InterfaceKind]| {
            interfaces
                .select(Some(&endpoint(at)), name, kinds)
                .expect_err("the endpoint serves no such member")
        };
        assert_eq!(
            refusal("motion", "set_gain", &calls),
            "slot `motion` of instance `arm_inst` has no service or action `set_gain`; its \
             services and actions: service motion.check_move, action motion.move_to"
        );
        assert_eq!(
            refusal("motion/alpha.left", "move_to", &calls),
            "slot `motion` of instance `arm_inst` is one endpoint, so `alpha.left` names nothing \
             there; name it as `arm_inst/motion`"
        );
    }

    /// A slot that offers named endpoints serves its members at each of them:
    /// the endpoint is named, and one that the device offers now.
    #[test]
    fn a_slot_of_named_endpoints_needs_one_that_the_instance_offers() {
        let offering = |offered: &[&str]| {
            InstanceInterfaces::from_documents(&documents_offering(offered))
                .expect("the documents give the interfaces")
        };
        let interfaces = offering(&["motion/alpha.left", "motion/alpha.right"]);
        let actions = [InterfaceKind::Action];
        let right = endpoint("motion/alpha.right");
        assert_eq!(
            interfaces
                .select(Some(&right), "move_to", &actions)
                .expect("an offered endpoint")
                .producer,
            ProducerRef::new(CORE_NODE, INSTANCE).at(right)
        );

        let refusal = |interfaces: &InstanceInterfaces, at: Option<&str>| {
            interfaces
                .select(at.map(endpoint).as_ref(), "move_to", &actions)
                .expect_err("no endpoint is selected")
        };
        let unnamed = "slot `motion` of instance `arm_inst` offers named endpoints; name one, as \
                       in `arm_inst/motion/<endpoint>`: it offers `alpha.left`, `alpha.right`";
        assert_eq!(refusal(&interfaces, None), unnamed);
        assert_eq!(refusal(&interfaces, Some("motion")), unnamed);
        assert_eq!(
            refusal(&interfaces, Some("motion/alpha.base")),
            "instance `arm_inst` offers no endpoint `alpha.base` at slot `motion`; it offers \
             `alpha.left`, `alpha.right`"
        );
        assert_eq!(
            refusal(&offering(&[]), Some("motion/alpha.left")),
            "instance `arm_inst` offers no endpoint `alpha.left` at slot `motion`; it offers none \
             now"
        );
    }

    #[test]
    fn a_name_that_selects_no_member_of_the_kinds_lists_the_members_it_could_mean() {
        let error = interfaces()
            .select(None, "move_to", &[InterfaceKind::Topic])
            .expect_err("move_to is an action");
        assert_eq!(
            error,
            "instance `arm_inst` has no topic `move_to`; its topics: motion.limb_states, \
             controller.joint_states, heartbeat"
        );
        let error = interfaces()
            .select(
                None,
                "limb_motion.move_to",
                &[InterfaceKind::Service, InterfaceKind::Action],
            )
            .expect_err("the slot names the member, not the contract");
        assert_eq!(
            error,
            "instance `arm_inst` has no service or action `limb_motion.move_to`; its services \
             and actions: service motion.check_move, action motion.move_to, service set_gain"
        );
    }

    /// A member of the node's own and a member of a contract can have one
    /// name: the name alone is the full name of the own member, and the
    /// contract member keeps its full name.
    #[test]
    fn a_full_name_selects_its_member_before_a_name_alone() {
        let mut interfaces = interfaces();
        let contract_service = interfaces.contracts[0].members[1].clone();
        interfaces.own_members.push(contract_service);
        let services = [InterfaceKind::Service];

        let own = interfaces
            .select(None, "check_move", &services)
            .expect("own");
        assert_eq!(own.target, SenderTarget::node("arm", "v1").unwrap());
        let contract = interfaces
            .select(None, "motion.check_move", &services)
            .expect("contract");
        assert_eq!(
            contract.target,
            SenderTarget::contract("limb_motion", "v1").unwrap()
        );
    }

    /// A node that implements one contract in two slots emits each of its
    /// topics through both: each slot gives the topic a full name of its own.
    #[test]
    fn a_contract_implemented_in_two_slots_gives_each_topic_a_full_name_for_each_slot() {
        let mut documents = documents();
        documents.manifest = PinnedDocument::new(
            "arm",
            "v1",
            r#"{
                peppy_schema: "node/v1",
                manifest: {
                    name: "arm", tag: "v1", description: ["A test node."],
                    implements: [
                        { name: "arm_link", tag: "v1", link_id: "left" },
                        { name: "arm_link", tag: "v1", link_id: "right" },
                    ],
                },
                interfaces: {
                    topics: {
                        emits: [
                            { link_id: "left", name: "joint_states" },
                            { link_id: "right", name: "joint_states" },
                        ],
                        consumes: [
                            { link_id: "left", name: "joint_commands" },
                            { link_id: "right", name: "joint_commands" },
                        ],
                    },
                },
                execution: { language: "rust", run_cmd: ["sleep", "10"] },
            }"#,
        );
        let interfaces = InstanceInterfaces::from_documents(&documents).expect("the interfaces");
        let topics = [InterfaceKind::Topic];

        let error = interfaces
            .select(None, "joint_states", &topics)
            .expect_err("both slots emit joint_states");
        assert_eq!(
            error,
            "`joint_states` names more than one topic of instance `arm_inst`: \
             left.joint_states, right.joint_states; name one of them"
        );
        let right = interfaces
            .select(None, "right.joint_states", &topics)
            .expect("the full name");
        assert_eq!(
            right.producer,
            ProducerRef::new(CORE_NODE, INSTANCE).at(endpoint("right"))
        );
    }

    /// A service and an action can have one name: their kind tells them
    /// apart.
    #[test]
    fn a_service_and_an_action_of_one_name_are_told_apart_by_their_kind() {
        let mut interfaces = interfaces();
        let Member::Action(mut action) = interfaces.contracts[0].members[2].clone() else {
            panic!("move_to is an action");
        };
        action.action.name = "set_gain".to_owned();
        interfaces.own_members.push(Member::Action(action));

        let error = interfaces
            .select(
                None,
                "set_gain",
                &[InterfaceKind::Service, InterfaceKind::Action],
            )
            .expect_err("a service and an action are called set_gain");
        assert_eq!(
            error,
            "`set_gain` names more than one service or action of instance `arm_inst`: service \
             set_gain, action set_gain; choose one with `--kind service` or `--kind action`"
        );
        let action = interfaces
            .select(None, "set_gain", &[InterfaceKind::Action])
            .expect("the action");
        assert_eq!(action.member.kind(), InterfaceKind::Action);
    }

    #[test]
    fn a_manifest_that_names_a_contract_the_daemon_did_not_give_is_refused() {
        let mut documents = documents();
        documents.contracts.pop();
        let error = InstanceInterfaces::from_documents(&documents).expect_err("no `arm_link`");
        assert_eq!(
            error.to_string(),
            "the daemon gave no contract `arm_link:v1`, which the manifest of instance `arm_inst` \
             names"
        );
    }
}
