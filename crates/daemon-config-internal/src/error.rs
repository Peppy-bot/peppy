//! Errors for the daemon-side document models.

use config::node::Cardinality;
use config::runtime::LinkTarget;
use thiserror::Error;

/// The literal a wall domain is written as, as the clock refusals
/// quote it back.
const WALL_CLOCK_LITERAL: &str = crate::internal::launcher::WALL_CLOCK;

pub(crate) type Result<T> = core::result::Result<T, Error>;

/// Formats `items` as a `\n  - `-prefixed bulleted list (no leading or
/// trailing newline outside the bullets themselves). Used to render
/// validation/binding error collections inside parent diagnostic strings.
pub fn format_bulleted<T, I>(items: I) -> String
where
    T: core::fmt::Display,
    I: IntoIterator<Item = T>,
{
    items.into_iter().map(|e| format!("\n  - {e}")).collect()
}

/// Formats `items` as a comma-separated list of backtick-quoted names, for
/// naming a set of offenders inline in a diagnostic ("core nodes `a`, `b`").
/// Returns an empty string for an empty iterator; callers that need a word
/// there ("nothing") should check emptiness themselves.
pub fn format_quoted_list<T, I>(items: I) -> String
where
    T: core::fmt::Display,
    I: IntoIterator<Item = T>,
{
    items
        .into_iter()
        .map(|item| format!("`{item}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Deserializes JSON5 content with field-path tracking.
///
/// On error, prepends the JSON path (e.g. `execution.run_cmd`) to standard
/// serde error messages. `StructuredError`s (custom validation) are propagated
/// unchanged since they already contain descriptive messages.
pub(crate) fn deserialize_json5_with_path<'de, T>(content: &'de str) -> Result<T>
where
    T: serde::de::Deserialize<'de>,
{
    config::deserialize_json5_with_structured_errors(
        content,
        |s: StructuredError| Error::Parsing(ParsingError::from(s)),
        |message| Error::Parsing(ParsingError::CannotParseConfig(message)),
    )
}

/// Whether `msg` encodes a [`StructuredError`], which a reader of the
/// message decodes and so must find as the serializer wrote it.
pub(crate) fn is_structured_refusal(msg: &str) -> bool {
    json5::from_str::<StructuredError>(msg).is_ok()
}

/// Whether a declared slot is a node dep (matched by `(name, tag)` identity)
/// or a contract dep (matched against the producer's `manifest.implements`). Used
/// in error payloads so messages can name the expected category in singular
/// human form instead of leaking the `depends_on.nodes` / `depends_on.contracts`
/// field path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotKind {
    Node,
    Contract,
}

impl core::fmt::Display for SlotKind {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Node => "node",
            Self::Contract => "contract",
        })
    }
}

/// Payload for [`ParsingError::BindingTargetMismatch`]. Kept as a separate
/// struct (and boxed in the variant) so the seven `String` fields do not
/// inflate `ParsingError` past the `clippy::result_large_err` threshold.
#[derive(Debug, Clone, Error)]
#[error(
    "binding `{binding}` on instance `{owner_instance_id}`: target \
     `{target_instance_id}` deploys node `{actual_name}:{actual_tag}`, \
     but slot expects node `{expected_name}:{expected_tag}`"
)]
pub struct BindingTargetMismatch {
    pub owner_instance_id: String,
    pub binding: String,
    pub target_instance_id: String,
    pub expected_name: String,
    pub expected_tag: String,
    pub actual_name: String,
    pub actual_tag: String,
}

/// Payload for [`ParsingError::BindingContractNotImplemented`]. Raised when a
/// `--link` targets a contract slot but the producer's `manifest.implements`
/// list does not include the requested `(contract_name, contract_tag)`.
///
/// Boxed in the variant for the same `clippy::result_large_err` reason as the
/// other binding error payloads.
#[derive(Debug, Clone, Error)]
#[error(
    "binding `{binding}` on instance `{owner_instance_id}`: target \
     `{target_instance_id}` deploys `{producer_name}:{producer_tag}`, but \
     the slot requires contract `{contract_name}:{contract_tag}` (add it \
     to the producer's `manifest.implements`)"
)]
pub struct BindingContractNotImplemented {
    pub owner_instance_id: String,
    pub binding: String,
    pub target_instance_id: String,
    pub contract_name: String,
    pub contract_tag: String,
    pub producer_name: String,
    pub producer_tag: String,
}

/// Payload for [`ParsingError::LinkTargetEndpoint`]. The part of a link target
/// after the instance does not name what the link connects to. Boxed in the
/// variant for the same `result_large_err` reason as the other payloads.
#[derive(Debug, Clone, Error)]
#[error("link `{link}` on instance `{owner_instance_id}`: target `{target}` {problem}")]
pub struct LinkTargetEndpoint {
    pub owner_instance_id: String,
    pub link: String,
    pub target: LinkTarget,
    pub problem: EndpointProblem,
}

impl LinkTargetEndpoint {
    pub(crate) fn error(
        owner_instance_id: &str,
        link: &str,
        target: &LinkTarget,
        problem: EndpointProblem,
    ) -> ParsingError {
        ParsingError::LinkTargetEndpoint(Box::new(Self {
            owner_instance_id: owner_instance_id.to_owned(),
            link: link.to_owned(),
            target: target.clone(),
            problem,
        }))
    }
}

/// Why a link target settles on no endpoint. The text follows the target in
/// the message of [`LinkTargetEndpoint`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EndpointProblem {
    #[error(
        "names a slot, and a `depends_on.nodes` slot links to the instance itself: write \
         `<instance>`"
    )]
    OnNode,
    #[error(
        "names a slot that does not implement `{contract}`; it is implemented at: {}",
        format_quoted_list(slots)
    )]
    UnknownSlot {
        contract: String,
        slots: Vec<String>,
    },
    #[error(
        "leaves the slot open, and several implement the contract: {}. Name one of them, as in \
         `<instance>/<slot>`",
        format_quoted_list(slots)
    )]
    SeveralSlots { slots: Vec<String> },
    #[error(
        "names no endpoint, and the contract is offered as named endpoints at: {}. Write \
         `<instance>/<slot>/<endpoint>`",
        format_quoted_list(slots)
    )]
    SlotOfMembersOpen { slots: Vec<String> },
    #[error("names an endpoint of a slot that is one endpoint: write `<instance>/<slot>`")]
    MemberOfScalar,
    #[error("names an endpoint that another target of the link names: a slot lists each once")]
    Repeated,
}

/// Payload for [`ParsingError::DuplicateInstanceIdAcrossStack`]. Boxed in
/// the variant for the same `result_large_err` reason as the other binding
/// variants.
///
/// Two instances anywhere in the running stack (any `(node_name,
/// node_tag)`) share an `instance_id`. The binding model addresses
/// producers by `instance_id` only, so a stack-wide duplicate would make
/// `--link KEY@id` ambiguous.
#[derive(Debug, Clone, Error)]
#[error(
    "duplicate instance_id `{instance_id}`: used by both `{name_a}:{tag_a}` \
     and `{name_b}:{tag_b}` (instance_ids must be unique across the stack)"
)]
pub struct DuplicateInstanceIdAcrossStack {
    pub instance_id: String,
    pub name_a: String,
    pub tag_a: String,
    pub name_b: String,
    pub tag_b: String,
}

/// Payload for [`ParsingError::BindingCopyFillsSlotTwice`]. One copy filled
/// a slot that holds one member per copy with several of its instances.
/// Boxed in the variant for the same `result_large_err` reason as the other
/// binding payloads.
///
/// `Display` is hand-written because the count and the list are two readings
/// of `members`.
#[derive(Debug, Clone)]
pub struct BindingCopyFillsSlotTwice {
    /// The copy's name.
    pub copy: String,
    pub owner_instance_id: String,
    pub link_id: String,
    /// The ids the copy's fragment wrote for the instances it bound.
    pub members: Vec<String>,
}

impl std::fmt::Display for BindingCopyFillsSlotTwice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            copy,
            owner_instance_id,
            link_id,
            members,
        } = self;
        write!(
            f,
            "copy `{copy}` fills `{owner_instance_id}.links.{link_id}` with {} instances ({}), \
             and `{link_id}` holds one member per copy. Name one of them under `{link_id}` in \
             the option's `add_links`",
            members.len(),
            format_quoted_list(members)
        )
    }
}

impl std::error::Error for BindingCopyFillsSlotTwice {}

/// Payload for [`ParsingError::BindingMemberOutsideCopy`]. A slot whose
/// consumer addresses its members by copy was filled by an instance the
/// launcher deploys outside every copy. Boxed in the variant for the same
/// `result_large_err` reason as the other binding payloads.
#[derive(Debug, Clone, Error)]
#[error(
    "`{member}` fills `{owner_instance_id}.links.{link_id}` from outside any copy, and \
     every member of `{link_id}` belongs to a copy. Add it from the launcher's \
     `adjustments` under the copy's option, with `add_links: {{ {link_id}: [\"<target>\"] }}` on \
     `{owner_instance_id}`, and drop it from `{owner_instance_id}`'s `links`"
)]
pub struct BindingMemberOutsideCopy {
    /// The member, as a link writes it.
    pub member: String,
    pub owner_instance_id: String,
    pub link_id: String,
}

/// Payload for [`ParsingError::WritersExclude`]. Two slots of a plan write to
/// one contract of one instance, and at least one of them holds the write
/// access for as long as it is linked.
#[derive(Debug, Clone, Error)]
#[error(
    "link `{link_id}` of instance `{owner_instance_id}` writes to `{contract}` at \
     `{device}` with `write_access: \"{access}\"`, and link `{existing_link_id}` of \
     instance `{existing_instance_id}` writes to it with `write_access: \"{existing_access}\"`. An \
     endpoint takes one `while_linked` writer or any number of `on_demand` writers: remove one of \
     the two links, or give both nodes `write_access: \"on_demand\"`"
)]
pub struct WritersExclude {
    pub owner_instance_id: String,
    pub link_id: String,
    pub access: config::node::WriteAccess,
    pub contract: String,
    /// The endpoint, as a link writes it.
    pub device: String,
    pub existing_instance_id: String,
    pub existing_link_id: String,
    pub existing_access: config::node::WriteAccess,
}

/// Payload for [`ParsingError::ClockMismatch`]. A consumer and a producer it
/// is linked to read different clocks, so one side would be interpreting the
/// other's timestamps against a clock that never produced them.
#[derive(Debug, Clone, Error)]
#[error(
    "`{consumer}` reads clock {consumer_clock} and `{producer}` reads {producer_clock}, so their \
     binding `{link_id}` would carry timestamps neither side can read on its own clock. Bind \
     both instances to one domain, or give each domain its own instance of the node"
)]
pub struct ClockMismatch {
    pub consumer: String,
    /// `wall`, or the domain as `name@core_node`.
    pub consumer_clock: String,
    pub producer: String,
    pub producer_clock: String,
    /// The slot of the consumer that the link fills.
    pub link_id: String,
}

/// Payload for [`ParsingError::LinkUnknownSlot`]. A `links:` key (or
/// `--link KEY`) that names no `depends_on.{nodes,contracts}` slot of the
/// instance's node. Every link key must be a declared slot `link_id`; there
/// are no free-form keys.
#[derive(Debug, Clone, Error)]
#[error(
    "link `{link}` on instance `{owner_instance_id}` names no \
     declared slot; declared link_ids: [{declared_link_ids}]"
)]
pub struct LinkUnknownSlot {
    pub owner_instance_id: String,
    pub link: String,
    pub declared_link_ids: String,
}

/// Payload for [`ParsingError::TopicRateUnknownTopic`]. A rate in the
/// `framework.topic_rates` of an instance for a topic that is no
/// `topics.emits` entry of its node: an entry is named by its `link_id`, or
/// by none for a topic the node declares itself, and its `name`.
#[derive(Debug, Clone, Error)]
#[error(
    "`framework.topic_rates` on instance `{owner_instance_id}` states a rate for the topic \
     {topic}, which its node does not emit; emitted topics: [{emitted_topics}]"
)]
pub struct TopicRateUnknownTopic {
    pub owner_instance_id: String,
    /// The topic as the rate names it.
    pub topic: String,
    pub emitted_topics: String,
}

/// Payload for [`ParsingError::BindingSlotUnfulfilled`]. A declared
/// `depends_on` slot of cardinality `one`, `zero_or_one` or `one_or_more`
/// with no `links` entry. Only a `zero_or_more` slot may be left out (its
/// empty set is a valid value); there is no wildcard fallback for the others,
/// and a `zero_or_one` slot that runs empty says so with a written vacancy.
///
/// `Display` is hand-written rather than derived because both the launcher
/// link shape it suggests and the remedy it offers follow the slot's
/// cardinality.
#[derive(Debug, Clone)]
pub struct BindingSlotUnfulfilled {
    pub owner_instance_id: String,
    pub link_id: String,
    pub slot_kind: SlotKind,
    pub slot_name: String,
    pub slot_tag: String,
    pub cardinality: Cardinality,
}

impl std::fmt::Display for BindingSlotUnfulfilled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            owner_instance_id,
            link_id,
            slot_kind,
            slot_name,
            slot_tag,
            cardinality,
        } = self;
        let link_shape = link_shape_hint(link_id, *cardinality);
        let fix = uncovered_slot_fix(link_id, *cardinality);
        write!(
            f,
            "instance `{owner_instance_id}` leaves slot `{link_id}` ({slot_kind} \
             `{slot_name}:{slot_tag}`, cardinality `{cardinality}`) unfulfilled. Bind it \
             (launcher `{link_shape}` / `--link {link_id}@<producer_instance_id>`, repeatable on \
             a multi slot), {fix}, or remove the dependency from the node manifest"
        )
    }
}

impl std::error::Error for BindingSlotUnfulfilled {}

#[derive(Debug, Error, Clone)]
pub enum ParsingError {
    // -- General document syntax
    #[error("Cannot read {0}: {1}")]
    CannotRead(String, std::io::ErrorKind),
    #[error("Cannot parse configuration: {0}")]
    CannotParseConfig(String),
    #[error("Empty content found in: {0}")]
    EmptyContent(String),

    // -- launcher instances
    #[error("Duplicate name: {0}")]
    DuplicateName(String),

    // -- deployments
    #[error("Invalid deployment source: {0}")]
    InvalidDeploymentSource(String),

    // -- launcher: links
    #[error(
        "link `{link}` on instance `{owner_instance_id}` refers to unknown instance_id `{instance_id}`"
    )]
    UnknownInstanceId {
        owner_instance_id: String,
        link: String,
        instance_id: String,
    },
    #[error(
        "link key `{link}` on instance `{owner_instance_id}` is the reserved producer-default sentinel and cannot be used as a link id"
    )]
    LinkSentinelKey {
        owner_instance_id: String,
        link: String,
    },
    /// A `--link KEY@VALUE` / `links:` key that names no
    /// `depends_on.{nodes,contracts}` slot.
    #[error(transparent)]
    LinkUnknownSlot(Box<LinkUnknownSlot>),
    /// A rate in `framework.topic_rates` for a topic the node of the instance
    /// does not emit.
    #[error(transparent)]
    TopicRateUnknownTopic(Box<TopicRateUnknownTopic>),
    /// A `links:` key (or `--link KEY`) that names a daemon target of the
    /// instance's node, a `depends_on.daemon` entry, which the daemon that
    /// runs the instance binds itself.
    #[error(
        "link `{link}` on instance `{owner_instance_id}` names daemon target `{link}`, which \
         takes no link: the daemon that runs the instance serves it, and a launcher gives the \
         target a scope in `daemon_scopes` instead"
    )]
    LinkToDaemonTarget {
        owner_instance_id: String,
        link: String,
    },
    /// A declared `one` / `zero_or_one` / `one_or_more` slot with no `links`
    /// entry. Only a `zero_or_more` slot may be left out; there is no
    /// wildcard fallback for the others. Boxed for the same
    /// `result_large_err` reason as the other binding variants.
    #[error(transparent)]
    BindingSlotUnfulfilled(Box<BindingSlotUnfulfilled>),
    /// A launch-file array value (of any length, single-element and empty
    /// included) on a scalar slot (`one` or `zero_or_one`). The binding
    /// value's shape mirrors the slot's declared cardinality: a scalar slot
    /// takes a scalar string only.
    #[error(
        "binding `{binding}` on instance `{owner_instance_id}` is an array, but the slot's \
         cardinality is `{cardinality}`: bind a scalar \
         (`{binding}: \"<producer_instance_id>\"`), or declare \
         `cardinality: \"one_or_more\"` / `\"zero_or_more\"` on the dependency to accept a \
         producer array"
    )]
    BindingArrayOnScalarSlot {
        owner_instance_id: String,
        binding: String,
        cardinality: Cardinality,
    },
    /// A launch-file scalar value on a `one_or_more` / `zero_or_more` slot.
    /// Multi-cardinality slots take an array of instance ids, even for a
    /// single producer.
    #[error(
        "binding `{binding}` on instance `{owner_instance_id}` is a scalar, but the slot's \
         cardinality is `{cardinality}`: bind an array \
         (`{binding}: [\"<producer_instance_id>\", ...]`)"
    )]
    BindingScalarOnMultiSlot {
        owner_instance_id: String,
        binding: String,
        cardinality: Cardinality,
    },
    /// An empty array on a `one_or_more` slot: the binding entry exists but
    /// its set does not meet the slot's minimum of one producer. (An empty
    /// array is a valid definition only for `zero_or_more`.)
    #[error(
        "binding `{binding}` on instance `{owner_instance_id}` is an empty array, but the \
         slot's cardinality is `one_or_more`: bind at least one producer, or declare \
         `cardinality: \"zero_or_more\"` on the dependency if an empty set is meaningful"
    )]
    BindingCardinalityUnmet {
        owner_instance_id: String,
        binding: String,
    },
    /// Repeated `--link KEY@…` occurrences on a scalar slot (`one` or
    /// `zero_or_one`). Flag repetition accumulates a multi slot's set and
    /// stays a hard error on a scalar one.
    #[error(
        "{target_count} `--link {binding}@…` occurrences on instance `{owner_instance_id}`, \
         but the slot's cardinality is `{cardinality}`: pass exactly one, or declare \
         `cardinality: \"one_or_more\"` / `\"zero_or_more\"` on the dependency"
    )]
    BindingSingleSlotMultipleTargets {
        owner_instance_id: String,
        binding: String,
        cardinality: Cardinality,
        target_count: usize,
    },
    /// Boxed payload so this variant does not grow `ParsingError` past the
    /// `clippy::result_large_err` threshold; without the indirection, the
    /// seven `String` fields would inflate every `Result` that carries a
    /// `ParsingError`.
    #[error(transparent)]
    BindingTargetMismatch(Box<BindingTargetMismatch>),
    /// A `--link` targets a contract slot but the producer doesn't
    /// declare the requested contract in `manifest.implements`. Boxed for
    /// the same `result_large_err` reason as the other binding variants.
    #[error(transparent)]
    BindingContractNotImplemented(Box<BindingContractNotImplemented>),
    /// The slot or the endpoint of a `links:` target does not name what the
    /// link connects to.
    #[error(transparent)]
    LinkTargetEndpoint(Box<LinkTargetEndpoint>),
    /// Two instances anywhere in the running stack share an `instance_id`.
    /// Boxed for the same `result_large_err` reason as the other binding
    /// variants.
    #[error(transparent)]
    DuplicateInstanceIdAcrossStack(Box<DuplicateInstanceIdAcrossStack>),
    /// One copy filled a slot holding one member per copy with several of
    /// its instances. Boxed for the same `result_large_err` reason as the
    /// other binding variants.
    #[error(transparent)]
    BindingCopyFillsSlotTwice(Box<BindingCopyFillsSlotTwice>),
    /// An instance the launcher deploys outside every copy filled a slot
    /// whose consumer addresses its members by copy. Boxed for the same
    /// `result_large_err` reason as the other binding variants.
    #[error(transparent)]
    BindingMemberOutsideCopy(Box<BindingMemberOutsideCopy>),

    // -- launcher/CLI: clocks
    #[error(
        "`{WALL_CLOCK_LITERAL}` is built in and names the time every machine already keeps, so \
         it cannot be declared. Bind an instance to it with `framework: {{ clock: \
         \"{WALL_CLOCK_LITERAL}\" }}`, or declare an alias such as `physical_robot: \
         \"{WALL_CLOCK_LITERAL}\"`. This launcher declares {domains}"
    )]
    ClockDomainReserved { domains: String },
    #[error(
        "clock domain `{domain}` names `{publisher}` as its publisher, which this launch does \
         not deploy. Name an instance it deploys: {instances}"
    )]
    ClockPublisherUnknown {
        domain: String,
        publisher: String,
        instances: String,
    },
    #[error(
        "clock domain `{domain}` names `{publisher}` as its publisher and this launch deploys no \
         instances. Deploy `{publisher}` under `deployments`: a simulated domain is supplied by \
         an instance the launch starts"
    )]
    ClockPublisherWithoutDeployments { domain: String, publisher: String },
    #[error(
        "instance `{instance}` is named the publisher of {domains}. An instance reads one \
         clock, so it can supply only one: give each domain its own publisher"
    )]
    ClockPublisherOfSeveral { instance: String, domains: String },
    #[error(
        "instance `{instance}` is the publisher of clock domain `{domain}` and also binds \
         `framework: {{ clock: \"{bound}\" }}`. The declaration already assigns its domain, \
         so drop the binding"
    )]
    ClockPublisherBound {
        instance: String,
        domain: String,
        bound: String,
    },
    #[error(
        "instance `{instance}` binds clock `{clock}`, which no `framework.clocks` entry \
         declares. Declare it, or name one of {declared}"
    )]
    ClockDomainUnknown {
        instance: String,
        clock: String,
        declared: String,
    },
    #[error(transparent)]
    ClockMismatch(Box<ClockMismatch>),
    #[error(transparent)]
    WritersExclude(Box<WritersExclude>),

    /// A `{ vacant: "<why>" }` value on a slot whose manifest does not declare
    /// it emptiable, or one that already has a spelling for its empty state.
    /// A deployment decides that a specific instance runs a slot empty; the
    /// node decides whether any deployment may.
    #[error(
        "link `{link_id}` on instance `{owner_instance_id}` is a producer-binding slot \
         (cardinality `{cardinality}`) and cannot be vacant. {refusal}"
    )]
    LinkVacantInvalid {
        owner_instance_id: String,
        link_id: String,
        cardinality: Cardinality,
        refusal: VacancyRefusal,
    },
}

/// Why a slot refuses `{ vacant: "<why>" }`, and what to write instead. The
/// three variants are three different facts with three different remedies: the
/// node has not declared the slot emptiable, the slot has no empty state at
/// all, or it has one and spells it another way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VacancyRefusal {
    /// The manifest declares the slot required, so no deployment may empty it.
    ManifestRequires,
    /// The slot cannot be empty in any spelling, so the only remedy is to fill
    /// it (or to declare a cardinality with a floor of zero).
    NoEmptyState,
    /// The slot may be empty, but writes it another way.
    SpelledDifferently,
}

impl std::fmt::Display for VacancyRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ManifestRequires => write!(
                f,
                "The node manifest declares it required: link it, or declare {EMPTIABLE_KEY}"
            ),
            Self::NoEmptyState => f.write_str(
                "It has no empty state: it takes at least one bound producer, or \
                 `cardinality: \"zero_or_more\"` on its `depends_on.nodes` / \
                 `depends_on.contracts` entry",
            ),
            Self::SpelledDifferently => {
                f.write_str("Its empty state is an empty array `[]`, or omitting the key entirely")
            }
        }
    }
}

/// The manifest key that declares a slot emptiable at a ceiling of one,
/// spelled once so the uncovered-slot remedy and
/// [`VacancyRefusal::ManifestRequires`] cannot drift on it. A slot that may
/// bind any number of producers says `cardinality: "zero_or_more"` instead and
/// spells its empty state as `[]` or an omitted key, so this key names the
/// scalar case alone.
const EMPTIABLE_KEY: &str =
    "`cardinality: \"zero_or_one\"` on its `depends_on.nodes` / `depends_on.contracts` entry";

/// The launcher `links:` shape that would fill a slot: a scalar slot takes a
/// single id, a multi slot an array.
fn link_shape_hint(link_id: &str, cardinality: Cardinality) -> String {
    if cardinality.is_scalar() {
        format!("links: {{ {link_id}: \"<producer_instance_id>\" }}")
    } else {
        format!("links: {{ {link_id}: [\"<producer_instance_id>\", ...] }}")
    }
}

/// The remedy clause for an uncovered slot, chosen by its cardinality: a
/// `zero_or_one` slot is offered the vacancy spelling, a `one` slot the
/// manifest key that would earn it an empty state and then the vacancy, since
/// the key alone leaves the slot just as uncovered, and a `one_or_more` slot
/// the cardinality whose empty state is an omitted key. A `zero_or_more` slot
/// is never uncovered (omission is its empty set); its arm only keeps the
/// match exhaustive so a new cardinality variant must choose a remedy here.
fn uncovered_slot_fix(link_id: &str, cardinality: Cardinality) -> String {
    let vacancy = format!(
        "leave it empty on purpose (`links: {{ {link_id}: {{ vacant: \"<why>\" }} }}` / \
         `--vacant-link '{link_id}=<why>'`)"
    );
    match cardinality {
        Cardinality::ZeroOrOne => format!("or {vacancy}"),
        Cardinality::OneOrMore => format!(
            "or, if it is meant to run empty, declare `cardinality: \"zero_or_more\"` on that \
             entry and then leave `{link_id}` out of `links:` (an omitted `zero_or_more` slot \
             is its own empty set)"
        ),
        Cardinality::One | Cardinality::ZeroOrMore => {
            format!("or, if it is meant to run empty, declare {EMPTIABLE_KEY} and then {vacancy}")
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub enum StructuredError {
    InvalidDeploymentSource(String),
    DuplicateName(String),
    UnknownInstanceId {
        owner_instance_id: String,
        link: String,
        instance_id: String,
    },
    LinkSentinelKey {
        owner_instance_id: String,
        link: String,
    },
}

impl StructuredError {
    pub(crate) fn json5_message(&self) -> String {
        json5::to_string(self).unwrap_or_else(|_| "serialization error".to_string())
    }
}

impl From<StructuredError> for ParsingError {
    fn from(s: StructuredError) -> Self {
        match s {
            StructuredError::InvalidDeploymentSource(detail) => {
                Self::InvalidDeploymentSource(detail)
            }
            StructuredError::DuplicateName(id) => Self::DuplicateName(id),
            StructuredError::UnknownInstanceId {
                owner_instance_id,
                link,
                instance_id,
            } => Self::UnknownInstanceId {
                owner_instance_id,
                link,
                instance_id,
            },
            StructuredError::LinkSentinelKey {
                owner_instance_id,
                link,
            } => Self::LinkSentinelKey {
                owner_instance_id,
                link,
            },
        }
    }
}

impl From<json5::Error> for ParsingError {
    fn from(err: json5::Error) -> Self {
        config::structured_json5_error::<StructuredError>(&err)
            .map_or_else(|| Self::CannotParseConfig(err.to_string()), Self::from)
    }
}

#[derive(Debug, Error)]
pub enum Error {
    // -- general
    #[error(transparent)]
    Io(#[from] std::io::Error),

    // -- Parsing error
    #[error(transparent)]
    Parsing(#[from] ParsingError),
    #[error("Serialize error: {0}")]
    Serialize(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_structured_error_deserialization() {
        // InvalidDeploymentSource
        let json = json5::to_string(&StructuredError::InvalidDeploymentSource(
            "bad source".to_string(),
        ))
        .unwrap();
        let err = ParsingError::from(json5::Error::custom(&json));
        if let ParsingError::InvalidDeploymentSource(msg) = err {
            assert_eq!(msg, "bad source");
        } else {
            panic!("Expected InvalidDeploymentSource, got {err:?}");
        }

        // DuplicateName
        let json = json5::to_string(&StructuredError::DuplicateName("id1".to_string())).unwrap();
        let err = ParsingError::from(json5::Error::custom(&json));
        if let ParsingError::DuplicateName(id) = err {
            assert_eq!(id, "id1");
        } else {
            panic!("Expected DuplicateName, got {err:?}");
        }
    }

    #[test]
    fn test_fallback_mechanism() {
        let raw_msg = "This is not JSON";
        let err = ParsingError::from(json5::Error::custom(raw_msg));
        if let ParsingError::CannotParseConfig(msg) = err {
            assert_eq!(msg, raw_msg);
        } else {
            panic!("Expected CannotParseConfig, got {err:?}");
        }

        let broken_json = "{ invalid json";
        let err = ParsingError::from(json5::Error::custom(broken_json));
        if let ParsingError::CannotParseConfig(msg) = err {
            assert_eq!(msg, broken_json);
        } else {
            panic!("Expected CannotParseConfig, got {err:?}");
        }
    }

    #[test]
    fn format_bulleted_empty_input_is_empty_string() {
        let out = format_bulleted(Vec::<String>::new());
        assert_eq!(out, "");
    }

    #[test]
    fn format_bulleted_prefixes_each_item_with_a_newline_bullet() {
        let out = format_bulleted(["first", "second"]);
        // Each item gets a leading "\n  - "; nothing is emitted around the list,
        // so it can be spliced straight into a parent diagnostic string.
        assert_eq!(out, "\n  - first\n  - second");
    }

    #[test]
    fn format_bulleted_accepts_any_display_type() {
        // Exercises the generic `T: Display` bound with a non-string item.
        let out = format_bulleted(1..=3);
        assert_eq!(out, "\n  - 1\n  - 2\n  - 3");
    }
}
