//! Shared derivation for the generated test surfaces (`mock` + `fixtures`):
//! link grouping, mock-kind selection, identity/target derivation, and
//! seeding-call planning live here ONCE; the Rust and Python backends only
//! render these specs (one derivation, two renderers).
//!
//! Population is one `record_*` call at the start of each backend's `add_*`
//! method, cloning the parsed inputs. An `add_*` that then fails aborts the
//! whole generation, so nothing renders from an input production refused.
//! Renderers re-derive schema keys with the same `naming` functions
//! production used, so codecs land on the identical capnp files (schema
//! registries dedupe by file stem, zero duplicated schemas).

use config::node::{
    Cardinality, ConsumedAction, ConsumedService, ConsumedTopic, MessageFormat, NativeEmittedTopic,
    NativeExposedAction, NativeExposedService, QoSProfile, TopicRetention,
};
use indexmap::IndexMap;
use std::collections::HashMap;

use super::types::{
    CommandSlot, CommandTopic, ConsumedActionMessage, ContractOrigin, DependencyContext,
    DeviceSlot, PeerContext, WrittenCommands, non_empty_message_format,
};

/// Core-node segment every mock publishes/serves under.
pub(crate) const MOCK_CORE_NODE: &str = "mock-core";
/// The implementation slot of a mock whose target names none.
pub(crate) const MOCK_SLOT: &str = "mock_slot";
/// The mock peer's own slot id: what the node's `PeerInfo.peer_link_id`
/// reports under the harness.
pub(crate) const MOCK_PEER_LINK_ID: &str = "mock_peer";
/// The producer-side `link_id` mock observed sources publish under.
pub(crate) const MOCK_SOURCE_LINK_ID: &str = "mock_source";
/// Wire identity of the fixtures' caller/observer session.
pub(crate) const FIXTURE_CORE_NODE: &str = "fixture-core";
pub(crate) const FIXTURE_INSTANCE_ID: &str = "fixture-observer";

/// Default instance id for the mock at `link_id` (single-instance slots).
pub(crate) fn mock_instance_id(link_id: &str) -> String {
    format!("mock-{link_id}")
}

/// Names a generated mock aggregate binds for itself: its constructor and
/// `start` parameters, the locals `start` binds before the member constructs
/// run, and the aggregate's own methods. Both backends claim them before any
/// member, and a member whose name sanitizes onto one of them takes its
/// link-qualified name ([`unreserved_member_name`]). Shared so the member
/// names the two languages give cannot drift apart.
const RESERVED_MEMBER_NAMES: &[&str] = &[
    "cls",
    "device",
    "instance_id",
    "node_instance_id",
    "router",
    "self",
    "session",
    "start",
    "stop",
];

/// A fresh owner map for one mock aggregate, with [`RESERVED_MEMBER_NAMES`]
/// already claimed by the aggregate itself.
pub(crate) fn reserved_member_owners() -> HashMap<String, String> {
    RESERVED_MEMBER_NAMES
        .iter()
        .map(|reserved| {
            (
                (*reserved).to_string(),
                format!("the generated mock's own {reserved}"),
            )
        })
        .collect()
}

/// The sanitized name of the member `raw` inside the mock of `link_id`: its
/// own name, or `<link_id>_<raw>` when the mock aggregate binds that name for
/// itself, so a contract member named `stop` is `<link_id>_stop` beside the
/// mock's own `stop`. The qualified name is claimed like any other, so a
/// member that already carries it still collides.
pub(crate) fn unreserved_member_name(
    link_id: &str,
    raw: &str,
    sanitize: fn(&str) -> String,
) -> String {
    let sanitized = sanitize(raw);
    if RESERVED_MEMBER_NAMES.contains(&sanitized.as_str()) {
        sanitize(&format!("{link_id}_{raw}"))
    } else {
        sanitized
    }
}

/// The member name for a dep-link interface: plain when the interface's own
/// consumer-side `link_id` equals the dependency slot's, link-qualified
/// otherwise (a slot can bind several same-name interfaces through distinct
/// manifest entries). Shared by both backends, so the member-naming rule must
/// not drift between languages.
pub(crate) fn dep_member_name(dep_link_id: &str, module_link: &str, name: &str) -> String {
    if module_link == dep_link_id {
        name.to_string()
    } else {
        format!("{module_link}_{name}")
    }
}

/// The identity a mock's calls impersonate: the dependency's node or, for
/// contract-routed links, the contract itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TargetSpec {
    Node { name: String, tag: String },
    Contract { name: String, tag: String },
    Pairing { name: String, tag: String },
}

impl TargetSpec {
    /// Whether a producer of this target serves it at an endpoint.
    pub(crate) fn is_at_an_endpoint(&self) -> bool {
        matches!(self, Self::Contract { .. })
    }

    pub(crate) fn from_dependency(dependency: &DependencyContext) -> Self {
        match &dependency.origin {
            Some(origin) => Self::Contract {
                name: origin.contract_name.clone(),
                tag: origin.contract_tag.clone(),
            },
            None => Self::Node {
                name: dependency.producer_name.clone(),
                tag: dependency.producer_tag.clone(),
            },
        }
    }
}

/// A consumed dep topic the mock publishes (typed over the production
/// `consumed_topics` `Message` struct; the serializer is the missing
/// direction, on the production schema key).
#[derive(Debug, Clone)]
pub(crate) struct DepTopicSpec {
    pub name: String,
    /// The topic's own consumer-side `link_id`: the production module nests
    /// under it (and the topic schema key derives from it). Usually equal to
    /// the dependency slot's `link_id`, but the manifest can bind several
    /// same-producer topics through distinct entries on one slot.
    pub module_link: String,
    pub format: MessageFormat,
    pub retention: TopicRetention,
}

/// A consumed dep service the mock serves. `request` is `None` for
/// request-less services (empty message format).
#[derive(Debug, Clone)]
pub(crate) struct DepServiceSpec {
    pub name: String,
    /// The service's own consumer-side `link_id` (module nesting).
    pub module_link: String,
    pub request: Option<MessageFormat>,
    pub response: Option<MessageFormat>,
}

/// A consumed dep action the mock serves on the real engine.
#[derive(Debug, Clone)]
pub(crate) struct DepActionSpec {
    pub name: String,
    /// The action's own consumer-side `link_id` (module nesting).
    pub module_link: String,
    pub messages: ConsumedActionMessage,
}

/// Everything mocked for one dependency link: one `Mock` per link, holding
/// one typed sub-surface per interface, all under one messaging session so
/// `stop()` is the realistic whole-producer loss.
#[derive(Debug, Clone)]
pub(crate) struct DepLinkSpec {
    /// The dependency's producer node name, which feeds the schema-key naming
    /// functions even for contract-routed links (whose wire target is the
    /// contract).
    pub producer_name: String,
    pub target: TargetSpec,
    pub cardinality: Cardinality,
    pub topics: Vec<DepTopicSpec>,
    pub services: Vec<DepServiceSpec>,
    pub actions: Vec<DepActionSpec>,
    /// The consumer-emitted topics of a contract slot, whose mock is a device.
    pub commands: Option<CommandsSpec>,
}

/// The commands of a mocked device: those that the node sends it, and those
/// that the node reads and the test sends as another writer.
#[derive(Debug, Clone)]
pub(crate) struct CommandsSpec {
    pub contract_name: String,
    pub contract_tag: String,
    pub written: Option<WrittenCommands>,
    pub read: Vec<CommandTopic>,
}

/// One pairing-slot topic (either direction).
#[derive(Debug, Clone)]
pub(crate) struct PairTopicSpec {
    pub name: String,
    pub qos: QoSProfile,
    pub format: MessageFormat,
}

impl PairTopicSpec {
    /// The spec of a pairing or observed topic. A topic without a message
    /// format carries the empty format.
    fn from_topic(topic: &NativeEmittedTopic) -> Self {
        Self {
            name: topic.name.clone(),
            qos: topic.qos_profile.clone(),
            format: topic.message_format.clone().unwrap_or_default(),
        }
    }
}

/// The mock peer for one pairing slot: publishes what the node consumes,
/// subscribes (triple-pinned) to what the node emits.
#[derive(Debug, Clone)]
pub(crate) struct PairingLinkSpec {
    pub pairing_name: String,
    pub pairing_tag: String,
    /// The slot's declared cardinality: a `zero_or_one` slot gets a
    /// `<link>_vacant` knob in the harness Config.
    pub cardinality: Cardinality,
    /// Topics the NODE emits on this slot (the mock subscribes).
    pub node_emits: Vec<PairTopicSpec>,
    /// Topics the NODE consumes on this slot (the mock publishes).
    pub node_consumes: Vec<PairTopicSpec>,
}

/// Mock sources for one observer slot: publish-only peers keyed by
/// `MOCK_SOURCE_LINK_ID`, 0..N instances per the slot's cardinality.
#[derive(Debug, Clone)]
pub(crate) struct ObservedLinkSpec {
    pub pairing_name: String,
    pub pairing_tag: String,
    pub cardinality: Cardinality,
    pub topics: Vec<PairTopicSpec>,
}

/// An emitted topic of the node itself: fixtures pre-subscribe (typed
/// deserializer is the missing direction) and the harness barriers on it.
#[derive(Debug, Clone)]
pub(crate) struct EmittedSpec {
    pub name: String,
    pub qos: QoSProfile,
    pub retention: TopicRetention,
    pub format: MessageFormat,
    pub origin: Option<ContractOrigin>,
}

/// An exposed service of the node: fixtures poll it as an identity-explicit
/// caller (request serializer + response deserializer are the missing
/// directions).
#[derive(Debug, Clone)]
pub(crate) struct ExposedServiceSpec {
    pub name: String,
    pub request: Option<MessageFormat>,
    pub response: Option<MessageFormat>,
    pub origin: Option<ContractOrigin>,
}

/// An exposed action of the node: fixtures drive the full goal lifecycle as
/// a caller.
#[derive(Debug, Clone)]
pub(crate) struct ExposedActionSpec {
    pub name: String,
    pub goal_request: Option<MessageFormat>,
    pub goal_response: Option<MessageFormat>,
    pub feedback: Option<MessageFormat>,
    pub result: Option<MessageFormat>,
    pub origin: Option<ContractOrigin>,
}

/// The node's own surface, observed by `fixtures`.
#[derive(Debug, Clone, Default)]
pub(crate) struct OwnSurfaceSpec {
    pub emitted: Vec<EmittedSpec>,
    pub services: Vec<ExposedServiceSpec>,
    pub actions: Vec<ExposedActionSpec>,
    /// The contracts whose commands the node takes from the test.
    pub devices: Vec<DeviceSlot>,
}

impl OwnSurfaceSpec {
    /// Whether the node offers an endpoint of a contract.
    pub(crate) fn implements_a_contract(&self) -> bool {
        !self.devices.is_empty()
            || self.emitted.iter().any(|topic| topic.origin.is_some())
            || self.services.iter().any(|service| service.origin.is_some())
            || self.actions.iter().any(|action| action.origin.is_some())
    }
}

/// Accumulates test-surface specs while the backend's `add_*` methods run;
/// drained at the start of `build` by the mock/fixtures renderers.
#[derive(Debug, Clone, Default)]
pub(crate) struct TestGenRegistry {
    /// The node's manifest identity, set by `generate_peppygen_lib` from the
    /// parsed `peppy.json5`. The `fixtures` renderer needs it (the harness
    /// pins the node's own targets); when absent (a backend driven directly
    /// by `add_*` calls without it), `fixtures` is skipped and only `mock`
    /// renders.
    pub node_identity: Option<(String, String)>,
    pub deps: IndexMap<String, DepLinkSpec>,
    pub pairings: IndexMap<String, PairingLinkSpec>,
    pub observed: IndexMap<String, ObservedLinkSpec>,
    pub own: OwnSurfaceSpec,
}

/// `None` for an absent or empty message format: an empty struct has no
/// codec in production, and the veneer mirrors that (no typed argument).
fn non_empty(format: Option<&MessageFormat>) -> Option<MessageFormat> {
    non_empty_message_format(format).cloned()
}

/// The action's messages with each absent or empty format as `None`, by the
/// rule of [`non_empty`].
fn non_empty_action_messages(messages: &ConsumedActionMessage) -> ConsumedActionMessage {
    ConsumedActionMessage {
        goal_request: non_empty(messages.goal_request.as_ref()),
        goal_response: non_empty(messages.goal_response.as_ref()),
        feedback: non_empty(messages.feedback.as_ref()),
        result_response: non_empty(messages.result_response.as_ref()),
    }
}

impl TestGenRegistry {
    pub(crate) fn record_node_identity(&mut self, name: impl Into<String>, tag: impl Into<String>) {
        self.node_identity = Some((name.into(), tag.into()));
    }

    fn dep_entry(&mut self, dependency: &DependencyContext) -> &mut DepLinkSpec {
        self.deps
            .entry(dependency.link_id.clone())
            .or_insert_with(|| DepLinkSpec {
                producer_name: dependency.producer_name.clone(),
                target: TargetSpec::from_dependency(dependency),
                cardinality: dependency.cardinality,
                topics: Vec::new(),
                services: Vec::new(),
                actions: Vec::new(),
                commands: None,
            })
    }

    fn pairing_entry(&mut self, peer: &PeerContext) -> &mut PairingLinkSpec {
        self.pairings
            .entry(peer.link_id.clone())
            .or_insert_with(|| PairingLinkSpec {
                pairing_name: peer.pairing_name.clone(),
                pairing_tag: peer.pairing_tag.clone(),
                cardinality: peer.cardinality,
                node_emits: Vec::new(),
                node_consumes: Vec::new(),
            })
    }

    pub(crate) fn record_consumed_topic(
        &mut self,
        topic: &ConsumedTopic,
        format: &MessageFormat,
        retention: TopicRetention,
        dependency: &DependencyContext,
    ) {
        self.dep_entry(dependency).topics.push(DepTopicSpec {
            name: topic.name.clone(),
            module_link: topic.link_id.clone(),
            format: format.clone(),
            retention,
        });
    }

    pub(crate) fn record_consumed_service(
        &mut self,
        service: &ConsumedService,
        request: &MessageFormat,
        response: &MessageFormat,
        dependency: &DependencyContext,
    ) {
        self.dep_entry(dependency).services.push(DepServiceSpec {
            name: service.name.clone(),
            module_link: service.link_id.clone(),
            request: non_empty(Some(request)),
            response: non_empty(Some(response)),
        });
    }

    pub(crate) fn record_consumed_action(
        &mut self,
        action: &ConsumedAction,
        messages: &ConsumedActionMessage,
        dependency: &DependencyContext,
    ) {
        self.dep_entry(dependency).actions.push(DepActionSpec {
            name: action.name.clone(),
            module_link: action.link_id.clone(),
            messages: non_empty_action_messages(messages),
        });
    }

    pub(crate) fn record_peer_emitted_topic(
        &mut self,
        topic: &NativeEmittedTopic,
        peer: &PeerContext,
    ) {
        self.pairing_entry(peer)
            .node_emits
            .push(PairTopicSpec::from_topic(topic));
    }

    pub(crate) fn record_peer_consumed_topic(
        &mut self,
        topic: &NativeEmittedTopic,
        peer: &PeerContext,
    ) {
        self.pairing_entry(peer)
            .node_consumes
            .push(PairTopicSpec::from_topic(topic));
    }

    pub(crate) fn record_observed_topic(
        &mut self,
        topic: &NativeEmittedTopic,
        observer: &PeerContext,
        cardinality: Cardinality,
    ) {
        self.observed
            .entry(observer.link_id.clone())
            .or_insert_with(|| ObservedLinkSpec {
                pairing_name: observer.pairing_name.clone(),
                pairing_tag: observer.pairing_tag.clone(),
                cardinality,
                topics: Vec::new(),
            })
            .topics
            .push(PairTopicSpec::from_topic(topic));
    }

    pub(crate) fn record_emitted_topic(
        &mut self,
        topic: &NativeEmittedTopic,
        origin: Option<&ContractOrigin>,
    ) {
        self.own.emitted.push(EmittedSpec {
            name: topic.name.clone(),
            qos: topic.qos_profile.clone(),
            retention: topic.retention,
            format: topic.message_format.clone().unwrap_or_default(),
            origin: origin.cloned(),
        });
    }

    pub(crate) fn record_device_slot(&mut self, slot: &DeviceSlot) {
        self.own.devices.push(slot.clone());
    }

    pub(crate) fn record_command_slot(&mut self, slot: &CommandSlot) {
        self.dep_entry(&slot.dependency).commands = Some(CommandsSpec {
            contract_name: slot.dependency.producer_name.clone(),
            contract_tag: slot.dependency.producer_tag.clone(),
            written: slot.written.clone(),
            read: slot.read.clone(),
        });
    }

    pub(crate) fn record_exposed_service(
        &mut self,
        service: &NativeExposedService,
        origin: Option<&ContractOrigin>,
    ) {
        self.own.services.push(ExposedServiceSpec {
            name: service.name.clone(),
            request: non_empty(service.request_message_format.as_ref()),
            response: non_empty(service.response_message_format.as_ref()),
            origin: origin.cloned(),
        });
    }

    pub(crate) fn record_exposed_action(
        &mut self,
        action: &NativeExposedAction,
        origin: Option<&ContractOrigin>,
    ) {
        let messages = non_empty_action_messages(&ConsumedActionMessage::from(action));
        self.own.actions.push(ExposedActionSpec {
            name: action.name.clone(),
            goal_request: messages.goal_request,
            goal_response: messages.goal_response,
            feedback: messages.feedback,
            result: messages.result_response,
            origin: origin.cloned(),
        });
    }
}

#[cfg(test)]
impl TestGenRegistry {
    /// A node that consumes the retaining topic `robot_mode` on its `robot`
    /// slot and emits the retaining topic `status`, each keeping 3 messages.
    pub(crate) fn with_retaining_topics() -> Self {
        let retention = TopicRetention::latest(3).unwrap();
        let format: MessageFormat = json5::from_str(r#"{ mode: "string" }"#).unwrap();
        let mut registry = Self::default();
        registry.record_node_identity("relay_node", "v1");
        registry.deps.insert(
            "robot".to_string(),
            DepLinkSpec {
                producer_name: "robot_state".to_string(),
                target: TargetSpec::Node {
                    name: "robot_state".to_string(),
                    tag: "v1".to_string(),
                },
                cardinality: Cardinality::One,
                topics: vec![DepTopicSpec {
                    name: "robot_mode".to_string(),
                    module_link: "robot".to_string(),
                    format: format.clone(),
                    retention,
                }],
                services: Vec::new(),
                actions: Vec::new(),
                commands: None,
            },
        );
        registry.own.emitted.push(EmittedSpec {
            name: "status".to_string(),
            qos: QoSProfile::Reliable,
            retention,
            format,
            origin: None,
        });
        registry
    }
}
