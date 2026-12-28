use crate::error::{Error, Result};
use crate::generator::common::CrateDeployMode;
use crate::generator::naming::{array_item_type_name, nested_type_name};
use config::failure_kind::{ContractKinds, MemberFailureKinds, MemberSection};
use config::node::{
    Cardinality, ConsumedAction, ConsumedService, ConsumedTopic, FormatRuleViolation,
    MessageFormat, NativeEmittedTopic, NativeExposedAction, NativeExposedService, PeppygenLanguage,
    QoSProfile, SchemaType, TopicRetention, WriteAccess,
};
use daemon_config::consts::PeppyDirs;
use indexmap::IndexMap;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InterfaceKind {
    EmittedTopic,
    ExposedService,
    ExposedAction,
    ConsumedTopic,
    ConsumedService,
    ConsumedAction,
    PeerEmittedTopic,
    PeerConsumedTopic,
    ObservedTopic,
    /// The write access of a contract slot with consumer-emitted topics.
    WriteAccess,
    /// Test-only per-link mock surface (`mock::deps/pairings/observed`).
    Mock,
    /// Test-only harness + own-surface observation clients (`fixtures`).
    Fixture,
}

/// The message formats a consumer needs to talk to a producer's action.
///
/// There is no result-request wire message, so only the goal request/response,
/// feedback, and result response formats are carried here.
#[derive(Debug, Clone)]
pub struct ConsumedActionMessage {
    pub goal_request: Option<MessageFormat>,
    pub goal_response: Option<MessageFormat>,
    pub feedback: Option<MessageFormat>,
    pub result_response: Option<MessageFormat>,
}

impl From<&NativeExposedAction> for ConsumedActionMessage {
    fn from(exposed: &NativeExposedAction) -> Self {
        Self {
            goal_request: exposed
                .goal_service
                .as_ref()
                .and_then(|s| s.request_message_format.clone()),
            goal_response: exposed
                .goal_service
                .as_ref()
                .and_then(|s| s.response_message_format.clone()),
            feedback: exposed
                .feedback_topic
                .as_ref()
                .map(|t| t.message_format.clone()),
            result_response: exposed
                .result_service
                .as_ref()
                .and_then(|s| s.response_message_format.clone()),
        }
    }
}

/// Identifies the implemented contract a producer artifact was pulled from.
///
/// `None` on a producer variant means the artifact is the node's own (native)
/// declaration; `Some` means it is a contract-backed entry resolved through a
/// `manifest.implements` slot. `link_id` is that slot's identifier and drives
/// the generated module nesting (`emitted_topics::{link_id}::{topic}`).
/// `(contract_name, contract_tag)` drive the two extra Honez segments on the
/// wire path. `cardinality` is the one of the slot: an implements slot that is
/// not scalar offers named endpoints, and its generated functions take the
/// endpoint. `failure_kinds` are the kinds of the contract and the kinds
/// that each of its members lists: with the kinds of peppy, the closed set
/// of kinds a member can give.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractOrigin {
    pub link_id: String,
    pub contract_name: String,
    pub contract_tag: String,
    pub cardinality: Cardinality,
    pub failure_kinds: ContractKinds,
}

impl ContractOrigin {
    /// Module path for an artifact contributed by this origin: `[link_id, leaf_name]`.
    pub fn module_path_for(&self, leaf_name: &str) -> Vec<String> {
        vec![self.link_id.clone(), leaf_name.to_string()]
    }

    /// Whether the slot offers named endpoints, which the node opens while it
    /// runs, and not the one that lasts as long as the node.
    pub fn offers_named_endpoints(&self) -> bool {
        !self.cardinality.is_scalar()
    }

    /// The schema key of the leaf `local` on this slot, one file per slot as
    /// `consumed_topic_schema_key` gives a consumer slot: two slots of one
    /// contract can refine the shape of a member differently.
    pub fn scoped_schema_key(&self, local: &str) -> String {
        format!("implements_{}_{local}", self.link_id)
    }
}

/// The failure kinds that the member `name` of `section` can give: the kinds
/// of peppy and, for a member of a contract (`origin` is `Some`), the kinds
/// of that contract that the member lists. A native member gives the kinds
/// of peppy only.
pub(crate) fn member_failure_kinds(
    origin: Option<&ContractOrigin>,
    section: MemberSection,
    name: &str,
) -> MemberFailureKinds {
    match origin {
        Some(origin) => origin.failure_kinds.of(section, name),
        None => MemberFailureKinds::peppy_only(),
    }
}

/// Builds a schema key scoped to `origin` when `Some`, falling back to the
/// raw `local` key when the artifact is the node's own (native) declaration.
pub(crate) fn scoped_schema_key(origin: Option<&ContractOrigin>, local: &str) -> String {
    match origin {
        Some(o) => o.scoped_schema_key(local),
        None => local.to_string(),
    }
}

/// Identifies the pairing slot a peer topic belongs to. "Pairing" names the
/// mechanism/contract/slot; "peer" names the other end. Both directions of a
/// pairing live under the slot's module (`paired_topics/<link_id>/<topic>`),
/// keyed by `link_id` like every other slot-backed category.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerContext {
    /// The node's own pairing-slot `link_id` (`depends_on.pairings[].link_id` or
    /// `depends_on.pairing_observers[].link_id`).
    pub link_id: String,
    pub pairing_name: String,
    pub pairing_tag: String,
    /// The slot's declared `cardinality`: how many pairs a participant slot
    /// holds, or how many pairings an observer slot watches. It picks the
    /// generated accessors and the harness knobs of the slot.
    pub cardinality: Cardinality,
}

impl PeerContext {
    /// Module path for a topic of this slot: `[link_id, topic]`.
    pub fn module_path_for(&self, topic_name: &str) -> Vec<String> {
        vec![self.link_id.clone(), topic_name.to_string()]
    }
}

/// Which slot kind consumes a pairing topic. Both language generators scaffold
/// the two the same way and differ only in module header, subscription runtime,
/// and artifact classification, so the discriminant lives here rather than once
/// per generator.
#[derive(Clone, Copy)]
pub(crate) enum PairTopicConsumerKind {
    Peer,
    /// An observer slot, carrying the cardinality that types its generated
    /// source accessor. A participant slot has none: a pairing is 1:1.
    Observed(Cardinality),
}

/// The per-message identity tag a held `Subscription`'s `next()` yields
/// alongside the decoded message: each module kind tags with its slot
/// accessor's own identity type, received pre-tagged from the inner
/// subscription. Which kind tags with which identity, and the name the
/// generated code binds it to, is the same fact in both languages, so it lives
/// here; each generator renders only the type name in its own syntax.
#[derive(Clone, Copy)]
pub(crate) enum SubscriptionTag {
    /// `(ProducerRef, message)`: bound-set consumer modules.
    Producer,
    /// `(PeerInfo, message)`: peer pairing modules.
    Peer,
    /// `(ObservedSource, message)`: observer modules.
    ObservedSource,
    /// `(Turn, message)`: the commands that a device takes.
    Turn,
    /// `(ProducerRef, message)`: the commands of a device, for a reader.
    Device,
}

impl SubscriptionTag {
    /// The name the generated `next()` binds the tag to.
    pub(crate) fn binding(self) -> &'static str {
        match self {
            Self::Producer => "producer",
            Self::Peer => "peer",
            Self::ObservedSource => "source",
            Self::Turn => "turn",
            Self::Device => "device",
        }
    }
}

/// A topic that the consumers of a contract emit, a command to the node that
/// implements it.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandTopic {
    pub name: String,
    pub qos_profile: QoSProfile,
    pub message_format: MessageFormat,
}

/// A contract that this node implements and whose commands it takes.
#[derive(Debug, Clone)]
pub struct DeviceSlot {
    pub origin: ContractOrigin,
    pub commands: Vec<CommandTopic>,
}

impl DeviceSlot {
    /// [`ContractOrigin::offers_named_endpoints`] of the slot.
    pub fn offers_named_endpoints(&self) -> bool {
        self.origin.offers_named_endpoints()
    }
}

/// The commands that this node uses on one contract that it depends on.
#[derive(Debug, Clone)]
pub struct CommandSlot {
    /// The context of [`DependencyContext::contract`].
    pub dependency: DependencyContext,
    /// The commands that this node sends, or `None` for a node that only
    /// reads them.
    pub written: Option<WrittenCommands>,
    /// The commands that this node reads.
    pub read: Vec<CommandTopic>,
}

impl CommandSlot {
    /// A slot that uses no command of the contract of `dependency`.
    pub fn new(dependency: DependencyContext) -> Self {
        Self {
            dependency,
            written: None,
            read: Vec::new(),
        }
    }
}

/// The commands that a node sends on one contract slot, and how it gets the
/// turn that it sends them under.
#[derive(Debug, Clone)]
pub struct WrittenCommands {
    pub access: WriteAccess,
    pub topics: Vec<CommandTopic>,
}

/// Backstop for the pairing document's flat topic-name uniqueness rule:
/// two peer artifacts must never land on the same `paired_topics/<link_id>/<topic>`
/// module path. Shared by the Rust and Python generators so the invariant
/// cannot drift between them.
pub(crate) fn ensure_no_peer_collision(
    sections: &[InterfaceArtifact],
    module_path: &[String],
    peer: &PeerContext,
    topic: &NativeEmittedTopic,
) -> Result<()> {
    let collides = sections.iter().any(|s| {
        matches!(
            s.kind,
            InterfaceKind::PeerEmittedTopic
                | InterfaceKind::PeerConsumedTopic
                | InterfaceKind::ObservedTopic
        ) && s.module_path == module_path
    });
    if collides {
        return Err(Error::PeerTopicNameCollision {
            link_id: peer.link_id.clone(),
            topic: topic.name.clone(),
        });
    }
    Ok(())
}

/// Identifies a dependency a consumer pulls from. `producer_name` +
/// `producer_tag` pin the labelled producer for codegen: a real node for
/// `depends_on.nodes`, or the contract's `(name, tag)` when the consumer
/// pulls in via `depends_on.contracts` (there's no producer node in that
/// case, but the labels still need a stable identity). `origin` is `Some`
/// exactly when the dependency is a contract document, whose consumed
/// artifacts address [`SenderTarget::Contract`]: node dependencies expose
/// native interfaces only, so their consumed artifacts always address
/// [`SenderTarget::Node`].
///
/// `link_id` is the consumer manifest slot whose runtime binding resolves
/// this dependency's bound producer set, sized per `cardinality`. On the
/// wire the consumer never pins by `link_id` (producers always advertise
/// the `_` sentinel); instead the generated call sites splice processor
/// bound-set lookups by `link_id`.
/// `cardinality` picks the generated accessor shape so the launch-validated
/// guarantee lives in the type: a `one` slot exposes `bound_producer()`
/// returning the sole `&ProducerRef`, `zero_or_one` the same name returning an
/// `Option`, `one_or_more` exposes `bound_producers()` returning a never-empty
/// `NonEmptyProducers`, and `zero_or_more` exposes `bound_producers()`
/// returning a plain, possibly empty list. Everything else is uniform across
/// cardinalities: topics subscribe to the complete set, and services / actions
/// take one explicit, membership-checked member of it.
///
/// [`SenderTarget::Contract`]: pmi::SenderTarget::Contract
/// [`SenderTarget::Node`]: pmi::SenderTarget::Node
#[derive(Debug, Clone)]
pub struct DependencyContext {
    pub producer_name: String,
    pub producer_tag: String,
    pub origin: Option<ContractOrigin>,
    pub link_id: String,
    pub cardinality: Cardinality,
}

impl DependencyContext {
    /// Build a context for a node dependency. Node dependencies expose
    /// native interfaces only, so no origin is involved.
    pub fn native(
        node_name: impl Into<String>,
        node_tag: impl Into<String>,
        link_id: impl Into<String>,
        cardinality: Cardinality,
    ) -> Self {
        Self {
            producer_name: node_name.into(),
            producer_tag: node_tag.into(),
            origin: None,
            link_id: link_id.into(),
            cardinality,
        }
    }

    /// Build a context for a `depends_on.contracts` dependency. There is
    /// no producer node here; `producer_name` / `producer_tag` carry the
    /// contract's `(name, tag)` so codegen labels stay readable, and
    /// `origin` is set to the same `(name, tag)` so consumer-side codegen
    /// takes the `SenderTarget::Contract` path. `failure_kinds` are the
    /// kinds of the contract and of each of its members, which the
    /// generated clients parse each failure against.
    pub fn contract(
        contract_name: impl Into<String>,
        contract_tag: impl Into<String>,
        link_id: impl Into<String>,
        cardinality: Cardinality,
        failure_kinds: ContractKinds,
    ) -> Self {
        let contract_name = contract_name.into();
        let contract_tag = contract_tag.into();
        let link_id = link_id.into();
        Self {
            producer_name: contract_name.clone(),
            producer_tag: contract_tag.clone(),
            origin: Some(ContractOrigin {
                link_id: link_id.clone(),
                contract_name,
                contract_tag,
                cardinality,
                failure_kinds,
            }),
            link_id,
            cardinality,
        }
    }

    /// The failure kinds the consumed member `name` of `section` can give:
    /// the kinds of peppy, and the kinds of its contract that it lists for a
    /// `depends_on.contracts` dependency. A node dependency exposes native
    /// members only, which give the kinds of peppy only.
    pub fn member_failure_kinds(&self, section: MemberSection, name: &str) -> MemberFailureKinds {
        member_failure_kinds(self.origin.as_ref(), section, name)
    }

    /// Pre-wrapped doc lines stating how a caller selects `target` from
    /// this slot's bound set, spliced into the generated consumed service
    /// `poll` and action `fire_goal` docs in both languages. Names the
    /// slot's cardinality-typed accessor, so the sentence differs per
    /// cardinality while the explicit `target` parameter stays uniform.
    pub fn target_selection_doc(&self) -> &'static [&'static str] {
        match self.cardinality {
            Cardinality::One => &[
                "This slot declares cardinality `one`: `target` is its sole bound",
                "producer, returned by `bound_producer()`; the explicit parameter",
                "keeps call sites uniform across cardinalities.",
            ],
            Cardinality::ZeroOrOne => &[
                "This slot declares cardinality `zero_or_one`: `target` is the",
                "producer `bound_producer()` returns while the slot is bound. A",
                "vacant slot has no target at all, so the caller branches on that",
                "accessor before it has a call to make.",
            ],
            Cardinality::OneOrMore => &[
                "This slot declares cardinality `one_or_more`: `target` is a",
                "caller-selected member of the never-empty `bound_producers()`",
                "set, and addressing several members is a plain loop at the call",
                "site.",
            ],
            Cardinality::ZeroOrMore => &[
                "This slot declares cardinality `zero_or_more`: `target` is a",
                "caller-selected member of the possibly empty `bound_producers()`",
                "set, and addressing several members is a plain loop at the call",
                "site.",
            ],
        }
    }

    /// The doc of the module-level bound-producer accessor, shared verbatim
    /// by both language generators (the same mechanism as
    /// [`Self::target_selection_doc`]) so the bound-set guarantees are
    /// stated once. The `one_or_more` prose stops mid-sentence ("so"): the
    /// clause that finishes it names one language's API, so it comes from
    /// `language`, as in `observed_sources_doc`.
    pub fn bound_producers_doc(&self, language: DocLanguage) -> AccessorDoc {
        match self.cardinality {
            Cardinality::One => AccessorDoc {
                summary: "The producer bound to this module's slot.",
                body: &[
                    "The binding is fixed when the node starts (no live discovery; a",
                    "producer disconnecting never rebinds it) and shared by every",
                    "generated module referencing this slot. This slot declares",
                    "cardinality `one`: launch validation resolved exactly one producer,",
                    "so the accessor is singular and infallible.",
                ],
                api_note: None,
                closing: &[],
            },
            Cardinality::ZeroOrOne => AccessorDoc {
                summary: "The producer bound to this module's slot, if any.",
                body: &[
                    "The binding is fixed when the node starts (no live discovery; a",
                    "producer disconnecting never rebinds it) and shared by every",
                    "generated module referencing this slot.",
                    "This slot declares cardinality `zero_or_one`: launch validation",
                    "resolved at most one producer, and nothing is bound wherever the",
                    "deployment wrote the slot vacant.",
                ],
                api_note: None,
                closing: &[],
            },
            Cardinality::OneOrMore => AccessorDoc {
                summary: "The producer set currently bound to this module's slot, in plan order.",
                body: &[
                    "A join can grow the set and a removal shrink it, so call the accessor at the",
                    "point of use; a producer disconnecting never changes it. Every generated module",
                    "referencing this slot reads the same set.",
                    "This slot declares cardinality `one_or_more`: the set is never empty, so",
                ],
                api_note: Some(language.never_empty_tail()),
                closing: &[],
            },
            Cardinality::ZeroOrMore => AccessorDoc {
                summary: "The producer set currently bound to this module's slot, in plan order.",
                body: &[
                    "A join can grow the set and a removal shrink it, so call the accessor at the",
                    "point of use; a producer disconnecting never changes it. Every generated module",
                    "referencing this slot reads the same set.",
                    "This slot declares cardinality `zero_or_more`: the set may be empty, so",
                    "callers handle the empty case.",
                ],
                api_note: None,
                closing: &[],
            },
        }
    }

    /// The doc of the `bound_members()` accessor a set slot carries beside
    /// `bound_producers()`: the same set, each member with the copy its
    /// instance belongs to. `None` for a scalar slot, whose one member is
    /// what the launch bound. Shared by both language generators; the
    /// never-empty tail of a `one_or_more` slot comes from `language`, as in
    /// [`Self::bound_producers_doc`].
    pub fn bound_members_doc(&self, language: DocLanguage) -> Option<AccessorDoc> {
        match self.cardinality {
            Cardinality::One | Cardinality::ZeroOrOne => None,
            Cardinality::OneOrMore => Some(AccessorDoc {
                summary: "The members of the set currently bound to this module's slot, in plan order.",
                body: &[
                    "Each member is a producer with the copy its instance belongs to, `None` for",
                    "one the launcher deploys outside any copy. The same set `bound_producers()`",
                    "answers by producer alone, read under the same rules; a node that groups",
                    "producers by copy reads this one.",
                    "This slot declares cardinality `one_or_more`: the set is never empty, so",
                ],
                api_note: Some(language.never_empty_tail()),
                closing: &[],
            }),
            Cardinality::ZeroOrMore => Some(AccessorDoc {
                summary: "The members of the set currently bound to this module's slot, in plan order.",
                body: &[
                    "Each member is a producer with the copy its instance belongs to, `None` for",
                    "one the launcher deploys outside any copy. The same set `bound_producers()`",
                    "answers by producer alone, read under the same rules; a node that groups",
                    "producers by copy reads this one.",
                    "This slot declares cardinality `zero_or_more`: the set may be empty, so",
                    "callers handle the empty case.",
                ],
                api_note: None,
                closing: &[],
            }),
        }
    }
}

/// The sentence a subscription's doc carries on a set slot, whose members a
/// join grows and a removal shrinks; a scalar slot's subscription has none.
pub(crate) fn follows_the_set_doc(cardinality: Cardinality) -> Option<&'static str> {
    (!cardinality.is_scalar())
        .then_some("The subscription follows the set as a join grows it or a removal shrinks it.")
}

/// The sentence a topic's generated publisher and subscription docs carry
/// when the topic retains; a live-only topic's docs have none.
pub(crate) fn retention_doc(retention: TopicRetention) -> Option<String> {
    let TopicRetention::Latest { depth } = retention else {
        return None;
    };
    Some(match depth.get() {
        1 => "The topic retains its newest message: a subscription that starts later also \
              receives it."
            .to_string(),
        depth => format!(
            "The topic retains its newest {depth} messages: a subscription that starts later \
             also receives them."
        ),
    })
}

/// Pre-wrapped doc lines for an observer module's source accessor, the
/// observation counterpart of [`DependencyContext::bound_producers_doc`] and
/// shared verbatim by both language generators. The first line stands alone as
/// the summary sentence.
///
/// It carries the one difference that matters against a bound producer set: the
/// daemon keeps each member's incarnation and liveness current under the
/// reader. Both kinds of set gain and lose members as copies join and leave;
/// the planner sizes every set the slot holds, at launch and at each join or
/// removal, and node startup re-checks the seed against the same rule, so the
/// slot's declared floor holds on every read, which is what lets the accessor
/// be typed.
///
/// The `one_or_more` prose deliberately stops mid-sentence ("so"): the clause
/// that finishes it names one language's API, so it comes from `language`
/// rather than from the shared body. Taking the language here, at construction,
/// is what keeps a floored accessor from being emitted with the sentence
/// unfinished.
pub(crate) fn observed_sources_doc(cardinality: Cardinality, language: DocLanguage) -> AccessorDoc {
    match cardinality {
        Cardinality::One => AccessorDoc {
            summary: "The pairing this module's observer slot observes.",
            body: &[
                "The daemon keeps the member's incarnation and liveness current, and a",
                "source that is down stays observed. This slot declares cardinality `one`:",
                "the plan binds exactly one pairing to it, so the accessor is singular and",
                "has no absent case to answer.",
            ],
            api_note: None,
            closing: OBSERVER_CLOSING_NOTE,
        },
        Cardinality::ZeroOrOne => AccessorDoc {
            summary: "The pairing this module's observer slot observes, if any.",
            body: &[
                "The daemon keeps the member's incarnation and liveness current, and a",
                "source that is down stays observed. This slot declares",
                "cardinality `zero_or_one`: the deployment binds at most one pairing to",
                "it, and `None` is the steady state wherever it wrote the slot vacant.",
            ],
            api_note: None,
            closing: OBSERVER_CLOSING_NOTE,
        },
        Cardinality::OneOrMore => AccessorDoc {
            summary: "Every pairing this module's observer slot observes, in plan order.",
            body: &[
                "The daemon keeps each member's incarnation and liveness current, a copy",
                "joining or leaving adds or removes members, and a member whose source is",
                "down stays in the set, at its position. This slot declares",
                "cardinality `one_or_more`: every plan binds at least one pairing to it,",
                "so the set is never empty and",
            ],
            api_note: Some(language.never_empty_tail()),
            closing: OBSERVER_CLOSING_NOTE,
        },
        Cardinality::ZeroOrMore => AccessorDoc {
            summary: "Every pairing this module's observer slot observes, in plan order.",
            body: &[
                "The daemon keeps each member's incarnation and liveness current, a copy",
                "joining or leaving adds or removes members, and a member whose source is",
                "down stays in the set, at its position. This slot declares",
                "cardinality `zero_or_more`: the plan may bind no pairing at all, so the",
                "empty set is an expected steady state.",
            ],
            api_note: None,
            closing: OBSERVER_CLOSING_NOTE,
        },
    }
}

/// The note every observer accessor's doc ends on.
const OBSERVER_CLOSING_NOTE: &[&str] = &[
    "Purely local configuration state; there is no health-derived helper,",
    "because a third node's health is not knowable here.",
];

/// The note every multi pairing slot's `peers()` doc ends on.
const PEER_SET_CLOSING_NOTE: &[&str] = &[
    "Each member carries the copy its peer belongs to, so pairs from one",
    "`stack join` group by `copy`; `publish_to` names a member's `info`.",
];

/// The doc of a multi pairing slot's `peers()` accessor, shared by both
/// generators; `None` for a scalar slot, which exposes `paired()` and
/// `wait_paired()`.
pub(crate) fn peer_set_doc(cardinality: Cardinality) -> Option<AccessorDoc> {
    match cardinality {
        Cardinality::One | Cardinality::ZeroOrOne => None,
        Cardinality::OneOrMore => Some(AccessorDoc {
            summary: "Every pair this module's slot currently holds, in establishment order.",
            body: &[
                "The set is live: a pair joins it when its peer's instance starts and",
                "leaves it when either side stops. This slot declares cardinality",
                "`one_or_more`: the plan pairs at least one peer to it, and the set",
                "still empties once every peer has stopped.",
            ],
            api_note: None,
            closing: PEER_SET_CLOSING_NOTE,
        }),
        Cardinality::ZeroOrMore => Some(AccessorDoc {
            summary: "Every pair this module's slot currently holds, in establishment order.",
            body: &[
                "The set is live: a pair joins it when its peer's instance starts and",
                "leaves it when either side stops. This slot declares cardinality",
                "`zero_or_more`: the plan may pair nothing to it, so the empty set is an",
                "expected steady state.",
            ],
            api_note: None,
            closing: PEER_SET_CLOSING_NOTE,
        }),
    }
}

/// The generated language a doc sentence is being written for. Every accessor
/// doc is otherwise shared verbatim by both generators; this names the one
/// place they cannot be, which is where the prose has to spell an API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocLanguage {
    Rust,
    Python,
}

impl DocLanguage {
    /// The clause finishing a floored set's never-empty sentence, in this
    /// language's own terms. Shared by the observer accessor and the
    /// bound-producer accessor, which make the same guarantee about the same
    /// kind of set and so should word it identically.
    pub fn never_empty_tail(self) -> &'static str {
        match self {
            Self::Rust => "`first()` is infallible.",
            Self::Python => "`[0]` is always valid.",
        }
    }
}

/// The prose of one generated accessor, with its summary sentence separated so
/// each language applies its own convention: Python opens the docstring with
/// `summary` and puts the rest after a blank line, Rust emits every line as one
/// `///` block. Splitting it in the type is what keeps that convention out of
/// the callers' indexing.
#[derive(Debug)]
pub struct AccessorDoc {
    pub summary: &'static str,
    /// The rest of the prose, without [`Self::api_note`] or
    /// [`Self::closing`].
    pub body: &'static [&'static str],
    /// The language-specific clause finishing [`Self::body`]'s last sentence,
    /// where the cardinality leaves one open. Resolved when the doc is built,
    /// so reading it cannot drop it.
    pub api_note: Option<&'static str>,
    /// The note the accessor's doc ends on, shared by every cardinality of
    /// one slot kind.
    pub closing: &'static [&'static str],
}

impl AccessorDoc {
    /// Everything after the summary: the cardinality's prose, then its API tail
    /// sentence where it has one, then the closing note. The tail sits ahead of
    /// the closing note because it finishes the cardinality's sentence.
    pub fn body_lines(&self) -> impl Iterator<Item = &'static str> {
        self.body
            .iter()
            .copied()
            .chain(self.api_note)
            .chain(self.closing.iter().copied())
    }

    /// Every line in order, for a language with no summary-line convention.
    pub fn lines(&self) -> impl Iterator<Item = &'static str> {
        std::iter::once(self.summary).chain(self.body_lines())
    }
}

/// Describes a concrete subscriber/exposer interface that a deployment requires.
///
/// Construct values through the [`DeploymentInterface`] constructors
/// (`consumed_service`, `emitted_topic`, …) rather than naming these fields directly; that keeps
/// callers decoupled from the variant layout. The variants stay public so consumers can read them
/// back via [`DeploymentInterface::interface`] in an exhaustive `match`; that read shape is the
/// deliberate, semver-relevant contract.
#[derive(Debug, Clone)]
pub enum InterfaceVariant {
    EmittedTopic {
        topic: NativeEmittedTopic,
        origin: Option<ContractOrigin>,
    },
    ExposedService {
        service: NativeExposedService,
        origin: Option<ContractOrigin>,
    },
    ExposedAction {
        action: NativeExposedAction,
        origin: Option<ContractOrigin>,
    },
    ConsumedTopic {
        topic: ConsumedTopic,
        message_format: MessageFormat,
        /// The retention the topic's producer declares.
        retention: TopicRetention,
        dependency: DependencyContext,
    },
    ConsumedService {
        service: ConsumedService,
        request_format: MessageFormat,
        response_format: MessageFormat,
        dependency: DependencyContext,
    },
    ConsumedAction {
        action: ConsumedAction,
        messages: ConsumedActionMessage,
        dependency: DependencyContext,
    },
    /// A pairing topic this node's role emits. The `NativeEmittedTopic`
    /// shape carries the pairing doc's per-topic fields (name, qos,
    /// `message_format`); `peer` carries the slot identity.
    PeerEmittedTopic {
        topic: NativeEmittedTopic,
        peer: PeerContext,
    },
    /// A pairing topic the counterpart role emits (this node consumes it).
    PeerConsumedTopic {
        topic: NativeEmittedTopic,
        peer: PeerContext,
    },
    /// A pairing topic emitted by an observed role that this node passively
    /// taps as an observer (never a pairing participant). Lands in the same
    /// `paired_topics/<link_id>/<topic>` namespace as peer topics, but the
    /// generated module exposes `source()` instead of `paired()`/`wait_paired()`
    /// and subscribes via `subscribe_observed` rather than `subscribe_peer`.
    /// `observer` reuses `PeerContext`'s slot-identity fields (`link_id`, pairing
    /// name, pairing tag), which are exactly what an observer module needs.
    ObservedTopic {
        topic: NativeEmittedTopic,
        observer: PeerContext,
        /// The observer slot's declared `cardinality`, which types the
        /// generated accessor: `one` and `zero_or_one` emit `source()`, the
        /// multi cardinalities emit `sources()`. The generators read the
        /// accessor shape from this field, not from `observer.cardinality`.
        cardinality: Cardinality,
    },
    /// The commands that this node takes on a contract that it implements.
    DeviceSlot(DeviceSlot),
    /// The commands that this node sends or reads on a contract that it
    /// depends on.
    CommandSlot(CommandSlot),
}

/// Maps a deployment interface to the message format required to bind it.
#[derive(Debug, Clone)]
pub struct DeploymentInterface {
    interface: InterfaceVariant,
}

impl DeploymentInterface {
    pub fn new(interface: InterfaceVariant) -> Self {
        Self { interface }
    }

    /// A natively emitted (or contract-backed, resolved) topic.
    pub fn emitted_topic(topic: NativeEmittedTopic, origin: Option<ContractOrigin>) -> Self {
        Self::new(InterfaceVariant::EmittedTopic { topic, origin })
    }

    /// A natively exposed (or contract-backed, resolved) service.
    pub fn exposed_service(service: NativeExposedService, origin: Option<ContractOrigin>) -> Self {
        Self::new(InterfaceVariant::ExposedService { service, origin })
    }

    /// A natively exposed (or contract-backed, resolved) action.
    pub fn exposed_action(action: NativeExposedAction, origin: Option<ContractOrigin>) -> Self {
        Self::new(InterfaceVariant::ExposedAction { action, origin })
    }

    /// A consumed topic, with the message format and retention its producer
    /// declares and its dependency context.
    pub fn consumed_topic(
        topic: ConsumedTopic,
        message_format: MessageFormat,
        retention: TopicRetention,
        dependency: DependencyContext,
    ) -> Self {
        Self::new(InterfaceVariant::ConsumedTopic {
            topic,
            message_format,
            retention,
            dependency,
        })
    }

    /// A consumed service, with its resolved request/response formats and dependency.
    pub fn consumed_service(
        service: ConsumedService,
        request_format: MessageFormat,
        response_format: MessageFormat,
        dependency: DependencyContext,
    ) -> Self {
        Self::new(InterfaceVariant::ConsumedService {
            service,
            request_format,
            response_format,
            dependency,
        })
    }

    /// A consumed action, with its resolved message formats and dependency.
    pub fn consumed_action(
        action: ConsumedAction,
        messages: ConsumedActionMessage,
        dependency: DependencyContext,
    ) -> Self {
        Self::new(InterfaceVariant::ConsumedAction {
            action,
            messages,
            dependency,
        })
    }

    /// A pairing topic emitted by this node's role on the given slot.
    pub fn peer_emitted_topic(topic: NativeEmittedTopic, peer: PeerContext) -> Self {
        Self::new(InterfaceVariant::PeerEmittedTopic { topic, peer })
    }

    /// A pairing topic emitted by the counterpart role (consumed here).
    pub fn peer_consumed_topic(topic: NativeEmittedTopic, peer: PeerContext) -> Self {
        Self::new(InterfaceVariant::PeerConsumedTopic { topic, peer })
    }

    /// A pairing topic emitted by an observed role that this node taps as an
    /// observer, at the observer slot's declared cardinality.
    pub fn observed_topic(
        topic: NativeEmittedTopic,
        observer: PeerContext,
        cardinality: Cardinality,
    ) -> Self {
        Self::new(InterfaceVariant::ObservedTopic {
            topic,
            observer,
            cardinality,
        })
    }

    /// The commands that this node takes on a contract that it implements.
    pub fn device_slot(slot: DeviceSlot) -> Self {
        Self::new(InterfaceVariant::DeviceSlot(slot))
    }

    /// The commands that this node sends or reads on a contract that it
    /// depends on.
    pub fn command_slot(slot: CommandSlot) -> Self {
        Self::new(InterfaceVariant::CommandSlot(slot))
    }

    pub fn interface(&self) -> &InterfaceVariant {
        &self.interface
    }
}

#[derive(Debug, Clone)]
pub(crate) struct InterfaceArtifact {
    /// Module path under the category dir, leaf-last. Native artifacts have a
    /// single segment (the topic/service/action name); slot-backed artifacts
    /// have two segments (`[link_id, leaf_name]`) so they nest as
    /// `emitted_topics/{link_id}/{leaf_name}.rs`.
    pub module_path: Vec<String>,
    pub kind: InterfaceKind,
    pub code_output: String,
}

impl InterfaceArtifact {
    /// Builds an artifact for `leaf_name`, nesting under `{link_id}/{leaf_name}`
    /// when contract-backed, or a single-segment `[leaf_name]` for the node's
    /// own (native) declarations.
    pub(crate) fn for_leaf(
        origin: Option<&ContractOrigin>,
        leaf_name: &str,
        kind: InterfaceKind,
        code_output: String,
    ) -> Self {
        let module_path = match origin {
            Some(o) => o.module_path_for(leaf_name),
            None => vec![leaf_name.to_string()],
        };
        Self {
            module_path,
            kind,
            code_output,
        }
    }

    /// Returns the leaf segment (the topic/service/action name). Panics on an
    /// empty `module_path`, which would be a generator bug.
    #[cfg(test)]
    pub(crate) fn leaf_name(&self) -> &str {
        self.module_path
            .last()
            .map(String::as_str)
            .expect("InterfaceArtifact::module_path must not be empty")
    }
}

/// Collects deployment interfaces and produces generated artifacts when finalized.
///
/// # Lifecycle
/// Construct a backend via `new()` / `Default`, optionally call its setters
/// (`set_parameters`, and `set_container` on Python) in **any order**, register interfaces by
/// calling the `add_*` methods (usually via [`DeploymentInterface::register_with`]), then call
/// [`build`](LanguageGenerator::build), which consumes the generator and reads the
/// previously-set configuration. There is no "must call X before Y" hazard among the setters and
/// `add_*` methods; only `build` must come last.
///
/// The `add_*` methods are the internal incremental-build seam shared by both backends; external
/// callers normally drive them indirectly through `register_with` rather than calling them
/// directly.
pub trait LanguageGenerator {
    /// `origin` is `Some` when the topic is contract-backed (nests the
    /// artifact under `{link_id}/{leaf}`) and `None` for the node's own
    /// native declarations.
    fn add_emitted_topic(
        &mut self,
        topic: &NativeEmittedTopic,
        origin: Option<&ContractOrigin>,
    ) -> Result<()>;
    fn add_exposed_service(
        &mut self,
        service: &NativeExposedService,
        origin: Option<&ContractOrigin>,
    ) -> Result<()>;
    fn add_exposed_action(
        &mut self,
        action: &NativeExposedAction,
        origin: Option<&ContractOrigin>,
    ) -> Result<()>;
    fn add_consumed_topic(
        &mut self,
        topic: &ConsumedTopic,
        arguments: MessageFormat,
        retention: TopicRetention,
        dependency: &DependencyContext,
    ) -> Result<()>;
    fn add_consumed_service(
        &mut self,
        service: &ConsumedService,
        request_arguments: &MessageFormat,
        response_arguments: &MessageFormat,
        dependency: &DependencyContext,
    ) -> Result<()>;
    fn add_consumed_action(
        &mut self,
        action: &ConsumedAction,
        messages: &ConsumedActionMessage,
        dependency: &DependencyContext,
    ) -> Result<()>;
    /// A pairing topic emitted by this node's role: slot-scoped publisher
    /// (`link_id: Some(peer.link_id)`) under the `pairing` wire target.
    fn add_peer_emitted_topic(
        &mut self,
        topic: &NativeEmittedTopic,
        peer: &PeerContext,
    ) -> Result<()>;
    /// A pairing topic the counterpart role emits: a `subscribe_peer`-backed
    /// subscription that follows the slot's live pin.
    fn add_peer_consumed_topic(
        &mut self,
        topic: &NativeEmittedTopic,
        peer: &PeerContext,
    ) -> Result<()>;
    /// A pairing topic an observed role emits, tapped passively: a
    /// `subscribe_observed`-backed subscription that follows each observed
    /// source instance's lifecycle. The module exposes the slot's sources and
    /// never a publisher; `cardinality` decides whether that accessor is
    /// singular (`source()`) or a set (`sources()`).
    fn add_observed_topic(
        &mut self,
        topic: &NativeEmittedTopic,
        observer: &PeerContext,
        cardinality: Cardinality,
    ) -> Result<()>;
    /// The commands of a contract that this node implements: a
    /// `subscribe_commands`-backed subscription for each of them, whose
    /// messages come with the turn of their writer, and the slot's
    /// `write_access` module.
    fn add_device_slot(&mut self, slot: &DeviceSlot) -> Result<()>;
    /// The commands of a contract that this node depends on: a publisher for
    /// each one that it sends, a `subscribe_written`-backed subscription for
    /// each one that it reads, and the slot's `write_access` module.
    fn add_command_slot(&mut self, slot: &CommandSlot) -> Result<()>;
    /// Consumes the generator and writes the generated library to `to_path`.
    fn build(
        self,
        to_path: impl AsRef<Path>,
        peppy_dirs: &PeppyDirs,
        deploy_mode: CrateDeployMode,
    ) -> Result<()>;
}

impl DeploymentInterface {
    pub fn register_with<B: LanguageGenerator + ?Sized>(&self, backend: &mut B) -> Result<()> {
        match self.interface() {
            InterfaceVariant::EmittedTopic { topic, origin } => {
                backend.add_emitted_topic(topic, origin.as_ref())
            }
            InterfaceVariant::ExposedService { service, origin } => {
                backend.add_exposed_service(service, origin.as_ref())
            }
            InterfaceVariant::ExposedAction { action, origin } => {
                backend.add_exposed_action(action, origin.as_ref())
            }
            InterfaceVariant::ConsumedTopic {
                topic,
                message_format,
                retention,
                dependency,
            } => backend.add_consumed_topic(topic, message_format.clone(), *retention, dependency),
            InterfaceVariant::ConsumedService {
                service,
                request_format,
                response_format,
                dependency,
            } => backend.add_consumed_service(service, request_format, response_format, dependency),
            InterfaceVariant::ConsumedAction {
                action,
                messages,
                dependency,
            } => backend.add_consumed_action(action, messages, dependency),
            InterfaceVariant::PeerEmittedTopic { topic, peer } => {
                backend.add_peer_emitted_topic(topic, peer)
            }
            InterfaceVariant::PeerConsumedTopic { topic, peer } => {
                backend.add_peer_consumed_topic(topic, peer)
            }
            InterfaceVariant::ObservedTopic {
                topic,
                observer,
                cardinality,
            } => backend.add_observed_topic(topic, observer, *cardinality),
            InterfaceVariant::DeviceSlot(slot) => backend.add_device_slot(slot),
            InterfaceVariant::CommandSlot(slot) => backend.add_command_slot(slot),
        }
    }
}

/// Filters out empty `MessageFormat`s, returning `None` for formats with no fields.
pub(crate) fn non_empty_message_format(format: Option<&MessageFormat>) -> Option<&MessageFormat> {
    format.filter(|format| !format.0.is_empty())
}

/// Refuses a message format that the generators cannot emit: a reserved
/// payload field name, a fixed-length array of non-scalar items, or two
/// nested types that get the same generated name. Both generators run these
/// rules, in this order, on every format they map; `context` names the
/// format in a reserved-name error.
pub(crate) fn validate_generatable_message_format(
    format: &MessageFormat,
    context: &str,
) -> Result<()> {
    validate_message_format_field_names(format, context)?;
    validate_fixed_length_array_items(format)?;
    validate_generated_type_name_collisions(format, "Message")
}

/// Refuses a fixed-length array whose items are not scalars, the rule the
/// generators and the MCP catalog share through `config`; the violation is
/// mapped onto this crate's error vocabulary.
fn validate_fixed_length_array_items(format: &MessageFormat) -> Result<()> {
    format
        .check_fixed_length_array_items()
        .map_err(|violation| format_rule_error(violation, ""))
}

/// Validates payload field names used inside a message format.
///
/// Some names are reserved by transport metadata and cannot be used in
/// payload schemas; the rule itself lives in `config` beside the format
/// model, shared with the MCP catalog.
fn validate_message_format_field_names(format: &MessageFormat, context: &str) -> Result<()> {
    let normalized_context = if context.trim().is_empty() {
        "message_format"
    } else {
        context
    };
    format
        .check_reserved_field_names()
        .map_err(|violation| format_rule_error(violation, normalized_context))
}

fn format_rule_error(violation: FormatRuleViolation, context: &str) -> Error {
    match violation {
        FormatRuleViolation::ReservedFieldName { field, path } => {
            Error::UnauthorizedMessageFieldName {
                field,
                path,
                context: context.to_owned(),
            }
        }
        FormatRuleViolation::UnsupportedFixedArrayItemType { field, item } => {
            Error::UnsupportedFixedArrayItemType { field, item }
        }
    }
}

/// Validates that generated type names for nested objects and array-of-object items
/// do not collide within the same message format.
///
/// For example, a field `frames` (array of objects) generates `{prefix}FramesItem`,
/// while a sibling field `frames_item` (object) also generates `{prefix}FramesItem`.
/// This function detects such collisions and returns an error.
fn validate_generated_type_name_collisions(
    format: &MessageFormat,
    struct_prefix: &str,
) -> Result<()> {
    validate_sibling_type_name_collisions(&format.0, struct_prefix)
}

/// Returns the generated type name and nested fields for a field that
/// produces a nested struct: an object field (`{prefix}FieldName`) or an
/// array-of-objects field (the array item type name). Fields of any other
/// shape generate no type and return `None`.
fn generated_object_child<'a>(
    struct_prefix: &str,
    field_name: &str,
    schema: &'a SchemaType,
) -> Option<(String, &'a IndexMap<String, SchemaType>)> {
    match schema {
        SchemaType::Object(object) => {
            Some((nested_type_name(struct_prefix, field_name), &object.fields))
        }
        SchemaType::Array(array) => match array.items.as_ref() {
            SchemaType::Object(object) => Some((
                array_item_type_name(struct_prefix, field_name),
                &object.fields,
            )),
            _ => None,
        },
        _ => None,
    }
}

/// The field names of one struct, keyed by their spelling after one
/// normalization of a target language (a Python identifier, a Rust
/// identifier, a capnp field name). Two different fields that normalize to
/// the same spelling would become one generated field, so the second one is
/// refused.
pub(crate) struct NormalizedFieldNames<'a> {
    language: PeppygenLanguage,
    normalization: &'static str,
    context: &'a str,
    first_field_by_spelling: HashMap<String, String>,
}

impl<'a> NormalizedFieldNames<'a> {
    pub(crate) fn new(
        language: PeppygenLanguage,
        normalization: &'static str,
        context: &'a str,
    ) -> Self {
        Self {
            language,
            normalization,
            context,
            first_field_by_spelling: HashMap::new(),
        }
    }

    /// Records `field_name` under its `normalized` spelling. A different
    /// field already recorded under that spelling is a collision, reported
    /// with both field names.
    pub(crate) fn claim(&mut self, normalized: String, field_name: &str) -> Result<()> {
        match self.first_field_by_spelling.entry(normalized) {
            Entry::Vacant(entry) => {
                entry.insert(field_name.to_string());
                Ok(())
            }
            Entry::Occupied(entry) if entry.get() == field_name => Ok(()),
            Entry::Occupied(entry) => Err(Error::FieldNameNormalizationCollision {
                language: self.language,
                context: self.context.to_string(),
                normalization: self.normalization,
                normalized: entry.key().clone(),
                first_field: entry.get().clone(),
                second_field: field_name.to_string(),
            }),
        }
    }
}

fn validate_sibling_type_name_collisions(
    fields: &IndexMap<String, SchemaType>,
    struct_prefix: &str,
) -> Result<()> {
    let mut seen: HashMap<String, String> = HashMap::new();

    for (field_name, schema) in fields {
        let Some((generated_name, child_fields)) =
            generated_object_child(struct_prefix, field_name, schema)
        else {
            continue;
        };

        if let Some(previous_field) = seen.get(&generated_name) {
            return Err(Error::GeneratedTypeNameCollision {
                context: struct_prefix.to_string(),
                type_name: generated_name,
                first_field: previous_field.clone(),
                second_field: field_name.clone(),
            });
        }
        seen.insert(generated_name.clone(), field_name.clone());

        // The generated name doubles as the nested struct prefix.
        validate_sibling_type_name_collisions(child_fields, &generated_name)?;
    }

    Ok(())
}

/// One generated Cap'n Proto schema file, keyed by its file stem.
///
/// `source` is the schema text exactly as the message-format mapper rendered
/// it (root struct still named `Message`); `schema` is what gets written to
/// disk, with the root struct renamed to the generator's chosen identity.
/// The unsubstituted `source` is what `register_schema` compares when a
/// second registration lands on the same file stem: identical text is the
/// consumer and the mock of one slot sharing a file, anything else is a
/// naming collision that must fail loudly.
#[derive(Debug, Clone)]
pub(crate) struct CapnpSchema {
    schema_key: String,
    file_stem: String,
    struct_module: String,
    source: String,
    schema: String,
}

impl CapnpSchema {
    pub(crate) fn new(
        schema_key: String,
        file_stem: String,
        struct_module: String,
        source: String,
        schema: String,
    ) -> Self {
        Self {
            schema_key,
            file_stem,
            struct_module,
            source,
            schema,
        }
    }

    /// The raw schema key the first registration used for this file.
    pub(crate) fn schema_key(&self) -> &str {
        &self.schema_key
    }

    pub(crate) fn file_stem(&self) -> &str {
        &self.file_stem
    }

    pub(crate) fn struct_module(&self) -> &str {
        &self.struct_module
    }

    /// The mapper's schema text before the root-struct rename.
    pub(crate) fn source(&self) -> &str {
        &self.source
    }

    /// The schema text written to disk.
    pub(crate) fn schema(&self) -> &str {
        &self.schema
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ModuleCategory {
    EmittedTopics,
    ConsumedTopics,
    ExposedServices,
    ConsumedServices,
    ExposedActions,
    ConsumedActions,
    /// Both directions of every pairing slot: `paired_topics/<link_id>/<topic>`.
    PairedTopics,
    /// Who writes on each contract slot with consumer-emitted topics:
    /// `write_access/<link_id>`.
    WriteAccess,
    /// Test-only per-link mocks: `mock/{deps,pairings,observed}/<link_id>`.
    /// Compilation is gated behind the peppygen `testing` cargo feature.
    Mock,
    /// Test-only harness + own-surface observation clients:
    /// `fixtures/{harness,emitted_topics,exposed_services,exposed_actions}`.
    /// Compilation is gated behind the peppygen `testing` cargo feature.
    Fixtures,
}

impl ModuleCategory {
    pub(crate) const ALL: [Self; 10] = [
        Self::EmittedTopics,
        Self::ConsumedTopics,
        Self::ExposedServices,
        Self::ConsumedServices,
        Self::ExposedActions,
        Self::ConsumedActions,
        Self::PairedTopics,
        Self::WriteAccess,
        Self::Mock,
        Self::Fixtures,
    ];

    pub(crate) fn from_kind(kind: InterfaceKind) -> Self {
        match kind {
            InterfaceKind::EmittedTopic => Self::EmittedTopics,
            InterfaceKind::ConsumedTopic => Self::ConsumedTopics,
            InterfaceKind::ExposedService => Self::ExposedServices,
            InterfaceKind::ConsumedService => Self::ConsumedServices,
            InterfaceKind::ExposedAction => Self::ExposedActions,
            InterfaceKind::ConsumedAction => Self::ConsumedActions,
            InterfaceKind::PeerEmittedTopic
            | InterfaceKind::PeerConsumedTopic
            | InterfaceKind::ObservedTopic => Self::PairedTopics,
            InterfaceKind::WriteAccess => Self::WriteAccess,
            InterfaceKind::Mock => Self::Mock,
            InterfaceKind::Fixture => Self::Fixtures,
        }
    }

    pub(crate) fn dir_name(self) -> &'static str {
        match self {
            Self::EmittedTopics => "emitted_topics",
            Self::ConsumedTopics => "consumed_topics",
            Self::ExposedServices => "exposed_services",
            Self::ConsumedServices => "consumed_services",
            Self::ExposedActions => "exposed_actions",
            Self::ConsumedActions => "consumed_actions",
            Self::PairedTopics => "paired_topics",
            Self::WriteAccess => "write_access",
            Self::Mock => "mock",
            Self::Fixtures => "fixtures",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_retaining_topics_doc_sentence_counts_its_messages() {
        assert_eq!(retention_doc(TopicRetention::LiveOnly), None);
        assert_eq!(
            retention_doc(TopicRetention::latest(1).unwrap()).unwrap(),
            "The topic retains its newest message: a subscription that starts later also receives it."
        );
        assert_eq!(
            retention_doc(TopicRetention::latest(3).unwrap()).unwrap(),
            "The topic retains its newest 3 messages: a subscription that starts later also receives them."
        );
    }

    #[test]
    fn dependency_context_constructors_set_origin_and_link_id() {
        // native: no origin.
        let native = DependencyContext::native("uvc_camera", "v1", "cam_left", Cardinality::One);
        assert_eq!(native.producer_name, "uvc_camera");
        assert_eq!(native.producer_tag, "v1");
        assert!(native.origin.is_none());
        assert_eq!(native.link_id, "cam_left");

        // contract: no producer node; (name, tag) double as producer identity and origin.
        let contract = DependencyContext::contract(
            "camera_contract",
            "v2",
            "cam_left",
            Cardinality::One,
            lens_failure_kinds(),
        );
        assert_eq!(contract.producer_name, "camera_contract");
        assert_eq!(contract.producer_tag, "v2");
        assert_eq!(
            contract.origin,
            Some(ContractOrigin {
                link_id: "cam_left".to_string(),
                contract_name: "camera_contract".to_string(),
                contract_tag: "v2".to_string(),
                cardinality: Cardinality::One,
                failure_kinds: lens_failure_kinds(),
            })
        );
        assert_eq!(contract.link_id, "cam_left");
    }

    /// The kinds of a camera contract that declares `lens_covered`, which
    /// its `capture` service lists.
    fn lens_failure_kinds() -> ContractKinds {
        let lens_covered = config::failure_kind::FailureKindName::parse("lens_covered").unwrap();
        ContractKinds::new(
            config::failure_kind::ContractFailureKinds::new([(
                lens_covered.clone(),
                "The lens is covered".to_string(),
            )])
            .unwrap(),
            [(
                MemberSection::Service,
                "capture".to_owned(),
                vec![lens_covered],
            )],
        )
        .unwrap()
    }

    #[test]
    fn a_contract_member_gives_the_kinds_it_lists_and_a_native_member_those_of_peppy() {
        let native = DependencyContext::native("uvc_camera", "v1", "cam", Cardinality::One);
        assert_eq!(
            native.member_failure_kinds(MemberSection::Service, "capture"),
            MemberFailureKinds::peppy_only()
        );

        let contract = DependencyContext::contract(
            "camera_contract",
            "v2",
            "cam",
            Cardinality::One,
            lens_failure_kinds(),
        );
        let kinds = contract.member_failure_kinds(MemberSection::Service, "capture");
        assert!(kinds.allows("lens_covered"));
        assert!(kinds.allows("rejected"));
        assert_eq!(
            member_failure_kinds(contract.origin.as_ref(), MemberSection::Service, "capture"),
            lens_failure_kinds().of(MemberSection::Service, "capture")
        );
        assert_eq!(
            contract.member_failure_kinds(MemberSection::Service, "info"),
            MemberFailureKinds::peppy_only(),
            "a member that lists no kind gives the kinds of peppy"
        );
        assert_eq!(
            member_failure_kinds(None, MemberSection::Action, "capture"),
            MemberFailureKinds::peppy_only()
        );
    }

    #[test]
    fn two_slots_of_one_contract_share_neither_a_module_path_nor_a_schema_key() {
        let slot = |link_id: &str| ContractOrigin {
            link_id: link_id.to_string(),
            contract_name: "depth_camera".to_string(),
            contract_tag: "v1".to_string(),
            cardinality: Cardinality::One,
            failure_kinds: ContractKinds::default(),
        };
        let (left, right) = (slot("cam_left"), slot("cam_right"));
        assert_eq!(
            left.module_path_for("video_stream"),
            vec!["cam_left".to_string(), "video_stream".to_string()]
        );
        assert_eq!(
            left.scoped_schema_key("video_stream"),
            "implements_cam_left_video_stream"
        );
        assert_eq!(
            right.scoped_schema_key("video_stream"),
            "implements_cam_right_video_stream"
        );
    }

    #[test]
    fn reject_reserved_message_field_name() {
        let format: MessageFormat = json5::from_str(
            r#"
            {
                instance_id: "string",
                value: "u8"
            }
            "#,
        )
        .unwrap();

        let err = validate_message_format_field_names(&format, "test.topic").unwrap_err();

        let Error::UnauthorizedMessageFieldName {
            field,
            path,
            context,
        } = err
        else {
            panic!("expected UnauthorizedMessageFieldName, got: {err:?}");
        };
        assert_eq!(field, "instance_id");
        assert_eq!(path, "instance_id");
        assert_eq!(context, "test.topic");
    }

    #[test]
    fn reject_reserved_nested_message_field_name() {
        let format: MessageFormat = json5::from_str(
            r#"
            {
                header: {
                    $type: "object",
                    instance_id: "string"
                }
            }
            "#,
        )
        .unwrap();

        let err = validate_message_format_field_names(&format, "test.topic").unwrap_err();

        let Error::UnauthorizedMessageFieldName { field, path, .. } = err else {
            panic!("expected UnauthorizedMessageFieldName, got: {err:?}");
        };
        assert_eq!(field, "instance_id");
        assert_eq!(path, "header.instance_id");
    }

    #[test]
    fn reject_fixed_string_array() {
        let format: MessageFormat = json5::from_str(
            r#"
            {
                labels: {
                    $type: "array",
                    $items: "string",
                    $length: 3
                }
            }
            "#,
        )
        .unwrap();

        let err = validate_fixed_length_array_items(&format).unwrap_err();
        let Error::UnsupportedFixedArrayItemType { field, item } = err else {
            panic!("expected UnsupportedFixedArrayItemType, got: {err:?}");
        };
        assert_eq!(field, "labels");
        assert_eq!(item, "string");
    }

    #[test]
    fn reject_fixed_object_array() {
        let format: MessageFormat = json5::from_str(
            r#"
            {
                frames: {
                    $type: "array",
                    $items: {
                        $type: "object",
                        name: "string"
                    },
                    $length: 4
                }
            }
            "#,
        )
        .unwrap();

        let err = validate_fixed_length_array_items(&format).unwrap_err();
        let Error::UnsupportedFixedArrayItemType { field, item } = err else {
            panic!("expected UnsupportedFixedArrayItemType, got: {err:?}");
        };
        assert_eq!(field, "frames");
        assert_eq!(item, "object");
    }

    #[test]
    fn allow_fixed_i32_array() {
        let format: MessageFormat = json5::from_str(
            r#"
            {
                samples: {
                    $type: "array",
                    $items: "i32",
                    $length: 4
                }
            }
            "#,
        )
        .unwrap();

        validate_fixed_length_array_items(&format).expect("fixed i32 arrays are supported");
    }

    #[test]
    fn reject_array_item_type_name_collision() {
        let format: MessageFormat = json5::from_str(
            r#"
            {
                frames: {
                    $type: "array",
                    $items: {
                        $type: "object",
                        x: "i32",
                        y: "i32"
                    }
                },
                frames_item: {
                    $type: "object",
                    id: "u16"
                }
            }
            "#,
        )
        .unwrap();

        let err = validate_generated_type_name_collisions(&format, "Message").unwrap_err();
        let Error::GeneratedTypeNameCollision {
            context,
            type_name,
            first_field,
            second_field,
        } = err
        else {
            panic!("expected GeneratedTypeNameCollision, got: {err:?}");
        };
        assert_eq!(context, "Message");
        assert_eq!(type_name, "MessageFramesItem");
        assert_eq!(first_field, "frames");
        assert_eq!(second_field, "frames_item");
    }

    #[test]
    fn allow_non_colliding_array_and_object_fields() {
        let format: MessageFormat = json5::from_str(
            r#"
            {
                frames: {
                    $type: "array",
                    $items: {
                        $type: "object",
                        x: "i32"
                    }
                },
                metadata: {
                    $type: "object",
                    id: "u16"
                }
            }
            "#,
        )
        .unwrap();

        validate_generated_type_name_collisions(&format, "Message")
            .expect("non-colliding fields should pass");
    }

    #[test]
    fn reject_nested_array_item_type_name_collision() {
        let format: MessageFormat = json5::from_str(
            r#"
            {
                outer: {
                    $type: "object",
                    frames: {
                        $type: "array",
                        $items: {
                            $type: "object",
                            x: "i32"
                        }
                    },
                    frames_item: {
                        $type: "object",
                        id: "u16"
                    }
                }
            }
            "#,
        )
        .unwrap();

        let err = validate_generated_type_name_collisions(&format, "Message").unwrap_err();
        let Error::GeneratedTypeNameCollision {
            context,
            type_name,
            first_field,
            second_field,
        } = err
        else {
            panic!("expected GeneratedTypeNameCollision, got: {err:?}");
        };
        assert_eq!(context, "MessageOuter");
        assert_eq!(type_name, "MessageOuterFramesItem");
        assert_eq!(first_field, "frames");
        assert_eq!(second_field, "frames_item");
    }
}
