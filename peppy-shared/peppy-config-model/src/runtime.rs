mod clock;
mod copy_name;
mod core_node_name;
mod core_node_target;
mod endpoint;
pub use clock::{ClockBinding, ClockDomainId, ClockIncarnation, ClockRole, InvalidIncarnation};
pub use copy_name::{CopyName, CopyNameError};
pub use core_node_name::{CoreNodeName, CoreNodeNameError, MAX_CORE_NODE_NAME_LEN, SELF_CORE_NODE};
pub use core_node_target::CoreNodeTarget;
pub use endpoint::{EndpointMember, EndpointRef, LinkTarget};

use crate::common::AnyType;
use crate::consts::ALLOWED_CONFIG_CHARS;
use crate::error::{ParsingError, Result};
use crate::internal::node::SetupTimeout;
use crate::internal::rate::TopicRateOverrides;
use crate::internal::write_access::ProcessId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Validated identifier for node names, tags, instance ids, and core node
/// names in runtime configs: non-empty and restricted to
/// [`ALLOWED_CONFIG_CHARS`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(into = "String")]
pub struct Name(String);

impl Name {
    pub fn new<S: Into<String>>(s: S) -> std::result::Result<Self, ParsingError> {
        Self::try_from(s.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn is_valid_char(c: char) -> bool {
        ALLOWED_CONFIG_CHARS.contains(c)
    }
}

impl TryFrom<String> for Name {
    type Error = ParsingError;

    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        if value.is_empty() {
            return Err(ParsingError::EmptyName);
        }
        if value.chars().all(Self::is_valid_char) {
            return Ok(Self(value));
        }
        Err(ParsingError::InvalidName(
            value,
            ALLOWED_CONFIG_CHARS.to_string(),
        ))
    }
}

impl<'de> Deserialize<'de> for Name {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::de::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Self::try_from(s).map_err(|err| serde::de::Error::custom(err.to_string()))
    }
}

impl From<Name> for String {
    fn from(v: Name) -> Self {
        v.0
    }
}

impl std::fmt::Display for Name {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl AsRef<str> for Name {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl PartialEq<&str> for Name {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<Name> for &str {
    fn eq(&self, other: &Name) -> bool {
        *self == other.0
    }
}

impl PartialEq<String> for Name {
    fn eq(&self, other: &String) -> bool {
        self.0 == *other
    }
}

impl PartialEq<Name> for String {
    fn eq(&self, other: &Name) -> bool {
        *self == other.0
    }
}

impl PartialOrd for Name {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Name {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.cmp(&other.0)
    }
}

/// Fully-qualified producer address: `(core_node, instance_id)`, unique across
/// the whole mesh, and the endpoint of the instance that a contract link names.
/// Two endpoints of one instance are two producers. The validator stamps both
/// halves of the pair and the endpoint when it materializes bindings (the
/// `validate_bindings` pass in the peppy `daemon-config` crate).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ProducerRef {
    pub core_node: String,
    pub instance_id: String,
    /// The endpoint of the instance that implements a contract. `None`
    /// addresses the instance itself: a node that a `depends_on.nodes` entry
    /// names, a peer of a pair, a daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<EndpointRef>,
}

impl ProducerRef {
    pub fn new(core_node: impl Into<String>, instance_id: impl Into<String>) -> Self {
        Self {
            core_node: core_node.into(),
            instance_id: instance_id.into(),
            endpoint: None,
        }
    }

    /// The endpoint `endpoint` of this instance.
    #[must_use]
    pub fn at(self, endpoint: EndpointRef) -> Self {
        self.with_endpoint(Some(endpoint))
    }

    /// This instance with the endpoint that its address names, if any.
    #[must_use]
    pub fn with_endpoint(self, endpoint: Option<EndpointRef>) -> Self {
        Self { endpoint, ..self }
    }

    /// The instance alone, whatever endpoint of it this names.
    #[must_use]
    pub fn instance(&self) -> Self {
        Self::new(&self.core_node, &self.instance_id)
    }

    pub fn is_same_instance(&self, other: &Self) -> bool {
        self.core_node == other.core_node && self.instance_id == other.instance_id
    }

    /// The link target that names this producer on its machine: the instance
    /// id, with the endpoint when it names one.
    pub fn link_target(&self) -> String {
        match &self.endpoint {
            Some(endpoint) => format!("{}/{endpoint}", self.instance_id),
            None => self.instance_id.clone(),
        }
    }
}

/// `<link target>@<core node>`.
impl std::fmt::Display for ProducerRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}", self.link_target(), self.core_node)
    }
}

/// The first item repeating one before it, in declaration order.
///
/// The shared half of every distinct-members gate: each caller decides what
/// an empty list means and names its own refusal for the item returned here.
pub fn first_duplicate<T: Eq + std::hash::Hash>(items: &[T]) -> Option<&T> {
    let mut seen = HashSet::with_capacity(items.len());
    items.iter().find(|item| !seen.insert(*item))
}

/// The copy a producer belongs to: the copy's name, and the id the copy's
/// fragment wrote for it. For an instance of the copy that is the id that the
/// copy runs as [`instance_id_in_copy`], and for an endpoint of a shared
/// instance it is the part of the robot. Both halves travel together, so a
/// reader that groups producers by copy names each one inside its copy without
/// reading the minted id.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct CopyTag {
    pub name: Name,
    pub instance_id: Name,
}

impl CopyTag {
    /// The tag a pair of wire texts carries, both empty for an instance
    /// outside every copy. The one gate every wire boundary decodes the pair
    /// through, so half a tag is refused wherever it arrives.
    pub fn from_wire(
        copy: &str,
        instance_id: &str,
    ) -> std::result::Result<Option<Self>, ParsingError> {
        match (copy.is_empty(), instance_id.is_empty()) {
            (true, true) => Ok(None),
            (false, false) => Ok(Some(Self {
                name: Name::new(copy)?,
                instance_id: Name::new(instance_id)?,
            })),
            _ => Err(ParsingError::HalfCopyTag {
                copy: copy.to_owned(),
                instance_id: instance_id.to_owned(),
            }),
        }
    }

    /// The pair [`Self::from_wire`] reads: the copy's name and the id inside
    /// it, both empty for an instance outside every copy.
    pub fn to_wire(tag: Option<&Self>) -> (&str, &str) {
        tag.map_or(("", ""), |tag| {
            (tag.name.as_str(), tag.instance_id.as_str())
        })
    }
}

/// One member of a bound producer set: the producer's wire address and the
/// copy it belongs to (`None` for a producer outside any copy). A node holding
/// members from several copies groups them by `copy.name` and names each one by
/// `copy.instance_id`. The boot-config, node-info and delivery twin of the
/// wire's `BoundMember`; the producer-binding counterpart of [`PairedPeer`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct BoundMember {
    pub producer: ProducerRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<CopyTag>,
}

/// The id a launch mints for a copy's instance: the copy's name, `_`, then
/// the id the launcher wrote. Both halves are names and `_` is a name
/// character, so the join is a name.
pub fn instance_id_in_copy(copy: &Name, id: &str) -> Name {
    Name::try_from(format!("{copy}_{id}")).expect("two names joined by `_` are a name")
}

/// A member the launcher file binds outside any copy.
impl From<ProducerRef> for BoundMember {
    fn from(producer: ProducerRef) -> Self {
        Self {
            producer,
            copy: None,
        }
    }
}

/// The ordered producer set bound to one consumer slot. Order is plan order:
/// the launcher's array order (or the CLI's flag order), then the members each
/// joined copy adds, in the order the copies joined. It is preserved verbatim
/// from the validator through boot configs and deliveries to the generated
/// bound-producer accessors, so selecting the first member is deterministic.
/// A producer is a member once, whatever copy names it. The set's validated
/// size is the slot's declared `cardinality`: exactly one for `one` (the
/// default), at most one for `zero_or_one`, one or more for `one_or_more`,
/// zero or more for `zero_or_more`. An empty set has no bound edge, and it is
/// the resolved form of two things: a `zero_or_more` slot the application
/// bound nothing to, and a `zero_or_one` slot the deployment wrote vacant. A
/// running consumer's set changes only when the daemon delivers a new one;
/// producers disconnecting never shrink it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct BoundProducers(Vec<BoundMember>);

impl BoundProducers {
    pub fn as_slice(&self) -> &[BoundMember] {
        &self.0
    }

    pub fn iter(&self) -> std::slice::Iter<'_, BoundMember> {
        self.0.iter()
    }

    /// Every member's producer, in plan order.
    pub fn producers(&self) -> impl Iterator<Item = &ProducerRef> {
        self.0.iter().map(|member| &member.producer)
    }

    /// Whether `producer` is a member, whatever copy it belongs to.
    pub fn contains(&self, producer: &ProducerRef) -> bool {
        self.producers().any(|member| member == producer)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn first(&self) -> Option<&BoundMember> {
        self.0.first()
    }
}

/// A one-producer set bound outside any copy, for `cardinality: "one"` slots
/// and tests.
impl From<ProducerRef> for BoundProducers {
    fn from(producer: ProducerRef) -> Self {
        Self(vec![BoundMember::from(producer)])
    }
}

/// Ordered construction from an already-collected member list, rejecting a
/// producer named twice. The single construction gate: the deserializer
/// delegates here, and the launcher validator calls it when it materializes a
/// slot's set, so every boundary rejects the same sets with the same error.
impl TryFrom<Vec<BoundMember>> for BoundProducers {
    type Error = ParsingError;

    fn try_from(members: Vec<BoundMember>) -> std::result::Result<Self, Self::Error> {
        // The first duplicated producer in declaration order names the error.
        let producers: Vec<&ProducerRef> = members.iter().map(|member| &member.producer).collect();
        if let Some(duplicate) = first_duplicate(&producers) {
            return Err(ParsingError::DuplicateBoundProducer(duplicate.to_string()));
        }
        Ok(Self(members))
    }
}

/// Ordered construction of a set bound outside any copy, as a launcher file
/// or a `--link` flag binds it.
impl TryFrom<Vec<ProducerRef>> for BoundProducers {
    type Error = ParsingError;

    fn try_from(producers: Vec<ProducerRef>) -> std::result::Result<Self, Self::Error> {
        Self::try_from(
            producers
                .into_iter()
                .map(BoundMember::from)
                .collect::<Vec<_>>(),
        )
    }
}

impl<'a> IntoIterator for &'a BoundProducers {
    type Item = &'a BoundMember;
    type IntoIter = std::slice::Iter<'a, BoundMember>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

/// Deserializes through the construction gate, so a producer named twice
/// fails the parse naming the duplicated instance.
impl<'de> Deserialize<'de> for BoundProducers {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::de::Deserializer<'de>,
    {
        let members = Vec::<BoundMember>::deserialize(deserializer)?;
        Self::try_from(members).map_err(serde::de::Error::custom)
    }
}

/// The slot-binding map that travels boot configs, `node_info` responses,
/// and the daemon graph: consumer slot `link_id` → the ordered producer
/// set explicitly bound to that slot. The launcher validator materializes
/// one entry per declared `depends_on.{nodes,contracts}` slot at plan
/// time, sized per the slot's `cardinality`; an empty set is valid on a
/// `zero_or_more` slot and on a `zero_or_one` slot the deployment wrote
/// vacant. Every member is a full wire address; there is no wildcard, no
/// unbound state, and no discovery fallback.
pub type SlotBindings = BTreeMap<String, BoundProducers>;

/// One pair a participant pairing slot holds: the peer instance's wire
/// address, the `link_id` of the peer's own complementary slot, and the copy
/// the peer's instance belongs to (`None` for an instance run outside a
/// copy). A node holding several pairs from several copies groups them by
/// `copy`. The boot-config and node-info twin of the wire's `PeerMember`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PairedPeer {
    pub peer: ProducerRef,
    pub peer_link_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<Name>,
}

/// The pairs of every participant pairing slot (a `depends_on.pairings`
/// entry) of a node instance, keyed by slot `link_id`, each set in
/// establishment order. A scalar slot holds zero or one; a multi slot holds
/// what its cardinality admits. Kept apart from `slot_bindings`, which boots
/// with the plan's producer sets and is replaced whole over `binding_update`:
/// in boot configs every declared pairing slot is empty, and all pairs,
/// including those requested at `node run`, arrive over the `peer_update`
/// service after the instance commits to Running.
pub type PairingSlots = BTreeMap<String, Vec<PairedPeer>>;

/// The other end of the pair an observation is pinned to: the peer instance
/// the observed source publishes to, and the `link_id` of the peer's slot in
/// that pair. An observation the plan names by the peer's end carries one; an
/// observation named by the source alone observes every pair of the source's
/// slot and carries none.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct ObservedPeer {
    pub peer: ProducerRef,
    pub peer_link_id: String,
}

/// One member of one observer slot as the daemon stamped it at spawn time:
/// the observed pairing's identity plus that source's incarnation generation
/// and liveness at assembly. The boot-config twin of the wire's
/// `ObservedMemberState`: identical stamping, different transport, so the
/// node's first live `observation_update` normally repeats this state
/// byte-for-byte and replaces it without redeclaring any subscription.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ObservationSeedMember {
    pub source: ProducerRef,
    pub source_link_id: String,
    /// The pair this member is pinned to, by its other end; `None` observes
    /// every pair of the source's slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<ObservedPeer>,
    pub source_generation: u64,
    pub source_live: bool,
}

/// Boot-time member sets of every observer slot (a `depends_on.pairing_observers`
/// entry) of a node instance, keyed by slot `link_id`, each set in plan order.
///
/// Deliberately UNLIKE `pairing_slots` (which boots empty): observer
/// membership is launch-time configuration the same way `slot_bindings` is,
/// and the daemon delivers it to a running instance only after that instance
/// reaches Running, which a node's setup runs strictly before. Without the
/// seed, setup-time discovery reads every slot empty with nothing to
/// distinguish "not delivered yet" from "bound to nothing". The seed is the
/// slot's first delivery, at sequence zero; live `observation_update`
/// deliveries carry strictly larger sequences and replace it wholesale.
pub type ObservationSeeds = BTreeMap<String, Vec<ObservationSeedMember>>;

/// Represents a node instance at runtime. Used by `RuntimeConfig` to identify the running node and its configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeInstanceConfig {
    pub instance_id: Name,
    /// The copy this instance belongs to, as the launch composed it; `None`
    /// for an instance run outside a copy. Read by nodes that hold pairs
    /// from several copies and tell the copies apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<Name>,
    #[serde(default)]
    pub arguments: BTreeMap<String, AnyType>,
    #[serde(default)]
    pub framework: ResolvedFramework,
    /// The pre-resolved producer for every `link_id` declared in the
    /// consumer manifest's `depends_on.{nodes,contracts}`. Built by the
    /// validator from the launcher / CLI binding map, each target stamped
    /// with the launching daemon's `core_node`, so the spawned node does
    /// no re-resolution work and always holds a wire-complete producer
    /// address. Empty when the manifest has no `depends_on` entries.
    /// Read by the generated subscribe / poll / `send_goal` call sites via
    /// the runtime's per-slot bound-producer cache.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub slot_bindings: SlotBindings,
    /// Boot-time pairs of every pairing slot declared in
    /// `depends_on.pairings`, keyed by slot `link_id`. Every declared slot boots
    /// empty: pairs requested via `--link` / launcher `links:` are delivered
    /// live over the `peer_update` service after the instance commits to
    /// Running, so there is exactly one delivery mechanism. Empty when the
    /// manifest declares no pairings.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pairing_slots: PairingSlots,
    /// Boot-time member sets of the instance's observer slots, stamped by
    /// the daemon at spawn (see [`ObservationSeeds`]). Empty when the
    /// manifest declares no `pairing_observers`, and on a slot the plan
    /// left with nothing to observe.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub observation_seeds: ObservationSeeds,
    /// See [`NodeInstancePlan::daemon_scopes`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub daemon_scopes: DaemonScopes,
    /// The start of this process, which its writer slots name to the daemons
    /// of the devices they write to. Written only for an instance that has a
    /// writer slot.
    #[serde(default, skip_serializing_if = "ProcessId::is_uncounted")]
    pub process: ProcessId,
}

/// The scope of each daemon target an instance of the built-in MCP server
/// serves, keyed by target name, as the launcher gives it: a value the
/// server parses into the scope type of the target's daemon interface.
pub type DaemonScopes = BTreeMap<String, serde_json::Value>;

impl NodeInstanceConfig {
    /// Builds a config with everything except `instance_id` defaulted:
    /// empty arguments, default framework, empty slot bindings. Use with
    /// struct-update syntax to override a field:
    /// `NodeInstanceConfig { arguments, ..NodeInstanceConfig::new(id) }`.
    pub fn new(instance_id: Name) -> Self {
        Self {
            instance_id,
            copy: None,
            arguments: BTreeMap::new(),
            framework: ResolvedFramework::default(),
            slot_bindings: BTreeMap::new(),
            pairing_slots: BTreeMap::new(),
            observation_seeds: BTreeMap::new(),
            daemon_scopes: BTreeMap::new(),
            process: ProcessId::default(),
        }
    }
}

/// Everything a daemon needs to start one node instance, and nothing that
/// would let the requester dictate the node's runtime identity.
///
/// This is what travels on a `node_run` goal. It deliberately carries no
/// messaging endpoint, no `bound_core_node` or instance id of it, and no
/// resolved framework values: a daemon owns the runtime identity of every node it spawns, so
/// those are supplied by the daemon that does the spawning, on every path.
/// A federated launch makes the reason concrete (a coordinator-assembled
/// endpoint names the coordinator's own router, which no node on a peer can
/// reach), but the rule is not federation-specific and the type is what
/// keeps it checkable in one place.
///
/// Turn one into the config a node actually receives with
/// [`NodeInstancePlan::resolve`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeInstancePlan {
    pub instance_id: Name,
    /// The copy this instance belongs to, as the launch composed it; `None`
    /// for an instance run outside a copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<Name>,
    #[serde(default)]
    pub arguments: BTreeMap<String, AnyType>,
    /// The one clock this instance reads for its lifetime, and its role in
    /// that clock's domain. Resolved by whoever planned the change, a launch's
    /// coordinator or the CLI, because a domain's identity spans machines and
    /// the spawning daemon knows only its own. Wall time is the default.
    #[serde(default, skip_serializing_if = "ClockBinding::is_wall")]
    pub clock: ClockBinding,
    /// Resolved producers per consumer slot, each already stamped with the
    /// core node it lives on, so a producer on another daemon addresses
    /// identically to a local one.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub slot_bindings: SlotBindings,
    /// The scope of each daemon target the instance serves, as the launch
    /// composed it and checked it against the target's interface. Only an
    /// instance that serves a daemon target carries any, so the field is
    /// written only then, and a node built before the field existed still
    /// reads its configuration.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub daemon_scopes: DaemonScopes,
    /// The rates the launcher states for topics the instance emits. The
    /// spawning daemon checks each of these topics against its rate here,
    /// which takes the place of the rate the node, the contract or the
    /// pairing declares. The node does not read them.
    #[serde(default, skip_serializing_if = "TopicRateOverrides::is_empty")]
    pub topic_rates: TopicRateOverrides,
}

impl NodeInstancePlan {
    /// Builds a plan with everything except `instance_id` defaulted. Use
    /// with struct-update syntax to override a field.
    pub fn new(instance_id: Name) -> Self {
        Self {
            instance_id,
            copy: None,
            arguments: BTreeMap::new(),
            clock: ClockBinding::Wall,
            slot_bindings: BTreeMap::new(),
            daemon_scopes: BTreeMap::new(),
            topic_rates: TopicRateOverrides::default(),
        }
    }

    /// Turns this plan into the config a node receives. The single place a
    /// plan becomes a config, which every spawn path goes through.
    ///
    /// The clock travels whole: a domain's identity names the machine its
    /// publisher runs on, so it means the same thing on every daemon that
    /// reads it. A daemon still refuses a publisher plan for a domain hosted
    /// elsewhere, which it checks where it knows its own name.
    pub fn resolve(self) -> NodeInstanceConfig {
        NodeInstanceConfig {
            instance_id: self.instance_id,
            copy: self.copy,
            arguments: self.arguments,
            framework: ResolvedFramework { clock: self.clock },
            slot_bindings: self.slot_bindings,
            pairing_slots: BTreeMap::new(),
            // Stamped by the spawning daemon after resolution, as `process`
            // is: the seed carries daemon-held state (source generations and
            // liveness) that a plan, by design, does not know.
            observation_seeds: BTreeMap::new(),
            daemon_scopes: self.daemon_scopes,
            process: ProcessId::default(),
        }
    }
}

/// Framework knobs already resolved by the daemon. Distinct from
/// the launcher-file `FrameworkOverrides` (peppy `daemon-config`) so the type system enforces "resolution
/// happens once": the launcher form carries optional overrides; this form
/// carries concrete values the spawned node reads without further fallback.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedFramework {
    /// See [`NodeInstancePlan::clock`].
    #[serde(default, skip_serializing_if = "ClockBinding::is_wall")]
    pub clock: ClockBinding,
}

/// Node lifecycle settings the daemon resolves and ships to each spawned node.
/// `daemon_grace_secs` is the grace period the node's daemon-liveness watchdog
/// waits, after the daemon's heartbeat goes silent, before shutting itself
/// down: the uncatchable-death safety net. `shutdown_grace_secs` is the
/// cooperative-shutdown window: the daemon waits this long for a stopping node
/// to exit before SIGKILL, and the node runtime bounds its registered shutdown
/// hooks by the same window so cleanup can never hang a stop (or outlive a dead
/// daemon) indefinitely. Both come from `peppy_config.json5`.
/// `setup_timeout_secs` is the setup budget of the instance: how long the
/// daemon waits for its setup to end once it answers ready, which the daemon
/// resolves from the node's manifest.
///
/// `#[serde(default)]` fills any field a partial block omits from the
/// `Default` impl, so a partial block and an absent one agree.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct LifecycleRuntimeConfig {
    pub daemon_grace_secs: u64,
    pub shutdown_grace_secs: u64,
    /// Left out when it is the default setup budget, so the configuration of
    /// an instance with the default budget stays byte-identical, and a node
    /// built with a peppylib that does not know the field still reads it.
    #[serde(skip_serializing_if = "SetupTimeout::is_default")]
    pub setup_timeout_secs: SetupTimeout,
}

impl Default for LifecycleRuntimeConfig {
    fn default() -> Self {
        Self {
            daemon_grace_secs: crate::peppy_config::DEFAULT_DAEMON_GRACE_SECS,
            shutdown_grace_secs: crate::peppy_config::DEFAULT_SHUTDOWN_GRACE_SECS,
            setup_timeout_secs: SetupTimeout::DEFAULT,
        }
    }
}

impl LifecycleRuntimeConfig {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Messaging-session settings the daemon resolves once and ships to a node.
///
/// Nodes open a `peer` session that connects to a seed (the router) and then
/// forms direct peer-to-peer links with peers discovered via gossip, so data
/// stops relaying through the router. Discovery is gossip-only; there is no
/// multicast (it would bridge otherwise-independent peer groups on a shared
/// host, and a known seed already covers discovery).
///
/// The subscriber buffer sizes live here too. They are a subscriber-channel
/// concern rather than a discovery one, but co-locating them keeps a single
/// struct (and a single serialized block) travelling the daemon-to-node path,
/// since this is already the value threaded into the node's session at startup.
///
/// `#[serde(default)]` fills any field a partial block omits from the
/// `Default` impl, so a partial block and an absent one agree.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct DiscoveryConfig {
    /// Gossip seed endpoints (full Honez endpoints, e.g. `"tcp/127.0.0.1:7448"`).
    /// Empty means "derive the router endpoint from `messaging_host:messaging_port`".
    pub seed_peers: Vec<String>,
    /// Enable gossip so peers form direct links. Setting this to `false` forces
    /// all traffic through the router (a switch that needs no rebuild).
    pub gossip: bool,
    /// Subscriber channel buffer for the `Standard` QoS tier (in-flight messages).
    pub standard_buffer_size: usize,
    /// Subscriber channel buffer for the `HighThroughput` QoS tier (e.g. sensor data).
    pub high_throughput_buffer_size: usize,
    /// Workspace namespace stamped by the daemon so each spawned node opens
    /// its session under the same namespace as the daemon (routing context
    /// across the platform federation). `None` means "logged out" and resolves
    /// to the constant `local` namespace at session open. Typed: an invalid
    /// value fails runtime-config parsing instead of leaking toward a live
    /// session. Omitted from serialized configs when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace: Option<crate::internal::namespace::Namespace>,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            seed_peers: Vec::new(),
            gossip: true,
            standard_buffer_size: crate::peppy_config::DEFAULT_STANDARD_BUFFER_SIZE,
            high_throughput_buffer_size: crate::peppy_config::DEFAULT_HIGH_THROUGHPUT_BUFFER_SIZE,
            namespace: None,
        }
    }
}

impl DiscoveryConfig {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The configuration the peppy daemon generates for each node instance it
/// spawns, passed through the `PEPPY_RUNTIME_CONFIG` env var. The node runtime
/// deserializes it to learn how to communicate with the rest of the system.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfig {
    pub messaging_host: String,
    pub messaging_port: u16,
    pub node_name: Name,
    pub node_tag: Name,
    pub bound_core_node: Name,
    /// The per-boot instance id of the daemon process that spawned the node:
    /// the id its `daemon_heartbeat` beats and its presence token carry. A
    /// daemon draws a new one each time it starts, so the node's daemon
    /// watchdog tells its own daemon from a new daemon of the same core node.
    pub bound_core_node_instance_id: Name,
    pub node_instance: NodeInstanceConfig,
    /// Peer-discovery settings. Defaulted, and omitted from serialized configs
    /// when they hold the default, so a config without a `discovery` block
    /// parses.
    #[serde(default, skip_serializing_if = "DiscoveryConfig::is_default")]
    pub discovery: DiscoveryConfig,
    /// Node lifecycle settings (daemon-liveness and shutdown grace periods,
    /// and the setup budget). Defaulted, and omitted from serialized configs
    /// when they hold the default, so a config without a `lifecycle` block
    /// parses.
    #[serde(default, skip_serializing_if = "LifecycleRuntimeConfig::is_default")]
    pub lifecycle: LifecycleRuntimeConfig,
    /// The key file of the instance: the key that the instance signs its
    /// calls to a daemon with, which the daemon that spawned it wrote for this
    /// start of the instance. A daemon refuses an unsigned call, so a node
    /// with no key file runs standalone, with no daemon to call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<PathBuf>,
}

impl RuntimeConfig {
    pub fn new(
        messaging_host: &str,
        messaging_port: u16,
        node_instance: NodeInstanceConfig,
        node_name: impl Into<String>,
        node_tag: impl Into<String>,
        bound_core_node: impl Into<String>,
        bound_core_node_instance_id: impl Into<String>,
    ) -> Result<Self> {
        Ok(Self {
            messaging_host: messaging_host.to_owned(),
            messaging_port,
            node_instance,
            node_name: Name::new(node_name.into())?,
            node_tag: Name::new(node_tag.into())?,
            bound_core_node: Name::new(bound_core_node.into())?,
            bound_core_node_instance_id: Name::new(bound_core_node_instance_id.into())?,
            discovery: DiscoveryConfig::default(),
            lifecycle: LifecycleRuntimeConfig::default(),
            credential: None,
        })
    }

    /// This configuration, naming `credential` as the key file of the
    /// instance.
    #[must_use]
    pub fn with_credential(mut self, credential: PathBuf) -> Self {
        self.credential = Some(credential);
        self
    }

    /// This function is typically invoked by the `peppy` program
    /// to persist its launch configuration for `peppylib` or `peppygen` to pick it up.
    pub fn save_json5_launch_config(&self, to_path: impl AsRef<Path>) -> Result<PathBuf> {
        let path = to_path.as_ref();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let serialized = json5::to_string(self)
            .map_err(|err| crate::error::Error::Serialize(err.to_string()))?;
        fs::write(path, serialized)?;
        Ok(path.to_path_buf())
    }

    /// Fingerprints the config file at `peppy_config` the way the codegen
    /// writer does, so a node can compare the result with the fingerprint
    /// stored next to its generated code.
    pub fn generate_peppy_config_fingerprint(peppy_config: impl AsRef<Path>) -> Result<String> {
        let content = fs::read(peppy_config.as_ref())?;
        Ok(crate::fingerprint::fingerprint_for_bytes(&content))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use crate::internal::namespace::Namespace;
    use tempfile::TempDir;

    /// The tag a launch stamps on an instance of a copy: the copy's name and
    /// the id its fragment wrote.
    fn copy_tag(name: &str, instance_id: &str) -> CopyTag {
        CopyTag {
            name: Name::new(name).expect("a copy name"),
            instance_id: Name::new(instance_id).expect("an instance id"),
        }
    }

    #[test]
    fn name_validation() {
        // Capital letters, digits, `_` and `-` are allowed.
        for valid in ["robot", "camera_v1", "Robot", "node", "my_node-1", "Node"] {
            assert!(Name::new(valid).is_ok(), "{valid:?} should be accepted");
        }
        // Empty, a slash anywhere, and other special characters are refused.
        for invalid in ["", "/", "/robot", "node/", "robot$cam", "node@!"] {
            assert!(Name::new(invalid).is_err(), "{invalid:?} should be refused");
        }
    }

    #[test]
    fn name_error_message() {
        let err = Name::new("Invalid!").unwrap_err();
        if let ParsingError::InvalidName(_, msg) = err {
            assert_eq!(msg, ALLOWED_CONFIG_CHARS);
        } else {
            panic!("Expected InvalidName error");
        }
    }

    /// The `node_instance` block of the `camera_front` instance most tests
    /// configure.
    const CAMERA_FRONT_INSTANCE: &str = r#"{ instance_id: "camera_front" }"#;

    /// The JSON5 of a runtime config for a `camera:v1` node bound to
    /// `core_node`, with `node_instance` as given and `extra_fields` written
    /// after the required keys.
    fn runtime_config_json5(node_instance: &str, extra_fields: &str) -> String {
        format!(
            r#"{{
                messaging_host: "127.0.0.1",
                messaging_port: 7448,
                node_instance: {node_instance},
                node_name: "camera",
                node_tag: "v1",
                bound_core_node: "core_node",
                bound_core_node_instance_id: "core_node_boot",
                {extra_fields}
            }}"#
        )
    }

    fn runtime_config_from_json(instance_id: &str) -> Result<RuntimeConfig> {
        let node_instance = format!(r#"{{ instance_id: "{instance_id}" }}"#);
        json5::from_str(&runtime_config_json5(&node_instance, ""))
            .map_err(|err| Error::Parsing(err.into()))
    }

    /// A clock binding round-trips through serialize/deserialize, and a
    /// runtime config carrying no `framework` key reads as wall time.
    #[test]
    fn resolved_framework_round_trip_and_wall_default() {
        let simulated: RuntimeConfig = json5::from_str(&runtime_config_json5(
            r#"{
                instance_id: "camera_front",
                framework: { clock: { sim: {
                    domain: { name: "robot", core_node: "cn-sim", incarnation: 7 },
                    role: { consumer: {
                        publisher: { core_node: "cn-sim", instance_id: "sim_inst" }
                    } },
                } } }
            }"#,
            "",
        ))
        .unwrap();
        let clock = simulated.node_instance.framework.clock.clone();
        assert_eq!(clock.label(), "robot@cn-sim");
        assert_eq!(
            clock.publisher_ref(),
            Some(&ProducerRef::new("cn-sim", "sim_inst"))
        );

        let serialized = json5::to_string(&simulated).unwrap();
        let reparsed: RuntimeConfig = json5::from_str(&serialized).unwrap();
        assert_eq!(reparsed.node_instance.framework.clock, clock);

        let without_framework = runtime_config_from_json("camera_front").unwrap();
        assert!(without_framework.node_instance.framework.clock.is_wall());
    }

    fn domain(incarnation: u64) -> ClockDomainId {
        ClockDomainId::new(
            Name::new("robot").expect("valid name"),
            CoreNodeName::new("cn-sim").expect("valid core node name"),
            ClockIncarnation::try_from(incarnation).expect("non-zero"),
        )
    }

    fn plan(clock: ClockBinding) -> NodeInstancePlan {
        NodeInstancePlan {
            clock,
            ..NodeInstancePlan::new(Name::new("inst_1").expect("valid name"))
        }
    }

    /// The clock a change planned is the clock the node receives, in every
    /// role. A domain names the machine its publisher runs on, so the daemon
    /// that spawns the node supplies no part of it.
    #[test]
    fn resolve_carries_the_clock_whole() {
        let publisher = ClockBinding::publisher(domain(7));
        assert_eq!(plan(publisher.clone()).resolve().framework.clock, publisher);

        let consumer = ClockBinding::consumer(domain(7), ProducerRef::new("cn-sim", "sim_inst"));
        assert_eq!(plan(consumer.clone()).resolve().framework.clock, consumer);

        assert!(plan(ClockBinding::Wall).resolve().framework.clock.is_wall());
    }

    /// The scopes a launch gave an instance reach its configuration whole,
    /// and an instance with none writes no field, so a node built before
    /// the field existed still reads its configuration.
    #[test]
    fn daemon_scopes_travel_from_the_plan_to_the_config_and_only_when_present() {
        let scope = serde_json::json!({
            "max_copies": 4,
            "options": [{ "option": "so101_sim", "description": "A simulated SO-101" }],
        });
        let scoped = NodeInstancePlan {
            daemon_scopes: BTreeMap::from([("stack".to_owned(), scope.clone())]),
            ..plan(ClockBinding::Wall)
        };
        let encoded = json5::to_string(&scoped).unwrap();
        let decoded: NodeInstancePlan = json5::from_str(&encoded).unwrap();
        assert_eq!(decoded, scoped);

        let config = decoded.resolve();
        assert_eq!(config.daemon_scopes["stack"], scope);
        let encoded = json5::to_string(&config).unwrap();
        let decoded: NodeInstanceConfig = json5::from_str(&encoded).unwrap();
        assert_eq!(decoded.daemon_scopes["stack"], scope);

        let unscoped = plan(ClockBinding::Wall);
        let encoded = json5::to_string(&unscoped).unwrap();
        assert!(!encoded.contains("daemon_scopes"), "{encoded}");
        let encoded = json5::to_string(&unscoped.resolve()).unwrap();
        assert!(!encoded.contains("daemon_scopes"), "{encoded}");
        let decoded: NodeInstanceConfig = json5::from_str(&encoded).unwrap();
        assert!(decoded.daemon_scopes.is_empty());
    }

    /// The rates a launcher states stay with the daemon that spawns the
    /// instance: the plan carries them, and the configuration the node reads
    /// does not. A plan with none writes no field.
    #[test]
    fn topic_rates_travel_in_the_plan_and_not_in_the_config() {
        let rates: TopicRateOverrides = json5::from_str(
            r#"[{ name: "frames", rate_hz: 30 }, { link_id: "arm", name: "state", rate_hz: 100 }]"#,
        )
        .expect("the rates should parse");
        let rated = NodeInstancePlan {
            topic_rates: rates.clone(),
            ..plan(ClockBinding::Wall)
        };
        let encoded = json5::to_string(&rated).unwrap();
        let decoded: NodeInstancePlan = json5::from_str(&encoded).unwrap();
        assert_eq!(decoded.topic_rates, rates);

        let config = json5::to_string(&decoded.resolve()).unwrap();
        assert!(!config.contains("topic_rates"), "{config}");
        assert!(!config.contains("rate_hz"), "{config}");

        let unrated = json5::to_string(&plan(ClockBinding::Wall)).unwrap();
        assert!(!unrated.contains("topic_rates"), "{unrated}");
    }

    /// Wall time is the absence of a binding on the wire, so a plan and a
    /// config for an instance reading its own machine's clock carry no clock
    /// field at all.
    #[test]
    fn wall_is_omitted_from_serialized_plans_and_configs() {
        let wall = plan(ClockBinding::Wall);
        let serialized_plan = json5::to_string(&wall).unwrap();
        assert!(
            !serialized_plan.contains("clock"),
            "wall carries no field: {serialized_plan}"
        );

        let serialized_config = json5::to_string(&wall.resolve()).unwrap();
        assert!(
            !serialized_config.contains("clock"),
            "wall carries no field: {serialized_config}"
        );

        let simulated = json5::to_string(&plan(ClockBinding::publisher(domain(7)))).unwrap();
        assert!(
            simulated.contains("robot") && simulated.contains("cn-sim"),
            "a domain travels whole: {simulated}"
        );
    }

    /// A runtime config without a `lifecycle` block parses with the default
    /// grace periods, an explicit block round-trips, and a default lifecycle is
    /// omitted from the serialized form.
    #[test]
    fn lifecycle_config_default_and_round_trip() {
        let bare = runtime_config_from_json("camera_front").unwrap();
        assert_eq!(bare.lifecycle, LifecycleRuntimeConfig::default());
        assert_eq!(
            bare.lifecycle.daemon_grace_secs,
            crate::peppy_config::DEFAULT_DAEMON_GRACE_SECS
        );

        // Default lifecycle is skipped on serialize.
        let serialized = json5::to_string(&bare).unwrap();
        assert!(
            !serialized.contains("lifecycle"),
            "default lifecycle should not be serialized: {serialized}"
        );

        // A partial lifecycle block fills the missing field from its default
        // and an explicit block round-trips.
        let custom: RuntimeConfig = json5::from_str(&runtime_config_json5(
            CAMERA_FRONT_INSTANCE,
            "lifecycle: { daemon_grace_secs: 42 }",
        ))
        .unwrap();
        assert_eq!(custom.lifecycle.daemon_grace_secs, 42);
        assert_eq!(
            custom.lifecycle.shutdown_grace_secs,
            crate::peppy_config::DEFAULT_SHUTDOWN_GRACE_SECS
        );
        let reparsed: RuntimeConfig = json5::from_str(&json5::to_string(&custom).unwrap()).unwrap();
        assert_eq!(reparsed.lifecycle, custom.lifecycle);

        let custom_shutdown: RuntimeConfig = json5::from_str(&runtime_config_json5(
            CAMERA_FRONT_INSTANCE,
            "lifecycle: { shutdown_grace_secs: 7 }",
        ))
        .unwrap();
        assert_eq!(custom_shutdown.lifecycle.shutdown_grace_secs, 7);
        let reparsed: RuntimeConfig =
            json5::from_str(&json5::to_string(&custom_shutdown).unwrap()).unwrap();
        assert_eq!(reparsed.lifecycle, custom_shutdown.lifecycle);
    }

    /// A runtime config whose `lifecycle` block is `lifecycle`.
    fn runtime_config_with_lifecycle(
        lifecycle: &str,
    ) -> std::result::Result<RuntimeConfig, String> {
        json5::from_str(&runtime_config_json5(
            CAMERA_FRONT_INSTANCE,
            &format!("lifecycle: {lifecycle}"),
        ))
        .map_err(|error| error.to_string())
    }

    /// The setup budget the daemon writes round-trips, and the default setup
    /// budget is left out of the serialized form even when another lifecycle
    /// setting is written, so the configuration of an instance with the
    /// default budget stays byte-identical.
    #[test]
    fn the_setup_budget_round_trips_and_the_default_is_left_out() {
        let config = runtime_config_from_json("camera_front").unwrap();
        assert_eq!(config.lifecycle.setup_timeout_secs, SetupTimeout::DEFAULT);

        let other_grace = runtime_config_with_lifecycle("{ daemon_grace_secs: 42 }").unwrap();
        assert_eq!(
            other_grace.lifecycle.setup_timeout_secs,
            SetupTimeout::DEFAULT
        );
        let serialized = json5::to_string(&other_grace).unwrap();
        assert!(serialized.contains("daemon_grace_secs"), "{serialized}");
        assert!(!serialized.contains("setup_timeout_secs"), "{serialized}");

        let declared = runtime_config_with_lifecycle("{ setup_timeout_secs: 180 }").unwrap();
        assert_eq!(
            declared.lifecycle.setup_timeout_secs,
            SetupTimeout::from_secs(180).unwrap()
        );
        assert_eq!(
            declared.lifecycle.daemon_grace_secs,
            crate::peppy_config::DEFAULT_DAEMON_GRACE_SECS
        );
        let serialized = json5::to_string(&declared).unwrap();
        let written: serde_json::Value = json5::from_str(&serialized).unwrap();
        assert_eq!(written["lifecycle"]["setup_timeout_secs"], 180);
        let reparsed: RuntimeConfig = json5::from_str(&serialized).unwrap();
        assert_eq!(reparsed.lifecycle, declared.lifecycle);
    }

    #[test]
    fn a_setup_budget_outside_the_range_does_not_parse() {
        for written in ["0", "541", "\"15\""] {
            let error =
                runtime_config_with_lifecycle(&format!("{{ setup_timeout_secs: {written} }}"))
                    .expect_err("out of range");
            assert!(
                error.contains("a setup budget is a whole number of seconds from 1 to 540"),
                "{written}: {error}"
            );
        }
    }

    /// A runtime config without a `discovery` block parses with the gossip-on
    /// default, an explicit block round-trips, and a default discovery is
    /// omitted from the serialized form.
    #[test]
    fn discovery_config_default_and_round_trip() {
        let bare = runtime_config_from_json("camera_front").unwrap();
        assert_eq!(bare.discovery, DiscoveryConfig::default());
        assert!(bare.discovery.gossip);
        assert!(bare.discovery.seed_peers.is_empty());
        // A config without the buffer fields gets the built-in defaults.
        assert_eq!(bare.discovery.standard_buffer_size, 128);
        assert_eq!(bare.discovery.high_throughput_buffer_size, 1024);

        // Default discovery is skipped on serialize.
        let serialized = json5::to_string(&bare).unwrap();
        assert!(
            !serialized.contains("discovery"),
            "default discovery should not be serialized: {serialized}"
        );

        // A discovery block that omits the buffer keys still parses (defaults).
        let no_buffers: RuntimeConfig = json5::from_str(&runtime_config_json5(
            CAMERA_FRONT_INSTANCE,
            r#"discovery: { seed_peers: ["tcp/10.0.0.2:7448"], gossip: false }"#,
        ))
        .unwrap();
        assert_eq!(
            no_buffers.discovery.seed_peers,
            vec!["tcp/10.0.0.2:7448".to_string()]
        );
        assert!(!no_buffers.discovery.gossip);
        assert_eq!(no_buffers.discovery.standard_buffer_size, 128);
        assert_eq!(no_buffers.discovery.high_throughput_buffer_size, 1024);

        // Explicit buffer sizes round-trip.
        let custom: RuntimeConfig = json5::from_str(&runtime_config_json5(
            CAMERA_FRONT_INSTANCE,
            r#"discovery: {
                seed_peers: ["tcp/10.0.0.2:7448"],
                gossip: false,
                standard_buffer_size: 64,
                high_throughput_buffer_size: 4096
            }"#,
        ))
        .unwrap();
        assert_eq!(custom.discovery.standard_buffer_size, 64);
        assert_eq!(custom.discovery.high_throughput_buffer_size, 4096);

        let reparsed: RuntimeConfig = json5::from_str(&json5::to_string(&custom).unwrap()).unwrap();
        assert_eq!(reparsed.discovery, custom.discovery);

        // A default discovery has no namespace and omits it on serialize.
        assert!(DiscoveryConfig::default().namespace.is_none());
        assert!(
            !serialized.contains("namespace"),
            "absent namespace should not be serialized: {serialized}"
        );

        // An explicit namespace round-trips and is emitted on serialize.
        let with_namespace: RuntimeConfig = json5::from_str(&runtime_config_json5(
            CAMERA_FRONT_INSTANCE,
            r#"discovery: { namespace: "550e8400-e29b-41d4-a716-446655440000" }"#,
        ))
        .unwrap();
        assert_eq!(
            with_namespace
                .discovery
                .namespace
                .as_ref()
                .map(Namespace::as_str),
            Some("550e8400-e29b-41d4-a716-446655440000")
        );
        let namespace_serialized = json5::to_string(&with_namespace).unwrap();
        assert!(
            namespace_serialized.contains("namespace"),
            "an explicit namespace should be serialized: {namespace_serialized}"
        );
        let reparsed: RuntimeConfig = json5::from_str(&namespace_serialized).unwrap();
        assert_eq!(reparsed.discovery, with_namespace.discovery);
    }

    /// Every field a partial `discovery` or `lifecycle` block omits takes the
    /// value of the struct's `Default`, so a partial block and an absent one
    /// agree; an unknown key is still refused.
    #[test]
    fn partial_blocks_fill_every_omitted_field_from_default() {
        let empty: DiscoveryConfig = json5::from_str("{}").unwrap();
        assert_eq!(empty, DiscoveryConfig::default());
        let namespace_only: DiscoveryConfig =
            json5::from_str(r#"{ namespace: "550e8400-e29b-41d4-a716-446655440000" }"#).unwrap();
        assert_eq!(
            DiscoveryConfig {
                namespace: None,
                ..namespace_only
            },
            DiscoveryConfig::default()
        );
        json5::from_str::<DiscoveryConfig>("{ multicast: true }").unwrap_err();

        let empty: LifecycleRuntimeConfig = json5::from_str("{}").unwrap();
        assert_eq!(empty, LifecycleRuntimeConfig::default());
        assert_eq!(
            empty,
            LifecycleRuntimeConfig {
                daemon_grace_secs: crate::peppy_config::DEFAULT_DAEMON_GRACE_SECS,
                shutdown_grace_secs: crate::peppy_config::DEFAULT_SHUTDOWN_GRACE_SECS,
                setup_timeout_secs: SetupTimeout::DEFAULT,
            }
        );
        json5::from_str::<LifecycleRuntimeConfig>("{ grace: 1 }").unwrap_err();
    }

    #[test]
    fn runtime_config_rejects_an_invalid_namespace() {
        assert!(
            json5::from_str::<RuntimeConfig>(&runtime_config_json5(
                CAMERA_FRONT_INSTANCE,
                r#"discovery: { namespace: "**" }"#,
            ))
            .is_err(),
            "an invalid namespace must fail runtime-config parsing"
        );
    }

    /// The node's daemon watchdog needs the instance id of the daemon that
    /// spawned it: a runtime config without one, or with one that is not a
    /// name, does not parse.
    #[test]
    fn runtime_config_requires_the_instance_id_of_its_core_node() {
        let without_instance_id = runtime_config_json5(CAMERA_FRONT_INSTANCE, "")
            .replace(r#"bound_core_node_instance_id: "core_node_boot","#, "");
        assert!(
            json5::from_str::<RuntimeConfig>(&without_instance_id).is_err(),
            "a runtime config must name the instance id of its core node"
        );
        let invalid_instance_id = runtime_config_json5(CAMERA_FRONT_INSTANCE, "")
            .replace(r#""core_node_boot""#, r#""not a name""#);
        assert!(
            json5::from_str::<RuntimeConfig>(&invalid_instance_id).is_err(),
            "the instance id of the core node must be a name"
        );
    }

    #[test]
    fn writes_launch_config_and_creates_parent_dir() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nested").join("peppy_launcher.json5");

        let config = runtime_config_from_json("camera_front").expect("runtime config should parse");
        let returned = config
            .save_json5_launch_config(&path)
            .expect("runtime config should write");

        let written = fs::read_to_string(&path).expect("launch config should be written to disk");
        let parsed: RuntimeConfig = json5::from_str(&written).expect("launch config should parse");

        assert_eq!(returned, path);
        assert_eq!(parsed.node_name, "camera");
        assert_eq!(parsed.node_instance.instance_id, "camera_front");
        assert_eq!(parsed.bound_core_node, "core_node");
        assert_eq!(parsed.bound_core_node_instance_id, "core_node_boot");
        assert_eq!(
            parsed.node_instance.instance_id,
            config.node_instance.instance_id
        );
        assert!(parsed.node_instance.arguments.is_empty());
    }

    /// Pin the wire contract of `slot_bindings`: each slot maps its
    /// `link_id` to the ORDERED ARRAY of members bound to it, each a full
    /// `(core_node, instance_id)` producer address plus the member's copy
    /// when it has one: a one-element array for a `cardinality: "one"` slot,
    /// an empty array for an unbound `zero_or_more` slot and for a
    /// `zero_or_one` slot the deployment wrote vacant. A shape change here is
    /// a `graph_json` / launch-config wire break, so assert the exact JSON and
    /// that it round-trips with member order preserved.
    #[test]
    fn slot_bindings_serde_contract() {
        use serde_json::json;

        let bindings: SlotBindings = [
            (
                "main".to_string(),
                BoundProducers::from(ProducerRef::new("core_a", "p1")),
            ),
            (
                "camera".to_string(),
                BoundProducers::try_from(vec![
                    BoundMember::from(ProducerRef::new("core_a", "front_camera")),
                    BoundMember {
                        producer: ProducerRef::new("core_b", "bravo_camera"),
                        copy: Some(copy_tag("bravo", "camera")),
                    },
                ])
                .expect("distinct producers"),
            ),
            ("spare".to_string(), BoundProducers::default()),
        ]
        .into_iter()
        .collect();

        let expected = json!({
            "camera": [
                { "producer": { "core_node": "core_a", "instance_id": "front_camera" } },
                { "producer": { "core_node": "core_b", "instance_id": "bravo_camera" },
                  "copy": { "name": "bravo", "instance_id": "camera" } }
            ],
            "main": [ { "producer": { "core_node": "core_a", "instance_id": "p1" } } ],
            "spare": []
        });

        let encoded = serde_json::to_value(&bindings).expect("serialize slot_bindings");
        assert_eq!(encoded, expected, "slot_bindings JSON shape changed");
        let decoded: SlotBindings =
            serde_json::from_value(expected).expect("deserialize slot_bindings");
        assert_eq!(decoded, bindings, "slot_bindings did not round-trip");
        assert_eq!(
            decoded
                .get("camera")
                .expect("camera slot")
                .iter()
                .map(|member| (member.producer.instance_id.as_str(), member.copy.clone()))
                .collect::<Vec<_>>(),
            [
                ("front_camera", None),
                ("bravo_camera", Some(copy_tag("bravo", "camera")))
            ],
            "member order and each member's copy must survive the round-trip"
        );
    }

    /// Malformed members and duplicate producers are hard parse errors:
    /// half-addresses, unknown fields on a member or its producer, non-object
    /// members, a bare producer address in place of a member, and a producer
    /// appearing twice within one slot's set, whatever copies name it.
    #[test]
    fn slot_bindings_reject_malformed_members_and_duplicates() {
        use serde_json::json;

        let rejected = [
            // Half an address.
            json!([{ "producer": { "instance_id": "p1" } }]),
            json!([{ "producer": { "core_node": "core_a" } }]),
            // Unknown extra field on a member and on its producer.
            json!([{ "producer": { "core_node": "core_a", "instance_id": "p1" }, "extra": 1 }]),
            json!([{ "producer": { "core_node": "core_a", "instance_id": "p1", "extra": 1 } }]),
            // A bare address is not a member.
            json!([{ "core_node": "core_a", "instance_id": "p1" }]),
            // A bare string is not a member.
            json!(["p1"]),
            // A single member in place of the array.
            json!({ "producer": { "core_node": "core_a", "instance_id": "p1" } }),
            // Duplicate producer within one slot, under two copies.
            json!([
                { "producer": { "core_node": "core_a", "instance_id": "p1" },
                  "copy": { "name": "alpha", "instance_id": "p1" } },
                { "producer": { "core_node": "core_a", "instance_id": "p1" },
                  "copy": { "name": "bravo", "instance_id": "p1" } }
            ]),
            // Half a copy tag: the copy's name without the id inside it.
            json!([
                { "producer": { "core_node": "core_a", "instance_id": "alpha_p1" },
                  "copy": { "name": "alpha" } }
            ]),
        ];
        for payload in rejected {
            let result: std::result::Result<BoundProducers, _> =
                serde_json::from_value(payload.clone());
            assert!(
                result.is_err(),
                "payload must fail to parse as a slot's bound set, but parsed: {payload}"
            );
            let map_payload = json!({ "slot": payload });
            let map_result: std::result::Result<SlotBindings, _> =
                serde_json::from_value(map_payload.clone());
            assert!(
                map_result.is_err(),
                "payload must fail to parse inside slot_bindings, but parsed: {map_payload}"
            );
        }

        // The duplicate error names the duplicated producer.
        let dup = json!([
            { "producer": { "core_node": "core_a", "instance_id": "front_camera" } },
            { "producer": { "core_node": "core_a", "instance_id": "front_camera" } }
        ]);
        let msg = serde_json::from_value::<BoundProducers>(dup)
            .expect_err("duplicate must be rejected")
            .to_string();
        assert!(
            msg.contains("front_camera@core_a"),
            "duplicate error must name the producer: {msg}"
        );

        // Same-instance producers on different core nodes are distinct, not
        // duplicates.
        let cross_core = json!([
            { "producer": { "core_node": "core_a", "instance_id": "cam" } },
            { "producer": { "core_node": "core_b", "instance_id": "cam" } }
        ]);
        let parsed: BoundProducers =
            serde_json::from_value(cross_core).expect("distinct core nodes must parse");
        assert_eq!(parsed.len(), 2);
    }

    /// `BoundProducers::try_from` mirrors the deserializer: declaration
    /// order is preserved and a producer named twice is rejected, under one
    /// copy or two.
    #[test]
    fn bound_producers_try_from_preserves_order_and_rejects_duplicates() {
        let ordered = BoundProducers::try_from(vec![
            ProducerRef::new("core_a", "rear_camera"),
            ProducerRef::new("core_a", "front_camera"),
        ])
        .expect("distinct producers");
        assert_eq!(
            ordered
                .producers()
                .map(|producer| producer.instance_id.as_str())
                .collect::<Vec<_>>(),
            ["rear_camera", "front_camera"],
            "declaration order must be preserved, not sorted"
        );
        assert_eq!(
            ordered
                .first()
                .map(|member| member.producer.instance_id.as_str()),
            Some("rear_camera")
        );
        assert!(ordered.contains(&ProducerRef::new("core_a", "front_camera")));
        assert!(!ordered.contains(&ProducerRef::new("core_b", "front_camera")));

        let in_copy = |copy: &str| BoundMember {
            producer: ProducerRef::new("core_a", "cam"),
            copy: Some(copy_tag(copy, "cam")),
        };
        for members in [
            vec![
                BoundMember::from(ProducerRef::new("core_a", "cam")),
                BoundMember::from(ProducerRef::new("core_a", "cam")),
            ],
            vec![in_copy("alpha"), in_copy("bravo")],
        ] {
            let err =
                BoundProducers::try_from(members).expect_err("a repeated producer is rejected");
            let ParsingError::DuplicateBoundProducer(repeated) = err else {
                panic!("expected DuplicateBoundProducer, got {err:?}");
            };
            assert_eq!(repeated, "cam@core_a");
        }
    }

    /// Pin the wire contract of `BoundMember`: the member's full
    /// `(core_node, instance_id)` producer address under `producer`, and its
    /// copy only when it has one. This shape travels boot configs, node info
    /// and `stack list` output, the same way `PairedPeer` does below.
    #[test]
    fn bound_member_serde_contract() {
        use serde_json::json;

        let cases = [
            (
                BoundMember::from(ProducerRef::new("core_a", "arm_1")),
                json!({ "producer": { "core_node": "core_a", "instance_id": "arm_1" } }),
            ),
            (
                BoundMember {
                    producer: ProducerRef::new("core_a", "bravo_arm_inst"),
                    copy: Some(copy_tag("bravo", "arm_inst")),
                },
                json!({
                    "producer": { "core_node": "core_a", "instance_id": "bravo_arm_inst" },
                    "copy": { "name": "bravo", "instance_id": "arm_inst" }
                }),
            ),
        ];
        for (value, expected) in cases {
            let encoded = serde_json::to_value(&value).expect("serialize BoundMember");
            assert_eq!(encoded, expected, "BoundMember JSON shape changed");
            let decoded: BoundMember =
                serde_json::from_value(expected).expect("deserialize BoundMember");
            assert_eq!(decoded, value, "BoundMember did not round-trip");
        }
    }

    /// Pin the wire contract of `PairedPeer` (contrast with the plain-array
    /// `slot_bindings` shape pinned above): full `(core_node, instance_id)`
    /// peer address, the peer's slot `link_id`, and the peer's copy only when
    /// it has one. This shape travels boot configs and `stack list` output.
    #[test]
    fn paired_peer_serde_contract() {
        use serde_json::json;

        let cases = [
            (
                PairedPeer {
                    peer: ProducerRef::new("core_a", "arm_1"),
                    peer_link_id: "controller".to_string(),
                    copy: None,
                },
                json!({
                    "peer": { "core_node": "core_a", "instance_id": "arm_1" },
                    "peer_link_id": "controller"
                }),
            ),
            (
                PairedPeer {
                    peer: ProducerRef::new("core_a", "bravo_backbone_inst"),
                    peer_link_id: "left_arm_link".to_string(),
                    copy: Some(Name::new("bravo").unwrap()),
                },
                json!({
                    "peer": { "core_node": "core_a", "instance_id": "bravo_backbone_inst" },
                    "peer_link_id": "left_arm_link",
                    "copy": "bravo"
                }),
            ),
        ];
        for (value, expected) in cases {
            let encoded = serde_json::to_value(&value).expect("serialize PairedPeer");
            assert_eq!(encoded, expected, "PairedPeer JSON shape changed");
            let decoded: PairedPeer =
                serde_json::from_value(expected).expect("deserialize PairedPeer");
            assert_eq!(decoded, value, "PairedPeer did not round-trip");
        }
    }

    /// A runtime config that names no `pairing_slots` parses with an empty
    /// map, and an empty map is omitted on serialize so such configs stay
    /// byte-identical. A slot's value is its pairs in order: none, one, or
    /// several.
    #[test]
    fn pairing_slots_default_and_round_trip() {
        let bare = runtime_config_from_json("camera_front").unwrap();
        assert!(bare.node_instance.pairing_slots.is_empty());
        let serialized = json5::to_string(&bare).unwrap();
        assert!(
            !serialized.contains("pairing_slots"),
            "empty pairing_slots should not be serialized: {serialized}"
        );

        let with_slots: RuntimeConfig = json5::from_str(
            r#"{
                messaging_host: "127.0.0.1",
                messaging_port: 7448,
                node_instance: {
                    instance_id: "engine_1",
                    copy: "sim",
                    pairing_slots: {
                        arm: [],
                        left_arm: [
                            { peer: { core_node: "core_a", instance_id: "alpha_backbone_inst" }, peer_link_id: "left_arm_link", copy: "alpha" },
                            { peer: { core_node: "core_b", instance_id: "bravo_backbone_inst" }, peer_link_id: "left_arm_link", copy: "bravo" }
                        ]
                    }
                },
                node_name: "sim_engine",
                node_tag: "v1",
                bound_core_node: "core_node",
                bound_core_node_instance_id: "core_node_boot"
            }"#,
        )
        .unwrap();
        assert_eq!(
            with_slots.node_instance.copy,
            Some(Name::new("sim").unwrap())
        );
        assert_eq!(
            with_slots.node_instance.pairing_slots.get("arm"),
            Some(&Vec::new())
        );
        let left_arm = &with_slots.node_instance.pairing_slots["left_arm"];
        assert_eq!(
            left_arm
                .iter()
                .map(|pair| pair.peer.instance_id.as_str())
                .collect::<Vec<_>>(),
            ["alpha_backbone_inst", "bravo_backbone_inst"],
            "pairs keep their order"
        );
        assert_eq!(left_arm[1].copy, Some(Name::new("bravo").unwrap()));
        let reparsed: RuntimeConfig =
            json5::from_str(&json5::to_string(&with_slots).unwrap()).unwrap();
        assert_eq!(
            reparsed.node_instance.pairing_slots,
            with_slots.node_instance.pairing_slots
        );
        assert_eq!(reparsed.node_instance.copy, with_slots.node_instance.copy);
    }

    #[test]
    fn rejects_invalid_instance_id() {
        let err = runtime_config_from_json("bad id!").unwrap_err();
        assert!(
            matches!(&err, Error::Parsing(ParsingError::CannotParseConfig(msg)) if msg.contains("Invalid name"))
                || matches!(err, Error::Parsing(ParsingError::InvalidName(_, _))),
            "expected parsing error about invalid name, got: {err}"
        );
    }

    /// A node compares this fingerprint with the one the codegen writer
    /// stored, so both must be the lowercase SHA-256 hex of the file bytes.
    #[test]
    fn the_peppy_config_fingerprint_is_the_one_the_codegen_writer_stores() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("peppy.json5");
        fs::write(&path, b"abc").unwrap();

        let fingerprint = RuntimeConfig::generate_peppy_config_fingerprint(&path).unwrap();
        assert_eq!(
            fingerprint,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        crate::fingerprint::generate_node_config_fingerprint(&path, "peppygen").unwrap();
        assert_eq!(
            fingerprint,
            crate::fingerprint::read_codegen_fingerprint(&path, "peppygen").unwrap()
        );
    }

    /// The id a launch runs a copy's instance under joins the copy's name
    /// and the id the copy's fragment wrote, which the member carries beside
    /// it.
    #[test]
    fn a_copys_instance_runs_under_its_name_joined_to_the_written_id() {
        let alpha = Name::new("alpha").expect("a name");
        let minted = instance_id_in_copy(&alpha, "wrist_left");
        assert_eq!(minted.as_str(), "alpha_wrist_left");
        let member = BoundMember {
            producer: ProducerRef::new("cn", minted.as_str()),
            copy: Some(copy_tag("alpha", "wrist_left")),
        };
        assert_eq!(
            member.copy.map(|copy| copy.instance_id),
            Some(Name::new("wrist_left").unwrap())
        );
        assert_eq!(
            BoundMember::from(ProducerRef::new("cn", "wrist_left")).copy,
            None,
            "an instance outside every copy carries no tag"
        );
    }
}
