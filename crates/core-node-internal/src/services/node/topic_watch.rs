//! What the daemon knows of the topics of the instances it runs: the topics
//! each instance publishes and reads, the rate declared for each one, and how
//! the rate it measures compares with it.
//!
//! The daemon reads what each node measured of its topics on a fixed cadence
//! (see `topic_monitor`). From the counts of two answers and the time between
//! them, as the node gives it, it has the rate of each topic over a window:
//! [`rate_window`]. A topic with a declared rate is flagged when its measured
//! rate falls below [`FLAG_BELOW`] of the declared one, and the flag is
//! cleared when the measured rate is back at [`CLEAR_AT`] of it. A topic is
//! not judged before the daemon measured it for one full window, which is
//! also the grace an instance gets after it starts.
//!
//! This module is the part that decides, with no clock and no messaging of
//! its own: its input is the answers of the nodes.

use config::AnyType;
use config::node::{EmittedTopic, Manifest, NodeConfig, WriteAccess};
use config::rate::{MeasuredHz, RateHz, TopicRateOverrides};
use config::runtime::{BoundProducers, EndpointRef, Name, ProducerRef, SlotBindings};
use core_node_api::encoding::{
    ClockOffset, DeliveryLatency, InstanceClockResponse, LatencyStats, NodeSubscriptionStats,
    NodeTopicStatsResponse, PublishedTopic, RateCheck, TopicName, TopicOwnerKind, TopicSource,
    TopicSubscription,
};
use core_node_api::{FlaggedTopic, SerializedPairingSlot};
use daemon_config::repository::{PinKind, PinnedDocument};
use latency_report::stats::summarize;
use parking_lot::Mutex;
use peppy_codec::contract::{Interfaces, PeppyContractParser};
use pmi::{SenderTarget, TopicPublishKey, TopicWireSender, WirePeer};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The shortest window the rate of a topic is measured over.
pub(crate) const MIN_RATE_WINDOW: Duration = Duration::from_secs(5);
/// How many periods of its declared rate the window of a topic holds at the
/// least, so a slow topic is judged on several messages.
const WINDOW_PERIODS: u32 = 5;
/// A topic is flagged when its measured rate is below this part of its
/// declared rate.
pub(crate) const FLAG_BELOW: f64 = 0.75;
/// A flagged topic is cleared when its measured rate is at this part of its
/// declared rate or above. The gap from [`FLAG_BELOW`] keeps a rate that
/// moves around one bound from flagging and clearing again and again.
pub(crate) const CLEAR_AT: f64 = 0.85;
/// A delivery time above this is not a delivery time: the clocks that stamped
/// its two ends disagree.
const IMPLAUSIBLE_DELIVERY_NS: i128 = 5_000_000_000;
/// How long a measured offset between two clocks is used: the offset to the
/// clock of a peer daemon, and the offset to the clock of the VM of the
/// containers, which the answers of each node in it measure.
pub(crate) const CLOCK_OFFSET_LIFETIME: Duration = Duration::from_secs(30);
/// How many clock exchanges with one node the daemon keeps at the most, so
/// a monitor that asks more often than once a second keeps no more of them.
const KEPT_CLOCK_EXCHANGES: usize = 64;

/// The window the rate of a topic is measured over: [`MIN_RATE_WINDOW`], or
/// [`WINDOW_PERIODS`] periods of the declared rate when that is longer.
pub(crate) fn rate_window(declared: Option<RateHz>) -> Duration {
    let Some(declared) = declared else {
        return MIN_RATE_WINDOW;
    };
    MIN_RATE_WINDOW.max(declared.period() * WINDOW_PERIODS)
}

/// A topic of the stack, as a person names it and as the wire addresses it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StackTopic {
    name: TopicName,
    target: SenderTarget,
}

impl StackTopic {
    /// The topic `topic` of the node, the contract or the pairing
    /// `owner_name:owner_tag`. `None` for a name the wire does not take,
    /// which no document that parsed holds.
    fn new(
        owner_kind: TopicOwnerKind,
        owner_name: &str,
        owner_tag: &str,
        topic: &str,
    ) -> Option<Self> {
        let target = match owner_kind {
            TopicOwnerKind::Node => SenderTarget::node(owner_name, owner_tag),
            TopicOwnerKind::Contract => SenderTarget::contract(owner_name, owner_tag),
            TopicOwnerKind::Pairing => SenderTarget::pairing(owner_name, owner_tag),
        }
        .ok()?;
        Some(Self {
            name: TopicName {
                owner_kind,
                owner_name: owner_name.to_owned(),
                owner_tag: owner_tag.to_owned(),
                topic: topic.to_owned(),
            },
            target,
        })
    }

    /// Whether a message published on `key` is a message of this topic.
    fn is_published_on(&self, key: &TopicPublishKey) -> bool {
        key.target == self.target && key.topic == self.name.topic
    }
}

/// One topic an instance emits.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EmittedStackTopic {
    topic: StackTopic,
    recipients: Recipients,
    declared: Option<RateHz>,
}

/// Whom an instance publishes one topic to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Recipients {
    /// Each subscriber of a topic of a node.
    Subscribers,
    /// Each subscriber of a topic of a contract, at the one endpoint of the
    /// implementation slot of the topic.
    ReadersAt(EndpointRef),
    /// Each subscriber of a topic of a contract, at each endpoint that
    /// something is linked to of this implementation slot, which offers
    /// several. An endpoint that nothing is linked to need not publish.
    ReadersAtEach(Name),
    /// Each peer that the pairing slot of this `link_id` holds.
    PeersOf(String),
    /// Each device that the writer slot of this `link_id` is bound to.
    DevicesOf(String),
}

/// What the slots of an instance hold at one moment, which decides the keys it
/// publishes on.
#[derive(Debug, Clone, Default)]
pub(crate) struct SlotLinks {
    pub(crate) pairing_slots: BTreeMap<String, SerializedPairingSlot>,
    pub(crate) slot_bindings: SlotBindings,
    /// The named endpoints of the instance that something is linked to.
    pub(crate) linked_members: Vec<EndpointRef>,
}

/// One key an instance publishes a topic on.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PublishKey {
    keyexpr: String,
    /// The endpoint that publishes, when the key is one of a contract that the
    /// instance implements.
    endpoint: Option<EndpointRef>,
    /// The one instance the key is for, when there is one.
    to_peer: Option<ProducerRef>,
}

impl EmittedStackTopic {
    /// The keys `producer` publishes this topic on: one for every subscriber at
    /// each endpoint that offers the topic, or one for each instance its slot
    /// holds. A slot that holds none publishes nothing, so it has no key.
    fn publish_keys(&self, producer: &ProducerRef, links: &SlotLinks) -> Vec<PublishKey> {
        match &self.recipients {
            Recipients::Subscribers => self
                .key_for_subscribers(producer, None)
                .into_iter()
                .collect(),
            Recipients::ReadersAt(endpoint) => self
                .key_for_subscribers(producer, Some(endpoint))
                .into_iter()
                .collect(),
            Recipients::ReadersAtEach(slot) => links
                .linked_members
                .iter()
                .filter(|endpoint| endpoint.slot() == slot)
                .filter_map(|endpoint| self.key_for_subscribers(producer, Some(endpoint)))
                .collect(),
            Recipients::PeersOf(link_id) => links
                .pairing_slots
                .get(link_id)
                .map_or_default(|slot| self.keys_for_peers(producer, link_id, slot)),
            Recipients::DevicesOf(link_id) => links
                .slot_bindings
                .get(link_id)
                .into_iter()
                .flat_map(BoundProducers::producers)
                .filter_map(|device| self.key_for_device(producer, device))
                .collect(),
        }
    }

    fn key_for_subscribers(
        &self,
        producer: &ProducerRef,
        endpoint: Option<&EndpointRef>,
    ) -> Option<PublishKey> {
        let link_id = endpoint.map(EndpointRef::to_wire_segment);
        let sender = TopicWireSender::new(
            &producer.core_node,
            &producer.instance_id,
            self.topic.target.clone(),
            link_id.as_deref(),
            &self.topic.name.topic,
        )
        .ok()?;
        Some(PublishKey {
            keyexpr: sender.publish_keyexpr(),
            endpoint: endpoint.cloned(),
            to_peer: None,
        })
    }

    fn key_for_device(&self, producer: &ProducerRef, device: &ProducerRef) -> Option<PublishKey> {
        let sender = TopicWireSender::to_device(
            &producer.core_node,
            &producer.instance_id,
            self.topic.target.clone(),
            &self.topic.name.topic,
            device,
        )
        .ok()?;
        Some(PublishKey {
            keyexpr: sender.publish_keyexpr(),
            endpoint: None,
            to_peer: Some(device.clone()),
        })
    }

    fn keys_for_peers(
        &self,
        producer: &ProducerRef,
        link_id: &str,
        slot: &SerializedPairingSlot,
    ) -> Vec<PublishKey> {
        slot.peers
            .iter()
            .filter_map(|peer| {
                let to_peer = WirePeer::new(
                    &peer.peer.core_node,
                    &peer.peer.instance_id,
                    &peer.peer_link_id,
                )
                .ok()?;
                let sender = TopicWireSender::to_peer(
                    &producer.core_node,
                    &producer.instance_id,
                    self.topic.target.clone(),
                    link_id,
                    &self.topic.name.topic,
                    to_peer,
                )
                .ok()?;
                Some(PublishKey {
                    keyexpr: sender.publish_keyexpr(),
                    endpoint: None,
                    to_peer: Some(peer.peer.clone()),
                })
            })
            .collect()
    }
}

/// The rate each contract and each pairing document of a node declares for
/// its topics.
#[derive(Debug, Default)]
pub(crate) struct DocumentRates(HashMap<TopicName, RateHz>);

impl DocumentRates {
    /// Reads the rates of `documents`, the documents the code of a node was
    /// generated from. A document that does not parse gives no rate: the node
    /// was added from these bytes, so they parsed then.
    pub(crate) fn read(documents: &[PinnedDocument]) -> Self {
        let mut rates = Self::default();
        for document in documents {
            rates.add(
                document.pin.kind,
                document.pin.name.as_str(),
                document.pin.tag.as_str(),
                &document.content,
            );
        }
        rates
    }

    /// Adds the rates of the document `name:tag` of `kind`, whose text is
    /// `content`. Only a contract and a pairing document declare topics.
    fn add(&mut self, kind: PinKind, name: &str, tag: &str, content: &str) {
        let (owner_kind, topics) = match kind {
            PinKind::Contract => (TopicOwnerKind::Contract, contract_rates(content)),
            PinKind::Pairing => (TopicOwnerKind::Pairing, pairing_rates(content)),
            PinKind::Node | PinKind::McpExposure => return,
        };
        for (topic, rate) in topics {
            self.0.insert(
                TopicName {
                    owner_kind,
                    owner_name: name.to_owned(),
                    owner_tag: tag.to_owned(),
                    topic,
                },
                rate,
            );
        }
    }

    fn rate_of(&self, topic: &TopicName) -> Option<RateHz> {
        self.0.get(topic).copied()
    }
}

/// Each topic of the contract document `content` that declares a rate.
fn contract_rates(content: &str) -> Vec<(String, RateHz)> {
    let Ok(contract) = PeppyContractParser::from_content(content) else {
        return Vec::new();
    };
    let Interfaces {
        topics,
        consumer_topics,
        ..
    } = contract.interfaces;
    topics
        .into_iter()
        .chain(consumer_topics)
        .filter_map(|topic| Some((topic.name, topic.rate_hz?.written_hz()?)))
        .collect()
}

/// Each topic of the pairing document `content` that declares a rate.
fn pairing_rates(content: &str) -> Vec<(String, RateHz)> {
    let Ok(pairing) = daemon_config::pairing::PeppyPairingParser::from_content(content) else {
        return Vec::new();
    };
    pairing
        .topics
        .into_iter()
        .filter_map(|topic| Some((topic.name, topic.rate_hz?)))
        .collect()
}

/// The topics of the stack one instance publishes and reads.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct InstanceTopics {
    emitted: Vec<EmittedStackTopic>,
    consumed: Vec<StackTopic>,
}

impl InstanceTopics {
    /// The topics of an instance of the node `config` that runs with
    /// `arguments`. The rate of an emitted topic is the first one stated
    /// among: `launcher_rates`, the rates the launcher states for the
    /// instance; the `topics.emits` entry of the node; `document_rates`, the
    /// contract or the pairing document that declares the topic. A topic of an
    /// `on_demand` writer slot has none: the writer is silent between its turns
    /// and may be silent in one, so its rate is measured and never judged.
    pub(crate) fn resolve(
        config: &NodeConfig,
        document_rates: &DocumentRates,
        arguments: &BTreeMap<String, AnyType>,
        launcher_rates: &TopicRateOverrides,
    ) -> Self {
        let emitted = config
            .interfaces
            .emitted_topics()
            .iter()
            .filter_map(|entry| {
                let (topic, recipients) = emitted_stack_topic(&config.manifest, entry)?;
                let declared = if writes_on_demand(&config.manifest, &recipients) {
                    None
                } else {
                    launcher_rates
                        .rate_of(entry.link_id(), entry.name())
                        .or_else(|| entry.rate_hz()?.resolve(arguments))
                        .or_else(|| document_rates.rate_of(&topic.name))
                };
                Some(EmittedStackTopic {
                    topic,
                    recipients,
                    declared,
                })
            })
            .collect();
        let consumed = config
            .interfaces
            .consumed_topics()
            .iter()
            .filter_map(|entry| {
                let (kind, name, tag) = consumed_owner(&config.manifest, &entry.link_id)?;
                StackTopic::new(kind, name, tag, &entry.name)
            })
            .collect();
        Self { emitted, consumed }
    }
}

fn writes_on_demand(manifest: &Manifest, recipients: &Recipients) -> bool {
    let Recipients::DevicesOf(link_id) = recipients else {
        return false;
    };
    manifest
        .depends_on
        .iter()
        .flat_map(|depends_on| &depends_on.contracts)
        .any(|slot| slot.link_id == *link_id && slot.write_access == Some(WriteAccess::OnDemand))
}

/// The topic a `topics.emits` entry of `manifest` publishes, and whom it is
/// for. A native entry is a topic of the node; a linked one names a contract
/// the node implements, a contract whose devices the node writes to, or a
/// pairing slot.
fn emitted_stack_topic(
    manifest: &Manifest,
    entry: &EmittedTopic,
) -> Option<(StackTopic, Recipients)> {
    let Some(link_id) = entry.link_id() else {
        let topic = StackTopic::new(
            TopicOwnerKind::Node,
            manifest.name.as_str(),
            &manifest.tag,
            entry.name(),
        )?;
        return Some((topic, Recipients::Subscribers));
    };
    if let Some(contract) = manifest
        .implements
        .iter()
        .find(|implemented| implemented.link_id.as_str() == link_id)
    {
        let topic = StackTopic::new(
            TopicOwnerKind::Contract,
            contract.name.as_str(),
            &contract.tag,
            entry.name(),
        )?;
        let slot = contract.link_id.clone();
        let recipients = if contract.has_members() {
            Recipients::ReadersAtEach(slot)
        } else {
            Recipients::ReadersAt(EndpointRef::of_slot(slot))
        };
        return Some((topic, recipients));
    }
    let depends_on = manifest.depends_on.as_ref()?;
    if let Some(contract) = depends_on
        .contracts
        .iter()
        .find(|slot| slot.link_id == link_id)
    {
        let topic = StackTopic::new(
            TopicOwnerKind::Contract,
            contract.name.as_str(),
            &contract.tag,
            entry.name(),
        )?;
        return Some((topic, Recipients::DevicesOf(link_id.to_owned())));
    }
    let pairing = depends_on
        .pairings
        .iter()
        .find(|slot| slot.link_id == link_id)?;
    let topic = StackTopic::new(
        TopicOwnerKind::Pairing,
        pairing.name.as_str(),
        &pairing.tag,
        entry.name(),
    )?;
    Some((topic, Recipients::PeersOf(link_id.to_owned())))
}

/// The document that declares what the slot `link_id` of `manifest` consumes.
/// An implementation slot consumes the topics that the consumers of its
/// contract emit.
pub(crate) fn consumed_owner<'a>(
    manifest: &'a Manifest,
    link_id: &str,
) -> Option<(TopicOwnerKind, &'a str, &'a str)> {
    if let Some(contract) = manifest
        .implements
        .iter()
        .find(|d| d.link_id.as_str() == link_id)
    {
        return Some((
            TopicOwnerKind::Contract,
            contract.name.as_str(),
            &contract.tag,
        ));
    }
    let depends_on = manifest.depends_on.as_ref()?;
    if let Some(node) = depends_on.nodes.iter().find(|d| d.link_id == link_id) {
        return Some((TopicOwnerKind::Node, node.name.as_str(), &node.tag));
    }
    if let Some(contract) = depends_on.contracts.iter().find(|d| d.link_id == link_id) {
        return Some((
            TopicOwnerKind::Contract,
            contract.name.as_str(),
            &contract.tag,
        ));
    }
    if let Some(daemon) = depends_on.daemon.iter().find(|d| d.link_id == link_id) {
        return Some((TopicOwnerKind::Contract, daemon.name.as_str(), &daemon.tag));
    }
    if let Some(pairing) = depends_on.pairings.iter().find(|d| d.link_id == link_id) {
        return Some((TopicOwnerKind::Pairing, pairing.name.as_str(), &pairing.tag));
    }
    let observed = depends_on
        .pairing_observers
        .iter()
        .find(|d| d.link_id == link_id)?;
    Some((
        TopicOwnerKind::Pairing,
        observed.name.as_str(),
        &observed.tag,
    ))
}

/// One count of messages read at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CountAt {
    at_ns: u64,
    count: u64,
}

/// How many parts a window is cut in: it keeps one count for each part at
/// the most, so the memory of a window does not grow with its length, and it
/// measures over its length plus one part at the most.
const WINDOW_PARTS: u64 = 64;

/// The counts of one stream of messages that give its rate over a window.
#[derive(Debug)]
struct RateWindow {
    window_ns: u64,
    /// The counts the window measures from, oldest first: the ones inside
    /// the window, and one at its start or before it. Two of them are one
    /// part of the window apart at the least, so the window of a slow topic,
    /// which lasts days, keeps no more counts than a window of 5 seconds.
    kept: VecDeque<CountAt>,
    /// The newest count.
    newest: Option<CountAt>,
    stream_id: Option<u64>,
}

impl RateWindow {
    fn new(window: Duration) -> Self {
        Self {
            window_ns: config::duration::saturating_nanos(window),
            kept: VecDeque::new(),
            newest: None,
            stream_id: None,
        }
    }

    /// Takes the count `count` of the stream `stream_id`, read at `at_ns`,
    /// and gives the rate over the window. `None` while the counts do not
    /// span one window. `stream_id` is `None` for a stream the node has not
    /// declared, whose count is zero. A stream that starts again, with a new
    /// id, a lower count or an earlier time, is measured from this count on.
    fn observe(&mut self, at_ns: u64, count: u64, stream_id: Option<u64>) -> Option<MeasuredHz> {
        if self.starts_again(at_ns, count, stream_id) {
            self.kept.clear();
        }
        self.stream_id = stream_id.or(self.stream_id);
        let newest = CountAt { at_ns, count };
        self.newest = Some(newest);

        // A count is kept once the last kept one is one part of the window
        // old. `starts_again` leaves no kept count later than this one.
        let part_ns = self.window_ns / WINDOW_PARTS;
        if self
            .kept
            .back()
            .is_none_or(|last_kept| at_ns - last_kept.at_ns >= part_ns)
        {
            self.kept.push_back(newest);
        }

        // Keeps one count at the start of the window or before it.
        if let Some(window_start) = at_ns.checked_sub(self.window_ns) {
            while self
                .kept
                .get(1)
                .is_some_and(|second| second.at_ns <= window_start)
            {
                self.kept.pop_front();
            }
        }
        self.rate()
    }

    /// The rate over the window that ends at the newest count, when the
    /// counts span one.
    fn rate(&self) -> Option<MeasuredHz> {
        let last = self.newest?;
        let from = self.kept.front()?;
        let window_start = last.at_ns.checked_sub(self.window_ns)?;
        if from.at_ns > window_start {
            return None;
        }
        MeasuredHz::of(last.count - from.count, last.at_ns - from.at_ns)
    }

    fn starts_again(&self, at_ns: u64, count: u64, stream_id: Option<u64>) -> bool {
        let Some(last) = self.newest else {
            return false;
        };
        let new_stream = matches!(
            (self.stream_id, stream_id),
            (Some(known), Some(now)) if known != now
        );
        new_stream || count < last.count || at_ns <= last.at_ns
    }
}

/// A change of how a topic compares with its declared rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RateEdge {
    /// The measured rate fell below [`FLAG_BELOW`] of the declared rate.
    FellBelow,
    /// The measured rate of a flagged topic is back at [`CLEAR_AT`] of the
    /// declared rate.
    Recovered,
    /// The peer or the device a flagged topic is published to left its slot, or
    /// the last reader left the endpoint that publishes it: the instance
    /// publishes the topic to it no more, so the topic is judged no more.
    PeerLeft,
}

/// Follows the rate of one publish key, and judges it against the rate
/// declared for its topic.
#[derive(Debug)]
struct RateJudge {
    declared: Option<RateHz>,
    window: RateWindow,
    /// The rate over the window that ends at the last count, when the counts
    /// span one.
    measured: Option<MeasuredHz>,
    /// The last rate measured while the topic is flagged; `None` while it is
    /// not. A flagged topic whose stream starts again stays flagged, with
    /// this rate, until a full window shows it at its rate again.
    below: Option<MeasuredHz>,
}

impl RateJudge {
    fn new(declared: Option<RateHz>) -> Self {
        Self {
            declared,
            window: RateWindow::new(rate_window(declared)),
            measured: None,
            below: None,
        }
    }

    /// Takes one count and gives the change it causes, when it causes one. A
    /// topic with no declared rate is measured and never judged.
    fn observe(&mut self, at_ns: u64, count: u64, stream_id: Option<u64>) -> Option<RateEdge> {
        self.measured = self.window.observe(at_ns, count, stream_id);
        let (measured, declared) = (self.measured?, self.declared?);
        let was_below = self.below.is_some();
        let bound = if was_below { CLEAR_AT } else { FLAG_BELOW };
        self.below = measured.is_below(bound, declared).then_some(measured);
        match (was_below, self.below.is_some()) {
            (false, true) => Some(RateEdge::FellBelow),
            (true, false) => Some(RateEdge::Recovered),
            (false, false) | (true, true) => None,
        }
    }

    fn check(&self) -> RateCheck {
        let Some(declared) = self.declared else {
            return RateCheck::Unchecked;
        };
        if self.below.is_some() {
            return RateCheck::BelowRate(declared);
        }
        match self.measured {
            Some(_) => RateCheck::OnRate(declared),
            None => RateCheck::Pending(declared),
        }
    }
}

/// What the daemon follows of one key an instance publishes on.
#[derive(Debug)]
struct PublishedWatch {
    /// The index of the topic in [`InstanceTopics::emitted`].
    emitted: usize,
    endpoint: Option<EndpointRef>,
    to_peer: Option<ProducerRef>,
    judge: RateJudge,
    /// The count of the last answer.
    published: u64,
}

/// A topic that changed how it compares with its declared rate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TopicRateChange {
    pub(crate) edge: RateEdge,
    pub(crate) flagged: FlaggedTopic,
}

/// The clock the node of an instance stamps its messages with, as the daemon
/// that runs it knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClockHost {
    /// The clock of the machine of the daemon: a node that runs as a process
    /// of the machine, or in a container that shares its kernel.
    Machine,
    /// The clock of the VM in which the daemon runs its containers, as on
    /// macOS: a clock of its own, which the daemon measures.
    Vm,
}

/// How a clock compares with the clock of this daemon: it reads the clock of
/// this daemon plus `offset_ns`, exact to within `uncertainty_ns`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Correction {
    pub(crate) offset_ns: i64,
    pub(crate) uncertainty_ns: u64,
}

impl Correction {
    /// The clock of this daemon itself.
    const NONE: Self = Self {
        offset_ns: 0,
        uncertainty_ns: 0,
    };

    /// The correction a clock exchange measured: exact to within half its
    /// round trip, rounded up as the offset is rounded to a whole
    /// nanosecond.
    pub(crate) fn measured(offset: ClockOffset) -> Self {
        Self {
            offset_ns: offset.offset_ns,
            uncertainty_ns: offset.round_trip_ns.div_ceil(2),
        }
    }

    /// The correction of a clock that reads the clock `self` corrects, plus
    /// `then`: the two offsets add up, and so do the two uncertainties.
    pub(crate) fn then(self, then: Self) -> Self {
        Self {
            offset_ns: self.offset_ns.saturating_add(then.offset_ns),
            uncertainty_ns: self.uncertainty_ns.saturating_add(then.uncertainty_ns),
        }
    }
}

/// How a clock compares with the clock of this daemon, or the note that says
/// why the daemon cannot tell.
pub(crate) type ClockComparison = Result<Correction, String>;

/// The clock that stamped one end of a delivery, as this daemon knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StampClock {
    /// The clock of the machine of this daemon.
    Machine,
    /// The clock of the VM in which this daemon runs its containers.
    Vm(ClockComparison),
    /// A clock of another core node: of its machine, or of its VM.
    Remote(ClockComparison),
}

impl StampClock {
    /// Whether `self` and `other` are one clock: the clock of the machine of
    /// this daemon, or the clock of its VM. Two clocks of other core nodes are
    /// never taken as one.
    fn is_the_clock_of(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Self::Machine, Self::Machine) | (Self::Vm(_), Self::Vm(_))
        )
    }

    fn comparison(&self) -> ClockComparison {
        match self {
            Self::Machine => Ok(Correction::NONE),
            Self::Vm(comparison) | Self::Remote(comparison) => comparison.clone(),
        }
    }
}

/// How the delivery times of one source are read, from the two clocks that
/// stamped their two ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DeliveryClocks {
    /// One clock stamped both ends: the delivery times are exact.
    OneClock,
    /// Two clocks: each delivery time is corrected by `offset_ns`, and is
    /// exact to within `uncertainty_ns`.
    Corrected(Correction),
    /// The two clocks could not be compared, as `note` says.
    Uncompared { note: String },
}

impl DeliveryClocks {
    /// How the delivery times of the messages `producer` stamped and
    /// `subscriber` timed are read. A delivery time is the time of the
    /// subscriber less the time of the producer, so it is corrected by the
    /// offset of the clock of the producer less the offset of the clock of the
    /// subscriber.
    pub(crate) fn of(producer: &StampClock, subscriber: &StampClock) -> Self {
        if producer.is_the_clock_of(subscriber) {
            return Self::OneClock;
        }
        match (producer.comparison(), subscriber.comparison()) {
            (Ok(producer), Ok(subscriber)) => Self::Corrected(Correction {
                offset_ns: producer.offset_ns.saturating_sub(subscriber.offset_ns),
                uncertainty_ns: producer
                    .uncertainty_ns
                    .saturating_add(subscriber.uncertainty_ns),
            }),
            (Err(note), _) | (_, Err(note)) => Self::Uncompared { note },
        }
    }
}

/// The delivery latency the delivery times `raw_ns` of one source give: each
/// one the wall time of the arrival, on the clock of the subscriber, less the
/// wall time the producer stamped, on its own clock. `clocks` says how the
/// two clocks compare.
///
/// A corrected delivery time is exact to within the uncertainty of the
/// correction. A corrected time below zero by no more than that is zero. One
/// below it, or above 5 s, says the clocks disagree, and the delivery times
/// are flagged with no number.
pub(crate) fn delivery_latency(raw_ns: &[i64], clocks: &DeliveryClocks) -> DeliveryLatency {
    if raw_ns.is_empty() {
        return DeliveryLatency::NoSample;
    }
    let correction = match clocks {
        DeliveryClocks::OneClock => None,
        DeliveryClocks::Corrected(correction) => Some(*correction),
        DeliveryClocks::Uncompared { note } => {
            return DeliveryLatency::Flagged { note: note.clone() };
        }
    };
    let Correction {
        offset_ns,
        uncertainty_ns,
    } = correction.unwrap_or(Correction::NONE);
    let corrected: Option<Vec<u64>> = raw_ns
        .iter()
        .map(|raw| plausible_delivery_ns(i128::from(*raw) + i128::from(offset_ns), uncertainty_ns))
        .collect();
    let Some(corrected) = corrected else {
        return DeliveryLatency::Flagged {
            note: implausible_note(correction.is_some()),
        };
    };
    let summary = summarize(&corrected);
    let stats = LatencyStats {
        p50_ns: summary.p50_ns,
        p90_ns: summary.p90_ns,
        mean_ns: summary.mean_ns,
        count: summary.count,
    };
    match correction {
        None => DeliveryLatency::SameHost(stats),
        Some(correction) => DeliveryLatency::Corrected {
            stats,
            uncertainty_ns: correction.uncertainty_ns,
        },
    }
}

/// The delivery time `corrected_ns` as a time from zero up, or `None` when it
/// is no delivery time: below zero by more than `uncertainty_ns`, or above
/// [`IMPLAUSIBLE_DELIVERY_NS`].
fn plausible_delivery_ns(corrected_ns: i128, uncertainty_ns: u64) -> Option<u64> {
    if corrected_ns < -i128::from(uncertainty_ns) || corrected_ns > IMPLAUSIBLE_DELIVERY_NS {
        return None;
    }
    u64::try_from(corrected_ns.max(0)).ok()
}

/// Why delivery times that are no delivery times are flagged, for times that
/// were `corrected` from one clock to the other, or that one clock stamped.
fn implausible_note(corrected: bool) -> String {
    if corrected {
        return String::from(
            "some delivery times are below zero or above 5 s after the correction: the clocks of \
             the producer and of the subscriber are too far apart; synchronize them with PTP or \
             NTP",
        );
    }
    String::from(
        "some delivery times are below zero or above 5 s: the clock that stamped both ends \
         changed while the messages travelled",
    )
}

/// One clock exchange with the node of an instance: its offset, measured
/// when the daemon received the answer, at `at` on the time of the stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClockExchange {
    pub(crate) at: Instant,
    pub(crate) offset: ClockOffset,
}

/// The clock exchanges of the last answers of the node of an instance, oldest
/// first: [`KEPT_CLOCK_EXCHANGES`] at the most, and none older than
/// [`CLOCK_OFFSET_LIFETIME`] before the newest one.
#[derive(Debug, Default)]
struct ClockExchanges(VecDeque<ClockExchange>);

impl ClockExchanges {
    fn take(&mut self, exchange: ClockExchange) {
        let kept = &mut self.0;
        while kept.front().is_some_and(|oldest| {
            exchange.at.saturating_duration_since(oldest.at) >= CLOCK_OFFSET_LIFETIME
        }) || kept.len() >= KEPT_CLOCK_EXCHANGES
        {
            kept.pop_front();
        }
        kept.push_back(exchange);
    }

    /// The offset of the exchange with the shortest round trip among the ones
    /// of the last [`CLOCK_OFFSET_LIFETIME`] before `now`: the offset of one
    /// exchange is wrong by half the difference between the two legs of its
    /// round trip, so the least delayed one is the closest.
    fn best(&self, now: Instant) -> Option<ClockOffset> {
        self.0
            .iter()
            .filter(|exchange| now.saturating_duration_since(exchange.at) < CLOCK_OFFSET_LIFETIME)
            .min_by_key(|exchange| exchange.offset.round_trip_ns)
            .map(|exchange| exchange.offset)
    }
}

/// What the daemon follows of the topics of one instance.
#[derive(Debug)]
pub(crate) struct InstanceWatch {
    producer: ProducerRef,
    node_name: String,
    node_tag: String,
    topics: InstanceTopics,
    /// The keys the instance publishes its topics on now, by key expression.
    published: BTreeMap<String, PublishedWatch>,
    /// The rate of what each subscription receives from each publish key.
    received: HashMap<ReceivedKey, RateWindow>,
    /// The clock the node stamps its messages with.
    clock_host: ClockHost,
    /// The clock exchanges of the last answers of a node in the VM, which
    /// measure the clock of the VM. Empty for a node on the clock of the
    /// machine.
    clock_exchanges: ClockExchanges,
}

impl InstanceWatch {
    /// The watch of the instance `producer` of the node
    /// `node_name:node_tag`, which publishes and reads `topics`, and stamps
    /// its messages with the clock of `clock_host`.
    pub(crate) fn new(
        producer: ProducerRef,
        node_name: &str,
        node_tag: &str,
        topics: InstanceTopics,
        clock_host: ClockHost,
    ) -> Self {
        Self {
            producer,
            node_name: node_name.to_owned(),
            node_tag: node_tag.to_owned(),
            topics,
            published: BTreeMap::new(),
            received: HashMap::new(),
            clock_host,
            clock_exchanges: ClockExchanges::default(),
        }
    }

    pub(crate) fn node_name(&self) -> &str {
        &self.node_name
    }

    pub(crate) fn node_tag(&self) -> &str {
        &self.node_tag
    }

    /// Takes one answer of the node, while its slots hold `links`, and gives
    /// each topic that changed how it compares
    /// with its declared rate. A key the instance publishes on and the node
    /// did not declare counts zero messages: a topic that stays silent is
    /// below its rate.
    pub(crate) fn observe(
        &mut self,
        answer: &NodeTopicStatsResponse,
        links: &SlotLinks,
    ) -> Vec<TopicRateChange> {
        let mut changes = self.follow_publish_keys(links);
        let published: HashMap<&str, (u64, u64)> = answer
            .publishers
            .iter()
            .map(|publisher| {
                (
                    publisher.keyexpr.as_str(),
                    (publisher.published, publisher.stream_id),
                )
            })
            .collect();
        for (keyexpr, watch) in &mut self.published {
            let (count, stream_id) = match published.get(keyexpr.as_str()) {
                Some((count, stream_id)) => (*count, Some(*stream_id)),
                None => (0, None),
            };
            watch.published = count;
            let Some(edge) = watch.judge.observe(answer.taken_at_ns, count, stream_id) else {
                continue;
            };
            let emitted = &self.topics.emitted[watch.emitted];
            // An edge comes from a judged count, which has a declared rate
            // and a measured one.
            let (Some(declared_hz), Some(measured_hz)) =
                (watch.judge.declared, watch.judge.measured)
            else {
                continue;
            };
            changes.push(TopicRateChange {
                edge,
                flagged: FlaggedTopic {
                    topic: topic_label(emitted, watch),
                    declared_hz,
                    measured_hz,
                },
            });
        }
        self.observe_received(answer);
        changes
    }

    /// Follows exactly the keys the instance publishes on while its slots hold
    /// `links`: the key of an instance that left is forgotten, and the key of
    /// one that came starts its own window. Gives the change of each flagged
    /// topic whose key is forgotten.
    fn follow_publish_keys(&mut self, links: &SlotLinks) -> Vec<TopicRateChange> {
        let mut followed = BTreeMap::new();
        for (index, emitted) in self.topics.emitted.iter().enumerate() {
            for key in emitted.publish_keys(&self.producer, links) {
                let watch = self
                    .published
                    .remove(&key.keyexpr)
                    .unwrap_or_else(|| PublishedWatch {
                        emitted: index,
                        endpoint: key.endpoint,
                        to_peer: key.to_peer,
                        judge: RateJudge::new(emitted.declared),
                        published: 0,
                    });
                followed.insert(key.keyexpr, watch);
            }
        }
        let forgotten = std::mem::replace(&mut self.published, followed);
        forgotten
            .into_values()
            .filter_map(|watch| {
                Some(TopicRateChange {
                    edge: RateEdge::PeerLeft,
                    flagged: FlaggedTopic {
                        topic: topic_label(&self.topics.emitted[watch.emitted], &watch),
                        declared_hz: watch.judge.declared?,
                        measured_hz: watch.judge.below?,
                    },
                })
            })
            .collect()
    }

    /// Follows the rate of what each subscription of `answer` receives from
    /// each source that is a topic the instance reads, and forgets the
    /// sources the answer no longer has.
    fn observe_received(&mut self, answer: &NodeTopicStatsResponse) {
        let mut followed = HashMap::new();
        for (subscription_key, subscription) in keyed_subscriptions(answer) {
            for source in &subscription.sources {
                if self.consumed_topic(&source.keyexpr).is_none() {
                    continue;
                }
                let key = ReceivedKey {
                    subscription: subscription_key.clone(),
                    source_keyexpr: source.keyexpr.clone(),
                };
                let mut window = self
                    .received
                    .remove(&key)
                    .unwrap_or_else(|| RateWindow::new(MIN_RATE_WINDOW));
                window.observe(answer.taken_at_ns, source.received, Some(source.stream_id));
                followed.insert(key, window);
            }
        }
        self.received = followed;
    }

    /// The topic the instance reads that a message published on `keyexpr`
    /// belongs to, with the instance that published it. `None` for a key of
    /// another topic, such as the clock of the daemon.
    fn consumed_topic(&self, keyexpr: &str) -> Option<(&StackTopic, ProducerRef)> {
        let key = TopicPublishKey::parse(keyexpr)?;
        let topic = self
            .topics
            .consumed
            .iter()
            .find(|topic| topic.is_published_on(&key))?;
        Some((topic, key.producer))
    }

    /// Takes the clock exchange of one answer of the node. Only the exchanges
    /// of a node in the VM are kept: they measure the clock of the VM.
    pub(crate) fn take_clock_exchange(&mut self, exchange: ClockExchange) {
        if self.clock_host == ClockHost::Vm {
            self.clock_exchanges.take(exchange);
        }
    }

    /// How the clock of the instance compares with the clock of its daemon at
    /// `now`, as the daemon answers `instance_clock` for it.
    pub(crate) fn instance_clock(&self, now: Instant) -> InstanceClockResponse {
        match self.clock_host {
            ClockHost::Machine => InstanceClockResponse::DaemonClock,
            ClockHost::Vm => match self.clock_exchanges.best(now) {
                Some(offset) => InstanceClockResponse::VmClock(offset),
                None => InstanceClockResponse::Unmeasured {
                    reason: unmeasured_vm_reason(),
                },
            },
        }
    }

    /// The clock that stamps the messages of the instance, as its daemon, of
    /// the core node `core_node`, compares it with its own at `now`.
    pub(crate) fn stamp_clock(&self, now: Instant, core_node: &str) -> StampClock {
        match self.clock_host {
            ClockHost::Machine => StampClock::Machine,
            ClockHost::Vm => StampClock::Vm(
                self.clock_exchanges
                    .best(now)
                    .map(Correction::measured)
                    .ok_or_else(|| {
                        unmeasured_vm_note(
                            core_node,
                            &self.producer.instance_id,
                            &unmeasured_vm_reason(),
                        )
                    }),
            ),
        }
    }

    /// The topics the instance publishes below their declared rate, in the
    /// order of their names.
    pub(crate) fn flagged(&self) -> Vec<FlaggedTopic> {
        let mut flagged: Vec<FlaggedTopic> = self
            .published
            .values()
            .filter_map(|watch| {
                Some(FlaggedTopic {
                    topic: topic_label(&self.topics.emitted[watch.emitted], watch),
                    declared_hz: watch.judge.declared?,
                    measured_hz: watch.judge.below?,
                })
            })
            .collect();
        flagged.sort_by(|a, b| a.topic.cmp(&b.topic));
        flagged
    }

    /// What the instance publishes, as the last answers of its node give it:
    /// one entry for each key it publishes on now, in the order of the keys.
    pub(crate) fn published_topics(&self) -> Vec<PublishedTopic> {
        self.published
            .iter()
            .map(|(keyexpr, watch)| PublishedTopic {
                keyexpr: keyexpr.clone(),
                name: self.topics.emitted[watch.emitted].topic.name.clone(),
                instance_id: self.producer.instance_id.clone(),
                node_name: self.node_name.clone(),
                node_tag: self.node_tag.clone(),
                endpoint: watch.endpoint.clone(),
                to_peer: watch.to_peer.clone(),
                published: watch.published,
                rate_hz: watch.judge.measured,
                check: watch.judge.check(),
            })
            .collect()
    }

    /// What the instance reads, as `answer` gives it: one entry for each
    /// subscription that received a topic the instance reads. `own` is the
    /// clock the instance times its messages with, and `clock_of` gives the
    /// clock a producer stamped its messages with, or `None` for a producer
    /// that is gone, whose source is left out. The two clocks decide how far
    /// each delivery time is trusted. The rate of a source is the one the
    /// last answers of the node gave.
    pub(crate) fn subscriptions(
        &self,
        answer: &NodeTopicStatsResponse,
        own: &StampClock,
        clock_of: &impl Fn(&ProducerRef) -> Option<StampClock>,
    ) -> Vec<TopicSubscription> {
        keyed_subscriptions(answer)
            .filter_map(|(subscription_key, subscription)| {
                let sources: Vec<TopicSource> = subscription
                    .sources
                    .iter()
                    .filter_map(|source| {
                        let (topic, from) = self.consumed_topic(&source.keyexpr)?;
                        let producer_clock = clock_of(&from.instance())?;
                        let rate_hz = self
                            .received
                            .get(&ReceivedKey {
                                subscription: subscription_key.clone(),
                                source_keyexpr: source.keyexpr.clone(),
                            })
                            .and_then(RateWindow::rate);
                        let clocks = DeliveryClocks::of(&producer_clock, own);
                        Some(TopicSource {
                            keyexpr: source.keyexpr.clone(),
                            name: topic.name.clone(),
                            from,
                            received: source.received,
                            rate_hz,
                            transport_lost: source.transport_lost,
                            delivery: delivery_latency(&source.delivery_ns, &clocks),
                        })
                    })
                    .collect();
                if sources.is_empty() {
                    return None;
                }
                Some(TopicSubscription {
                    instance_id: self.producer.instance_id.clone(),
                    node_name: self.node_name.clone(),
                    node_tag: self.node_tag.clone(),
                    queue_dropped: subscription.queue_dropped,
                    sources,
                })
            })
            .collect()
    }

    /// The instances that published what `answer` says the instance
    /// received, in their order: the producers whose clocks the delivery
    /// times of the answer are compared with.
    pub(crate) fn producers(&self, answer: &NodeTopicStatsResponse) -> Vec<ProducerRef> {
        let mut producers: Vec<ProducerRef> = answer
            .subscriptions
            .iter()
            .flat_map(|subscription| &subscription.sources)
            .filter_map(|source| self.consumed_topic(&source.keyexpr))
            .map(|(_, from)| from.instance())
            .collect();
        producers.sort();
        producers.dedup();
        producers
    }
}

/// Why the delivery times of the messages of the instance `instance_id` of
/// `core_node`, which runs in the VM of the containers of its daemon, cannot
/// be corrected: the daemon has no measurement of the clock of the VM, for
/// `reason`.
pub(crate) fn unmeasured_vm_note(core_node: &str, instance_id: &str, reason: &str) -> String {
    format!(
        "core node `{core_node}` has not measured the clock of the VM in which instance \
         `{instance_id}` runs ({reason}), so the delivery times cannot be corrected"
    )
}

/// Why the clock of the VM of a node is not measured.
fn unmeasured_vm_reason() -> String {
    format!(
        "no answer of its node in the last {} s gave the time of its clock",
        CLOCK_OFFSET_LIFETIME.as_secs()
    )
}

/// What tells one subscription of a node from its others: its key
/// expression, and its place among the subscriptions the node holds on that
/// key expression, as a node can hold several.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SubscriptionKey {
    keyexpr: String,
    place: usize,
}

/// What tells apart the windows of what an instance receives: the
/// subscription, and the publish key the messages come from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ReceivedKey {
    subscription: SubscriptionKey,
    source_keyexpr: String,
}

/// Each subscription of `answer` with its key. A node lists the
/// subscriptions of one key expression in the order it declared them, so the
/// place of a subscription stays the same from one answer to the next while
/// the node drops none of the ones before it.
fn keyed_subscriptions(
    answer: &NodeTopicStatsResponse,
) -> impl Iterator<Item = (SubscriptionKey, &NodeSubscriptionStats)> {
    let mut seen: HashMap<&str, usize> = HashMap::new();
    answer.subscriptions.iter().map(move |subscription| {
        let place = seen.entry(subscription.keyexpr.as_str()).or_default();
        let key = SubscriptionKey {
            keyexpr: subscription.keyexpr.clone(),
            place: *place,
        };
        *place += 1;
        (key, subscription)
    })
}

/// The topic that `watch` follows on one key of `emitted`, as a person reads
/// it: its name, with the endpoint that publishes it or the one instance the key
/// is for.
fn topic_label(emitted: &EmittedStackTopic, watch: &PublishedWatch) -> String {
    let name = &emitted.topic.name;
    match (&watch.endpoint, &watch.to_peer) {
        (Some(endpoint), _) => format!("{name} on {endpoint}"),
        (None, Some(peer)) => format!("{name} to {}@{}", peer.link_target(), peer.core_node),
        (None, None) => name.to_string(),
    }
}

/// The watch of each instance the daemon runs, by instance id. Cloning it
/// shares the same watches: the topic monitor of each instance writes its
/// own, and `stack_topics` reads them all.
#[derive(Debug, Clone, Default)]
pub(crate) struct TopicWatches {
    by_instance: Arc<Mutex<BTreeMap<Name, FollowedInstance>>>,
    /// Counts the watches that were followed, which names each one.
    followed: Arc<AtomicU64>,
}

/// The watch of one process of an instance, with the number that tells it
/// from the watch of the process before.
#[derive(Debug)]
struct FollowedInstance {
    generation: u64,
    watch: InstanceWatch,
}

/// Holds one watch among the [`TopicWatches`]; dropping it takes the watch
/// out. An instance that starts again follows a new watch before the monitor
/// of its last process drops this guard, so the guard takes out its own watch
/// alone.
#[derive(Debug)]
pub(crate) struct Following {
    watches: TopicWatches,
    instance_id: Name,
    generation: u64,
}

impl Drop for Following {
    fn drop(&mut self) {
        let mut by_instance = self.watches.by_instance.lock();
        if by_instance
            .get(&self.instance_id)
            .is_some_and(|followed| followed.generation == self.generation)
        {
            by_instance.remove(&self.instance_id);
        }
    }
}

/// What one answer of a node changed in the watch of its instance.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Observed {
    /// Each topic that changed how it compares with its declared rate.
    pub(crate) changes: Vec<TopicRateChange>,
    /// The topics the instance now publishes below their declared rate.
    pub(crate) flagged: Vec<FlaggedTopic>,
}

impl TopicWatches {
    /// Follows `watch` as the watch of `instance_id`, in place of the one of
    /// an earlier process of the instance, until the returned guard drops.
    pub(crate) fn follow(&self, instance_id: Name, watch: InstanceWatch) -> Following {
        let generation = self.followed.fetch_add(1, Ordering::Relaxed);
        self.by_instance
            .lock()
            .insert(instance_id.clone(), FollowedInstance { generation, watch });
        Following {
            watches: self.clone(),
            instance_id,
            generation,
        }
    }

    /// Takes one answer of the node of `instance_id` into its watch, while
    /// its slots hold `links`, with the clock exchange the
    /// answer made when it gave one. `None` when the instance is not
    /// followed.
    pub(crate) fn observe(
        &self,
        instance_id: &Name,
        answer: &NodeTopicStatsResponse,
        links: &SlotLinks,
        exchange: Option<ClockExchange>,
    ) -> Option<Observed> {
        let mut by_instance = self.by_instance.lock();
        let watch = &mut by_instance.get_mut(instance_id)?.watch;
        if let Some(exchange) = exchange {
            watch.take_clock_exchange(exchange);
        }
        let changes = watch.observe(answer, links);
        Some(Observed {
            changes,
            flagged: watch.flagged(),
        })
    }

    /// The instances that are followed, in the order of their ids.
    pub(crate) fn instance_ids(&self) -> Vec<Name> {
        self.by_instance.lock().keys().cloned().collect()
    }

    /// What `read` reads from the watch of `instance_id`, or `None` when the
    /// instance is not followed.
    pub(crate) fn read<T>(
        &self,
        instance_id: &Name,
        read: impl FnOnce(&InstanceWatch) -> T,
    ) -> Option<T> {
        let by_instance = self.by_instance.lock();
        Some(read(&by_instance.get(instance_id)?.watch))
    }
}

#[cfg(test)]
mod tests;
