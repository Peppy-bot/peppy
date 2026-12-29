//! Cap'n Proto encoding of the measurements of the topics of a running stack.
//!
//! See [`topics.capnp`](../../schemas/topics.capnp): what a node measured of
//! its own topics (`node_topic_stats`), how the clock of an instance compares
//! with the clock of its daemon (`instance_clock`), and what a daemon answers
//! for the instances it runs (`stack_topics`).

use capnp::message::Builder;
use config::rate::{MeasuredHz, RateHz};
use config::runtime::{EndpointRef, ProducerRef};

use crate::topics_capnp;
use crate::{Payload, Result};

use super::{
    capnp_list_len, decode_message, encode_message, read_optional_endpoint, required_text,
};

// ─── node_topic_stats ────────────────────────────────────────────────────

/// Asks a node for what it measured of its topics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NodeTopicStatsRequest {
    /// Whether the answer holds the delivery times of each source, which are
    /// the larger part of it.
    pub delivery_samples: bool,
}

impl NodeTopicStatsRequest {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        builder
            .init_root::<topics_capnp::node_topic_stats_request::Builder<'_>>()
            .set_delivery_samples(self.delivery_samples);
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let request = reader.get_root::<topics_capnp::node_topic_stats_request::Reader<'_>>()?;
        Ok(Self {
            delivery_samples: request.get_delivery_samples(),
        })
    }
}

/// What a node measured of its topics at one moment.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NodeTopicStatsResponse {
    /// When the node read its counters, in nanoseconds on its monotonic
    /// clock, counted from a moment the node chose at its start. The
    /// difference of two answers of one process is the time between them.
    pub taken_at_ns: u64,
    /// One entry for each key the node publishes a topic on.
    pub publishers: Vec<NodePublisherStats>,
    /// One entry for each topic subscription of the node.
    pub subscriptions: Vec<NodeSubscriptionStats>,
    /// The wall times at which the node took the request and answered it,
    /// on the clock that stamps its messages; `None` when that clock had no
    /// time to give.
    pub wall_times: Option<AnswerWallTimes>,
}

/// The wall times of the node at which it took one request and answered it,
/// in nanoseconds since the Unix epoch. With the times at which the asker
/// sent the request and received the answer, on its own clock, they are one
/// clock exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnswerWallTimes {
    pub received_ns: u64,
    pub answered_ns: u64,
}

impl AnswerWallTimes {
    /// The times a node read, or `None` when its clock gave no time for one
    /// of them: a time of 0 is no time.
    pub fn read(received_ns: u64, answered_ns: u64) -> Option<Self> {
        (received_ns != 0 && answered_ns != 0).then_some(Self {
            received_ns,
            answered_ns,
        })
    }
}

/// What a node measured of the messages it publishes on one key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodePublisherStats {
    /// The publish key expression.
    pub keyexpr: String,
    /// The stream the messages belong to. A publisher that starts again has
    /// a new one, and its count starts again at zero.
    pub stream_id: u64,
    /// The messages the stream put on the wire.
    pub published: u64,
}

/// What a node measured of one of its topic subscriptions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeSubscriptionStats {
    /// The key expression the subscription was declared with.
    pub keyexpr: String,
    /// The unread messages the queue of the subscription dropped because its
    /// reader was behind.
    pub queue_dropped: u64,
    /// One entry for each publish key the subscription received from.
    pub sources: Vec<NodeSourceStats>,
}

/// What a subscription measured of the messages of one publish key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeSourceStats {
    /// The publish key expression the messages arrived on.
    pub keyexpr: String,
    /// The stream of the last message.
    pub stream_id: u64,
    /// The messages that arrived.
    pub received: u64,
    /// The messages the publisher sent and the transport did not deliver.
    pub transport_lost: u64,
    /// The newest delivery times, oldest first, in nanoseconds: the wall
    /// time at which a message arrived less the wall time its publisher
    /// stamped, on the two clocks as they are. Empty when the request asked
    /// for no samples.
    pub delivery_ns: Vec<i64>,
}

impl NodeTopicStatsResponse {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut response =
                builder.init_root::<topics_capnp::node_topic_stats_response::Builder<'_>>();
            response.set_taken_at_ns(self.taken_at_ns);
            if let Some(wall_times) = self.wall_times {
                response.set_wall_received_ns(wall_times.received_ns);
                response.set_wall_answered_ns(wall_times.answered_ns);
            }
            {
                let count = capnp_list_len(self.publishers.len(), "publishers")?;
                let mut publishers = response.reborrow().init_publishers(count);
                for (index, publisher) in (0_u32..).zip(&self.publishers) {
                    let mut entry = publishers.reborrow().get(index);
                    entry.set_key_expr(&publisher.keyexpr);
                    entry.set_stream_id(publisher.stream_id);
                    entry.set_published(publisher.published);
                }
            }
            let count = capnp_list_len(self.subscriptions.len(), "subscriptions")?;
            let mut subscriptions = response.init_subscriptions(count);
            for (index, subscription) in (0_u32..).zip(&self.subscriptions) {
                let mut entry = subscriptions.reborrow().get(index);
                entry.set_key_expr(&subscription.keyexpr);
                entry.set_queue_dropped(subscription.queue_dropped);
                let count = capnp_list_len(subscription.sources.len(), "subscriptions.sources")?;
                let mut sources = entry.init_sources(count);
                for (index, source) in (0_u32..).zip(&subscription.sources) {
                    let mut entry = sources.reborrow().get(index);
                    entry.set_key_expr(&source.keyexpr);
                    entry.set_stream_id(source.stream_id);
                    entry.set_received(source.received);
                    entry.set_transport_lost(source.transport_lost);
                    let count = capnp_list_len(
                        source.delivery_ns.len(),
                        "subscriptions.sources.delivery_ns",
                    )?;
                    let mut deliveries = entry.init_delivery_ns(count);
                    for (index, delivery_ns) in (0_u32..).zip(&source.delivery_ns) {
                        deliveries.set(index, *delivery_ns);
                    }
                }
            }
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let response = reader.get_root::<topics_capnp::node_topic_stats_response::Reader<'_>>()?;
        let mut publishers = Vec::new();
        for entry in response.get_publishers()? {
            publishers.push(NodePublisherStats {
                keyexpr: required_text(entry.get_key_expr()?.to_str()?, "publishers.key_expr")?,
                stream_id: entry.get_stream_id(),
                published: entry.get_published(),
            });
        }
        let mut subscriptions = Vec::new();
        for entry in response.get_subscriptions()? {
            let mut sources = Vec::new();
            for source in entry.get_sources()? {
                sources.push(NodeSourceStats {
                    keyexpr: required_text(
                        source.get_key_expr()?.to_str()?,
                        "subscriptions.sources.key_expr",
                    )?,
                    stream_id: source.get_stream_id(),
                    received: source.get_received(),
                    transport_lost: source.get_transport_lost(),
                    delivery_ns: source.get_delivery_ns()?.iter().collect(),
                });
            }
            subscriptions.push(NodeSubscriptionStats {
                keyexpr: required_text(entry.get_key_expr()?.to_str()?, "subscriptions.key_expr")?,
                queue_dropped: entry.get_queue_dropped(),
                sources,
            });
        }
        Ok(Self {
            taken_at_ns: response.get_taken_at_ns(),
            publishers,
            subscriptions,
            wall_times: AnswerWallTimes::read(
                response.get_wall_received_ns(),
                response.get_wall_answered_ns(),
            ),
        })
    }
}

// ─── instance_clock ──────────────────────────────────────────────────────

/// Asks a daemon how the clock of one of its instances compares with its
/// own clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceClockRequest {
    /// The id of an instance of the answering daemon.
    pub instance_id: String,
}

impl InstanceClockRequest {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        builder
            .init_root::<topics_capnp::instance_clock_request::Builder<'_>>()
            .set_instance_id(&self.instance_id);
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let request = reader.get_root::<topics_capnp::instance_clock_request::Reader<'_>>()?;
        Ok(Self {
            instance_id: required_text(request.get_instance_id()?.to_str()?, "instance_id")?,
        })
    }
}

/// A clock that reads the clock of a daemon plus `offset_ns`, measured in a
/// clock exchange that took `round_trip_ns`: the offset is exact to within
/// half of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockOffset {
    pub offset_ns: i64,
    pub round_trip_ns: u64,
}

/// How the clock that stamps the messages of one instance compares with the
/// clock of the daemon that runs it, which the `clock` service of that daemon
/// serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstanceClockResponse {
    /// The instance does not run on the answering daemon.
    NotRunning,
    /// The instance reads the clock of the machine of the daemon.
    DaemonClock,
    /// The instance runs in the VM of the containers of the daemon, whose
    /// clock the daemon measured.
    VmClock(ClockOffset),
    /// The instance runs in the VM of the containers of the daemon, and the
    /// daemon has no measurement of its clock, for `reason`.
    Unmeasured { reason: String },
}

impl InstanceClockResponse {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut response =
                builder.init_root::<topics_capnp::instance_clock_response::Builder<'_>>();
            match self {
                Self::NotRunning => response.set_not_running(()),
                Self::DaemonClock => response.set_daemon_clock(()),
                Self::VmClock(offset) => {
                    let mut vm_clock = response.init_vm_clock();
                    vm_clock.set_offset_ns(offset.offset_ns);
                    vm_clock.set_round_trip_ns(offset.round_trip_ns);
                }
                Self::Unmeasured { reason } => response.set_unmeasured(reason),
            }
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        use topics_capnp::instance_clock_response::Which;
        let reader = decode_message(data)?;
        let response = reader.get_root::<topics_capnp::instance_clock_response::Reader<'_>>()?;
        Ok(match response.which()? {
            Which::NotRunning(()) => Self::NotRunning,
            Which::DaemonClock(()) => Self::DaemonClock,
            Which::VmClock(offset) => {
                let offset = offset?;
                Self::VmClock(ClockOffset {
                    offset_ns: offset.get_offset_ns(),
                    round_trip_ns: offset.get_round_trip_ns(),
                })
            }
            Which::Unmeasured(reason) => Self::Unmeasured {
                reason: required_text(reason?.to_str()?, "unmeasured")?,
            },
        })
    }
}

// ─── stack_topics ────────────────────────────────────────────────────────

/// Asks a daemon for the measurements of the topics of its instances.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StackTopicsRequest;

impl StackTopicsRequest {
    pub fn new() -> Self {
        Self
    }

    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        builder.init_root::<topics_capnp::stack_topics_request::Builder<'_>>();
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        reader.get_root::<topics_capnp::stack_topics_request::Reader<'_>>()?;
        Ok(Self)
    }
}

/// What one daemon measured of the topics of the instances it runs. The
/// picture of a federation is these answers from every live daemon, joined
/// on the publish key expression, which is how `peppy stack topics` builds
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackTopicsResponse {
    /// The name of the answering daemon.
    pub core_node: String,
    /// The id of the process of the answering daemon, which tells two
    /// daemons that claim one name apart.
    pub instance_id: String,
    pub host_name: String,
    /// One entry for each key an instance of the daemon publishes a topic of
    /// the stack on.
    pub published: Vec<PublishedTopic>,
    /// One entry for each subscription through which an instance of the
    /// daemon reads a topic of the stack.
    pub subscriptions: Vec<TopicSubscription>,
    /// The running instances whose node gave no measurement.
    pub unmeasured: Vec<UnmeasuredInstance>,
}

/// What a topic belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TopicOwnerKind {
    /// A topic a node declares itself.
    Node,
    Contract,
    Pairing,
}

impl TopicOwnerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::Contract => "contract",
            Self::Pairing => "pairing",
        }
    }

    fn to_capnp(self) -> topics_capnp::TopicOwnerKind {
        use topics_capnp::TopicOwnerKind as W;
        match self {
            Self::Node => W::Node,
            Self::Contract => W::Contract,
            Self::Pairing => W::Pairing,
        }
    }

    fn from_capnp(value: topics_capnp::TopicOwnerKind) -> Self {
        use topics_capnp::TopicOwnerKind as W;
        match value {
            W::Node => Self::Node,
            W::Contract => Self::Contract,
            W::Pairing => Self::Pairing,
        }
    }
}

/// The name of a topic: its owner and its name in that owner.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TopicName {
    pub owner_kind: TopicOwnerKind,
    pub owner_name: String,
    pub owner_tag: String,
    pub topic: String,
}

/// The topic as a person reads it: its name, and the contract or the pairing
/// it belongs to. A topic a node declares itself is its name alone, since the
/// node that publishes it stands beside it wherever a topic is shown.
impl std::fmt::Display for TopicName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.owner_kind {
            TopicOwnerKind::Node => f.write_str(&self.topic),
            TopicOwnerKind::Contract | TopicOwnerKind::Pairing => write!(
                f,
                "{} ({} {}:{})",
                self.topic,
                self.owner_kind.as_str(),
                self.owner_name,
                self.owner_tag
            ),
        }
    }
}

impl TopicName {
    fn write(&self, mut name: topics_capnp::topic_name::Builder<'_>) {
        name.set_owner_kind(self.owner_kind.to_capnp());
        name.set_owner_name(&self.owner_name);
        name.set_owner_tag(&self.owner_tag);
        name.set_topic(&self.topic);
    }

    fn read(name: topics_capnp::topic_name::Reader<'_>, field: &str) -> Result<Self> {
        Ok(Self {
            owner_kind: TopicOwnerKind::from_capnp(name.get_owner_kind()?),
            owner_name: required_text(
                name.get_owner_name()?.to_str()?,
                &format!("{field}.owner_name"),
            )?,
            owner_tag: required_text(
                name.get_owner_tag()?.to_str()?,
                &format!("{field}.owner_tag"),
            )?,
            topic: required_text(name.get_topic()?.to_str()?, &format!("{field}.topic"))?,
        })
    }
}

/// How the measured rate of a topic compares with the rate declared for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateCheck {
    /// No rate is declared for the topic.
    Unchecked,
    /// A rate is declared, and the daemon has not measured the topic for one
    /// full window yet.
    Pending(RateHz),
    /// The measured rate is at the declared rate.
    OnRate(RateHz),
    /// The measured rate is below the declared rate.
    BelowRate(RateHz),
}

impl RateCheck {
    /// The rate declared for the topic, when one is.
    pub fn declared(self) -> Option<RateHz> {
        match self {
            Self::Unchecked => None,
            Self::Pending(declared) | Self::OnRate(declared) | Self::BelowRate(declared) => {
                Some(declared)
            }
        }
    }

    pub fn is_below_rate(self) -> bool {
        matches!(self, Self::BelowRate(_))
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unchecked => "unchecked",
            Self::Pending(_) => "pending",
            Self::OnRate(_) => "on-rate",
            Self::BelowRate(_) => "below-rate",
        }
    }

    fn state(self) -> topics_capnp::RateState {
        use topics_capnp::RateState as W;
        match self {
            Self::Unchecked => W::Unchecked,
            Self::Pending(_) => W::Pending,
            Self::OnRate(_) => W::OnRate,
            Self::BelowRate(_) => W::BelowRate,
        }
    }

    /// The check a wire state and a wire rate spell, where a rate of 0 is no
    /// declared rate. A state that needs a declared rate and has none, and a
    /// declared rate under a state that takes none, are refused.
    fn read(state: topics_capnp::RateState, declared_hz: f64) -> Result<Self> {
        use topics_capnp::RateState as W;
        let checked = |check: fn(RateHz) -> Self| {
            RateHz::new(declared_hz).map(check).map_err(|error| {
                crate::Error::Decoding(format!("the declared rate of a checked topic: {error}"))
            })
        };
        match state {
            W::Unchecked if declared_hz == 0.0 => Ok(Self::Unchecked),
            W::Unchecked => Err(crate::Error::Decoding(format!(
                "a topic with the declared rate {declared_hz} is not unchecked"
            ))),
            W::Pending => checked(Self::Pending),
            W::OnRate => checked(Self::OnRate),
            W::BelowRate => checked(Self::BelowRate),
        }
    }
}

/// Writes a rate measured over a window; `None` is a rate the
/// daemon does not know yet.
fn write_rate(mut rate: topics_capnp::measured_rate::Builder<'_>, measured: Option<MeasuredHz>) {
    rate.set_known(measured.is_some());
    rate.set_hz(measured.map_or(0.0, MeasuredHz::get));
}

/// Inverse of [`write_rate`]. A known rate that is not a finite number of
/// hertz from zero up is refused.
fn read_rate(
    rate: topics_capnp::measured_rate::Reader<'_>,
    field: &str,
) -> Result<Option<MeasuredHz>> {
    if !rate.get_known() {
        return Ok(None);
    }
    MeasuredHz::new(rate.get_hz())
        .map(Some)
        .map_err(|error| crate::Error::Decoding(format!("`{field}`: {error}")))
}

/// One key an instance publishes a topic of the stack on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedTopic {
    /// The publish key expression, which a [`TopicSource`] of any daemon
    /// repeats.
    pub keyexpr: String,
    pub name: TopicName,
    /// The publishing instance.
    pub instance_id: String,
    pub node_name: String,
    pub node_tag: String,
    /// The endpoint of the instance that the topic is published at. `None` for a
    /// topic of a node, of a pairing or to a device.
    pub endpoint: Option<EndpointRef>,
    /// The one instance the topic is published to: the peer of a pairing
    /// topic, or the device of a topic that the consumers of a contract emit.
    /// `None` for a topic that every subscriber gets.
    pub to_peer: Option<ProducerRef>,
    /// The messages the node put on the wire since it declared the
    /// publisher.
    pub published: u64,
    /// The rate measured over the window of the topic, in hertz; `None`
    /// while the daemon has not measured the topic for one full window.
    pub rate_hz: Option<MeasuredHz>,
    pub check: RateCheck,
}

/// One subscription through which an instance reads a topic of the stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicSubscription {
    /// The subscribing instance.
    pub instance_id: String,
    pub node_name: String,
    pub node_tag: String,
    /// The unread messages the queue of the subscription dropped because
    /// its reader was behind.
    pub queue_dropped: u64,
    /// One entry for each publish key the subscription received from.
    pub sources: Vec<TopicSource>,
}

/// What a subscription received from one publish key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicSource {
    /// The publish key expression the messages arrived on.
    pub keyexpr: String,
    pub name: TopicName,
    /// The publishing instance, as the key expression names it.
    pub from: ProducerRef,
    /// The messages that arrived since the subscription was declared.
    pub received: u64,
    /// The rate at which the messages arrive, in hertz, over the last 5
    /// seconds; `None` while the daemon has not followed the source for that
    /// long.
    pub rate_hz: Option<MeasuredHz>,
    /// The messages the publisher sent and the transport did not deliver.
    pub transport_lost: u64,
    pub delivery: DeliveryLatency,
}

/// The delivery times of the newest messages of one source, in nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatencyStats {
    pub p50_ns: u64,
    pub p90_ns: u64,
    pub mean_ns: u64,
    /// The delivery times the numbers are computed from.
    pub count: u64,
}

/// The delivery latency of the messages of one source: from the publish to
/// the arrival at the subscription, before the message waits for its reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryLatency {
    /// No message gave a delivery time.
    NoSample,
    /// The publisher and the subscriber read one clock of one core node: the
    /// clock of its machine, or the clock of the VM of its containers. One
    /// clock stamped both ends, and the delivery times are exact.
    SameHost(LatencyStats),
    /// Two clocks stamped the two ends, and the delivery times are corrected
    /// with the measured offset between them. A delivery time is exact to
    /// within `uncertainty_ns`: half the round trip of each clock exchange
    /// that measured the offset, added up.
    Corrected {
        stats: LatencyStats,
        uncertainty_ns: u64,
    },
    /// The delivery times are not usable, and `note` says why: the two clocks
    /// are too far apart, or an offset the correction needs has no
    /// measurement.
    Flagged { note: String },
}

impl DeliveryLatency {
    /// The delivery times, when they are usable.
    pub fn stats(&self) -> Option<LatencyStats> {
        match self {
            Self::SameHost(stats) | Self::Corrected { stats, .. } => Some(*stats),
            Self::NoSample | Self::Flagged { .. } => None,
        }
    }

    /// How far the delivery times can be trusted, in one word.
    pub fn confidence(&self) -> &'static str {
        match self {
            Self::NoSample => "no-sample",
            Self::SameHost(_) => "same-host",
            Self::Corrected { .. } => "corrected",
            Self::Flagged { .. } => "flagged",
        }
    }

    fn write(&self, mut delivery: topics_capnp::delivery_latency::Builder<'_>) {
        use topics_capnp::ClockConfidence as W;
        let (confidence, stats, uncertainty_ns, note) = match self {
            Self::NoSample => (W::NoSample, None, 0, ""),
            Self::SameHost(stats) => (W::SameHost, Some(stats), 0, ""),
            Self::Corrected {
                stats,
                uncertainty_ns,
            } => (W::Corrected, Some(stats), *uncertainty_ns, ""),
            Self::Flagged { note } => (W::Flagged, None, 0, note.as_str()),
        };
        delivery.set_confidence(confidence);
        if let Some(stats) = stats {
            delivery.set_p50_ns(stats.p50_ns);
            delivery.set_p90_ns(stats.p90_ns);
            delivery.set_mean_ns(stats.mean_ns);
            delivery.set_count(stats.count);
        }
        delivery.set_uncertainty_ns(uncertainty_ns);
        delivery.set_note(note);
    }

    fn read(delivery: topics_capnp::delivery_latency::Reader<'_>) -> Result<Self> {
        use topics_capnp::ClockConfidence as W;
        let stats = LatencyStats {
            p50_ns: delivery.get_p50_ns(),
            p90_ns: delivery.get_p90_ns(),
            mean_ns: delivery.get_mean_ns(),
            count: delivery.get_count(),
        };
        Ok(match delivery.get_confidence()? {
            W::NoSample => Self::NoSample,
            W::SameHost => Self::SameHost(stats),
            W::Corrected => Self::Corrected {
                stats,
                uncertainty_ns: delivery.get_uncertainty_ns(),
            },
            W::Flagged => Self::Flagged {
                note: required_text(delivery.get_note()?.to_str()?, "delivery.note")?,
            },
        })
    }
}

/// A running instance whose node gave no measurement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnmeasuredInstance {
    pub instance_id: String,
    pub node_name: String,
    pub node_tag: String,
    /// Why the node gave no measurement.
    pub reason: String,
}

/// Reads the text fields that name an instance, its core node and the endpoint
/// of it that a contract topic goes through. The first two are required.
fn read_instance(
    core_node: &str,
    instance_id: &str,
    endpoint: &str,
    field: &str,
) -> Result<ProducerRef> {
    let instance = ProducerRef::new(
        required_text(core_node, &format!("{field}_core_node"))?,
        required_text(instance_id, &format!("{field}_instance_id"))?,
    );
    let endpoint = read_optional_endpoint(endpoint, &format!("{field}_endpoint"))?;
    Ok(instance.with_endpoint(endpoint))
}

/// [`read_instance`] of fields that are all empty for no instance.
fn read_optional_instance(
    core_node: &str,
    instance_id: &str,
    endpoint: &str,
    field: &str,
) -> Result<Option<ProducerRef>> {
    if core_node.is_empty() && instance_id.is_empty() && endpoint.is_empty() {
        return Ok(None);
    }
    read_instance(core_node, instance_id, endpoint, field).map(Some)
}

impl StackTopicsResponse {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut response =
                builder.init_root::<topics_capnp::stack_topics_response::Builder<'_>>();
            response.set_core_node(&self.core_node);
            response.set_instance_id(&self.instance_id);
            response.set_host_name(&self.host_name);
            {
                let count = capnp_list_len(self.published.len(), "published")?;
                let mut published = response.reborrow().init_published(count);
                for (index, topic) in (0_u32..).zip(&self.published) {
                    let mut entry = published.reborrow().get(index);
                    entry.set_key_expr(&topic.keyexpr);
                    topic.name.write(entry.reborrow().init_name());
                    entry.set_instance_id(&topic.instance_id);
                    entry.set_node_name(&topic.node_name);
                    entry.set_node_tag(&topic.node_tag);
                    entry.set_endpoint(EndpointRef::to_wire(topic.endpoint.as_ref()));
                    if let Some(peer) = &topic.to_peer {
                        entry.set_to_core_node(&peer.core_node);
                        entry.set_to_instance_id(&peer.instance_id);
                        entry.set_to_endpoint(EndpointRef::to_wire(peer.endpoint.as_ref()));
                    }
                    entry.set_published(topic.published);
                    write_rate(entry.reborrow().init_rate(), topic.rate_hz);
                    entry.set_declared_hz(topic.check.declared().map_or(0.0, RateHz::get));
                    entry.set_state(topic.check.state());
                }
            }
            {
                let count = capnp_list_len(self.subscriptions.len(), "subscriptions")?;
                let mut subscriptions = response.reborrow().init_subscriptions(count);
                for (index, subscription) in (0_u32..).zip(&self.subscriptions) {
                    let mut entry = subscriptions.reborrow().get(index);
                    entry.set_instance_id(&subscription.instance_id);
                    entry.set_node_name(&subscription.node_name);
                    entry.set_node_tag(&subscription.node_tag);
                    entry.set_queue_dropped(subscription.queue_dropped);
                    let count =
                        capnp_list_len(subscription.sources.len(), "subscriptions.sources")?;
                    let mut sources = entry.init_sources(count);
                    for (index, source) in (0_u32..).zip(&subscription.sources) {
                        let mut entry = sources.reborrow().get(index);
                        entry.set_key_expr(&source.keyexpr);
                        source.name.write(entry.reborrow().init_name());
                        entry.set_from_core_node(&source.from.core_node);
                        entry.set_from_instance_id(&source.from.instance_id);
                        entry
                            .set_from_endpoint(EndpointRef::to_wire(source.from.endpoint.as_ref()));
                        entry.set_received(source.received);
                        write_rate(entry.reborrow().init_rate(), source.rate_hz);
                        entry.set_transport_lost(source.transport_lost);
                        source.delivery.write(entry.init_delivery());
                    }
                }
            }
            let count = capnp_list_len(self.unmeasured.len(), "unmeasured")?;
            let mut unmeasured = response.init_unmeasured(count);
            for (index, instance) in (0_u32..).zip(&self.unmeasured) {
                let mut entry = unmeasured.reborrow().get(index);
                entry.set_instance_id(&instance.instance_id);
                entry.set_node_name(&instance.node_name);
                entry.set_node_tag(&instance.node_tag);
                entry.set_reason(&instance.reason);
            }
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let response = reader.get_root::<topics_capnp::stack_topics_response::Reader<'_>>()?;
        let mut published = Vec::new();
        for entry in response.get_published()? {
            published.push(PublishedTopic {
                keyexpr: required_text(entry.get_key_expr()?.to_str()?, "published.key_expr")?,
                name: TopicName::read(entry.get_name()?, "published.name")?,
                instance_id: required_text(
                    entry.get_instance_id()?.to_str()?,
                    "published.instance_id",
                )?,
                node_name: required_text(entry.get_node_name()?.to_str()?, "published.node_name")?,
                node_tag: required_text(entry.get_node_tag()?.to_str()?, "published.node_tag")?,
                endpoint: read_optional_endpoint(
                    entry.get_endpoint()?.to_str()?,
                    "published.endpoint",
                )?,
                to_peer: read_optional_instance(
                    entry.get_to_core_node()?.to_str()?,
                    entry.get_to_instance_id()?.to_str()?,
                    entry.get_to_endpoint()?.to_str()?,
                    "published.to",
                )?,
                published: entry.get_published(),
                rate_hz: read_rate(entry.get_rate()?, "published.rate")?,
                check: RateCheck::read(entry.get_state()?, entry.get_declared_hz())?,
            });
        }
        let mut subscriptions = Vec::new();
        for entry in response.get_subscriptions()? {
            let mut sources = Vec::new();
            for source in entry.get_sources()? {
                sources.push(TopicSource {
                    keyexpr: required_text(
                        source.get_key_expr()?.to_str()?,
                        "subscriptions.sources.key_expr",
                    )?,
                    name: TopicName::read(source.get_name()?, "subscriptions.sources.name")?,
                    from: read_instance(
                        source.get_from_core_node()?.to_str()?,
                        source.get_from_instance_id()?.to_str()?,
                        source.get_from_endpoint()?.to_str()?,
                        "subscriptions.sources.from",
                    )?,
                    received: source.get_received(),
                    rate_hz: read_rate(source.get_rate()?, "subscriptions.sources.rate")?,
                    transport_lost: source.get_transport_lost(),
                    delivery: DeliveryLatency::read(source.get_delivery()?)?,
                });
            }
            subscriptions.push(TopicSubscription {
                instance_id: required_text(
                    entry.get_instance_id()?.to_str()?,
                    "subscriptions.instance_id",
                )?,
                node_name: required_text(
                    entry.get_node_name()?.to_str()?,
                    "subscriptions.node_name",
                )?,
                node_tag: required_text(entry.get_node_tag()?.to_str()?, "subscriptions.node_tag")?,
                queue_dropped: entry.get_queue_dropped(),
                sources,
            });
        }
        let mut unmeasured = Vec::new();
        for entry in response.get_unmeasured()? {
            unmeasured.push(UnmeasuredInstance {
                instance_id: required_text(
                    entry.get_instance_id()?.to_str()?,
                    "unmeasured.instance_id",
                )?,
                node_name: required_text(entry.get_node_name()?.to_str()?, "unmeasured.node_name")?,
                node_tag: required_text(entry.get_node_tag()?.to_str()?, "unmeasured.node_tag")?,
                reason: entry.get_reason()?.to_str()?.to_owned(),
            });
        }
        Ok(Self {
            core_node: required_text(response.get_core_node()?.to_str()?, "core_node")?,
            instance_id: required_text(response.get_instance_id()?.to_str()?, "instance_id")?,
            host_name: response.get_host_name()?.to_str()?.to_owned(),
            published,
            subscriptions,
            unmeasured,
        })
    }
}

impl crate::encoding::Wire for NodeTopicStatsRequest {
    type Root = topics_capnp::node_topic_stats_request::Owned;
}

impl crate::encoding::Wire for NodeTopicStatsResponse {
    type Root = topics_capnp::node_topic_stats_response::Owned;
}

impl crate::encoding::Wire for InstanceClockRequest {
    type Root = topics_capnp::instance_clock_request::Owned;
}

impl crate::encoding::Wire for InstanceClockResponse {
    type Root = topics_capnp::instance_clock_response::Owned;
}

impl crate::encoding::Wire for StackTopicsRequest {
    type Root = topics_capnp::stack_topics_request::Owned;
}

impl crate::encoding::Wire for StackTopicsResponse {
    type Root = topics_capnp::stack_topics_response::Owned;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding::decoding_error;

    const KEY: &str = "*/core_a/*/camera_1/topic/node/uvc_camera/v1/_/frames";

    fn rate(hz: f64) -> RateHz {
        RateHz::new(hz).expect("a rate above zero")
    }

    fn frames() -> TopicName {
        TopicName {
            owner_kind: TopicOwnerKind::Node,
            owner_name: "uvc_camera".to_string(),
            owner_tag: "v1".to_string(),
            topic: "frames".to_string(),
        }
    }

    fn stats() -> LatencyStats {
        LatencyStats {
            p50_ns: 210_000,
            p90_ns: 480_000,
            mean_ns: 260_000,
            count: 128,
        }
    }

    fn measured(hz: f64) -> MeasuredHz {
        MeasuredHz::new(hz).expect("a rate from zero up")
    }

    fn published(check: RateCheck, rate_hz: Option<MeasuredHz>) -> PublishedTopic {
        PublishedTopic {
            keyexpr: KEY.to_string(),
            name: frames(),
            instance_id: "camera_1".to_string(),
            node_name: "uvc_camera".to_string(),
            node_tag: "v1".to_string(),
            endpoint: None,
            to_peer: None,
            published: 4_200,
            rate_hz,
            check,
        }
    }

    fn source(delivery: DeliveryLatency) -> TopicSource {
        TopicSource {
            keyexpr: KEY.to_string(),
            name: frames(),
            from: ProducerRef::new("core_a", "camera_1")
                .at("rgb_cameras/alpha.wrist_left".parse().unwrap()),
            received: 4_100,
            rate_hz: Some(measured(29.5)),
            transport_lost: 7,
            delivery,
        }
    }

    fn response(published: Vec<PublishedTopic>, sources: Vec<TopicSource>) -> StackTopicsResponse {
        StackTopicsResponse {
            core_node: "core_a".to_string(),
            instance_id: "daemon-1".to_string(),
            host_name: "robot".to_string(),
            published,
            subscriptions: vec![TopicSubscription {
                instance_id: "viewer_1".to_string(),
                node_name: "viewer".to_string(),
                node_tag: "v2".to_string(),
                queue_dropped: 3,
                sources,
            }],
            unmeasured: vec![UnmeasuredInstance {
                instance_id: "arm_1".to_string(),
                node_name: "arm".to_string(),
                node_tag: "v1".to_string(),
                reason: "no answer in 2 s".to_string(),
            }],
        }
    }

    fn round_trip(response: &StackTopicsResponse) -> StackTopicsResponse {
        StackTopicsResponse::decode(&response.encode().expect("encode")).expect("decode")
    }

    #[test]
    fn a_node_request_round_trips_with_and_without_samples() {
        for delivery_samples in [false, true] {
            let request = NodeTopicStatsRequest { delivery_samples };
            let bytes = request.encode().expect("encode");
            assert_eq!(
                NodeTopicStatsRequest::decode(&bytes).expect("decode"),
                request
            );
        }
    }

    #[test]
    fn a_node_answer_round_trips_with_its_signed_delivery_times() {
        let answer = NodeTopicStatsResponse {
            taken_at_ns: 5_000_000_123,
            publishers: vec![NodePublisherStats {
                keyexpr: KEY.to_string(),
                stream_id: u64::MAX,
                published: 4_200,
            }],
            subscriptions: vec![NodeSubscriptionStats {
                keyexpr: "core_a/*/viewer_1/*/topic/node/uvc_camera/v1/*/frames".to_string(),
                queue_dropped: 3,
                sources: vec![NodeSourceStats {
                    keyexpr: KEY.to_string(),
                    stream_id: 9,
                    received: 4_100,
                    transport_lost: 7,
                    delivery_ns: vec![250, -500, i64::MAX, i64::MIN],
                }],
            }],
            wall_times: Some(AnswerWallTimes {
                received_ns: 1_700_000_000_000_000_000,
                answered_ns: u64::MAX,
            }),
        };
        let bytes = answer.encode().expect("encode");
        assert_eq!(
            NodeTopicStatsResponse::decode(&bytes).expect("decode"),
            answer
        );
    }

    #[test]
    fn an_empty_node_answer_round_trips() {
        let answer = NodeTopicStatsResponse::default();
        let bytes = answer.encode().expect("encode");
        assert_eq!(
            NodeTopicStatsResponse::decode(&bytes).expect("decode"),
            answer
        );
    }

    /// A clock that gave no time for one of the two moments gives no wall
    /// times: a time of 0 is no time.
    #[test]
    fn a_node_answer_with_a_wall_time_of_zero_has_no_wall_times() {
        for (received_ns, answered_ns) in [(0, 0), (0, 5), (5, 0)] {
            assert_eq!(AnswerWallTimes::read(received_ns, answered_ns), None);
        }
        assert_eq!(
            AnswerWallTimes::read(4, 5),
            Some(AnswerWallTimes {
                received_ns: 4,
                answered_ns: 5,
            })
        );
    }

    #[test]
    fn an_instance_clock_request_round_trips() {
        let request = InstanceClockRequest {
            instance_id: "camera_1".to_string(),
        };
        let bytes = request.encode().expect("encode");
        assert_eq!(
            InstanceClockRequest::decode(&bytes).expect("decode"),
            request
        );
    }

    #[test]
    fn each_instance_clock_answer_round_trips() {
        for answer in [
            InstanceClockResponse::NotRunning,
            InstanceClockResponse::DaemonClock,
            InstanceClockResponse::VmClock(ClockOffset {
                offset_ns: -40_000_000,
                round_trip_ns: 900_000,
            }),
            InstanceClockResponse::VmClock(ClockOffset {
                offset_ns: i64::MIN,
                round_trip_ns: u64::MAX,
            }),
            InstanceClockResponse::Unmeasured {
                reason: "no answer of the node yet".to_string(),
            },
        ] {
            let bytes = answer.encode().expect("encode");
            assert_eq!(
                InstanceClockResponse::decode(&bytes).expect("decode"),
                answer
            );
        }
    }

    #[test]
    fn a_stack_request_round_trips() {
        let bytes = StackTopicsRequest::new().encode().expect("encode");
        assert_eq!(
            StackTopicsRequest::decode(&bytes).expect("decode"),
            StackTopicsRequest
        );
    }

    #[test]
    fn each_rate_check_round_trips_with_its_declared_rate() {
        for (check, rate_hz) in [
            (RateCheck::Unchecked, Some(measured(12.5))),
            (RateCheck::Unchecked, None),
            (RateCheck::Pending(rate(100.0)), None),
            (RateCheck::OnRate(rate(100.0)), Some(measured(99.7))),
            (RateCheck::BelowRate(rate(100.0)), Some(measured(0.0))),
        ] {
            let sent = response(vec![published(check, rate_hz)], Vec::new());
            assert_eq!(round_trip(&sent), sent, "{check:?}");
        }
    }

    #[test]
    fn each_delivery_latency_round_trips() {
        for delivery in [
            DeliveryLatency::NoSample,
            DeliveryLatency::SameHost(stats()),
            DeliveryLatency::Corrected {
                stats: stats(),
                uncertainty_ns: 40_000,
            },
            DeliveryLatency::Flagged {
                note: "the clock of core_b gave no answer".to_string(),
            },
        ] {
            let sent = response(Vec::new(), vec![source(delivery.clone())]);
            assert_eq!(round_trip(&sent), sent, "{delivery:?}");
        }
    }

    #[test]
    fn a_contract_topic_round_trips_with_the_endpoint_it_is_published_at() {
        let mut topic = published(RateCheck::OnRate(rate(30.0)), Some(measured(30.0)));
        topic.endpoint = Some("rgb_cameras/alpha.wrist_left".parse().unwrap());
        let sent = response(vec![topic], Vec::new());
        assert_eq!(round_trip(&sent), sent);
    }

    #[test]
    fn a_pairing_topic_round_trips_with_the_peer_it_is_published_to() {
        let mut topic = published(RateCheck::OnRate(rate(100.0)), Some(measured(100.0)));
        topic.name = TopicName {
            owner_kind: TopicOwnerKind::Pairing,
            owner_name: "arm_link".to_string(),
            owner_tag: "v1".to_string(),
            topic: "command".to_string(),
        };
        topic.to_peer =
            Some(ProducerRef::new("core_b", "follower_1").at("leader_left_arm".parse().unwrap()));
        let sent = response(vec![topic], Vec::new());
        assert_eq!(round_trip(&sent), sent);
    }

    #[test]
    fn the_words_of_a_check_and_of_a_delivery_are_stable() {
        assert_eq!(RateCheck::Unchecked.as_str(), "unchecked");
        assert_eq!(RateCheck::Pending(rate(1.0)).as_str(), "pending");
        assert_eq!(RateCheck::OnRate(rate(1.0)).as_str(), "on-rate");
        assert_eq!(RateCheck::BelowRate(rate(1.0)).as_str(), "below-rate");
        assert!(RateCheck::BelowRate(rate(1.0)).is_below_rate());
        assert!(!RateCheck::OnRate(rate(1.0)).is_below_rate());
        assert_eq!(RateCheck::Unchecked.declared(), None);
        assert_eq!(RateCheck::Pending(rate(5.0)).declared(), Some(rate(5.0)));

        assert_eq!(DeliveryLatency::NoSample.confidence(), "no-sample");
        assert_eq!(DeliveryLatency::SameHost(stats()).confidence(), "same-host");
        let corrected = DeliveryLatency::Corrected {
            stats: stats(),
            uncertainty_ns: 1,
        };
        assert_eq!(corrected.confidence(), "corrected");
        assert_eq!(corrected.stats(), Some(stats()));
        let flagged = DeliveryLatency::Flagged {
            note: "skew".to_string(),
        };
        assert_eq!(flagged.confidence(), "flagged");
        assert_eq!(flagged.stats(), None);

        assert_eq!(frames().to_string(), "frames");
        let of = |owner_kind, owner_name: &str, topic: &str| TopicName {
            owner_kind,
            owner_name: owner_name.to_string(),
            owner_tag: "v1".to_string(),
            topic: topic.to_string(),
        };
        assert_eq!(
            of(TopicOwnerKind::Contract, "arm", "state").to_string(),
            "state (contract arm:v1)"
        );
        assert_eq!(
            of(TopicOwnerKind::Pairing, "arm_link", "command").to_string(),
            "command (pairing arm_link:v1)"
        );
        assert_eq!(TopicOwnerKind::Node.as_str(), "node");
        assert_eq!(TopicOwnerKind::Contract.as_str(), "contract");
        assert_eq!(TopicOwnerKind::Pairing.as_str(), "pairing");
    }

    /// Encodes `response`, then rewrites its first published topic on the
    /// wire with `edit`: a message a peer of another build could send.
    fn with_published_edited(
        response: &StackTopicsResponse,
        edit: impl FnOnce(topics_capnp::published_topic::Builder<'_>),
    ) -> Payload {
        let bytes = response.encode().expect("encode");
        let reader = decode_message(&bytes).expect("decode");
        let mut builder = Builder::new_default();
        builder
            .set_root(
                reader
                    .get_root::<topics_capnp::stack_topics_response::Reader<'_>>()
                    .expect("root"),
            )
            .expect("copy");
        {
            let root = builder
                .get_root::<topics_capnp::stack_topics_response::Builder<'_>>()
                .expect("root");
            edit(root.get_published().expect("published").get(0));
        }
        encode_message(&builder).expect("encode")
    }

    #[test]
    fn a_checked_state_with_no_declared_rate_is_refused() {
        let sent = response(
            vec![published(
                RateCheck::OnRate(rate(100.0)),
                Some(measured(99.0)),
            )],
            Vec::new(),
        );
        let bytes = with_published_edited(&sent, |mut topic| topic.set_declared_hz(0.0));
        let message = decoding_error(StackTopicsResponse::decode(&bytes));
        assert!(
            message.contains("the declared rate of a checked topic"),
            "{message}"
        );
    }

    #[test]
    fn an_unchecked_state_with_a_declared_rate_is_refused() {
        let sent = response(vec![published(RateCheck::Unchecked, None)], Vec::new());
        let bytes = with_published_edited(&sent, |mut topic| topic.set_declared_hz(30.0));
        let message = decoding_error(StackTopicsResponse::decode(&bytes));
        assert!(message.contains("is not unchecked"), "{message}");
    }

    #[test]
    fn a_known_rate_that_is_no_rate_is_refused() {
        let sent = response(
            vec![published(RateCheck::Unchecked, Some(measured(1.0)))],
            Vec::new(),
        );
        for hz in [-1.0, f64::NAN, f64::INFINITY] {
            let bytes = with_published_edited(&sent, |topic| {
                topic.init_rate().set_hz(hz);
            });
            // `init_rate` clears `known`, so the rate is unknown and reads back as none.
            let decoded = StackTopicsResponse::decode(&bytes).expect("decode");
            assert_eq!(decoded.published[0].rate_hz, None, "{hz}");
            let bytes = with_published_edited(&sent, |topic| {
                let mut rate = topic.init_rate();
                rate.set_known(true);
                rate.set_hz(hz);
            });
            let message = decoding_error(StackTopicsResponse::decode(&bytes));
            assert!(
                message.contains("`published.rate`: a measured rate is"),
                "{hz}: {message}"
            );
        }
    }

    #[test]
    fn a_pairing_peer_named_by_half_is_refused() {
        let sent = response(vec![published(RateCheck::Unchecked, None)], Vec::new());
        let bytes = with_published_edited(&sent, |mut topic| topic.set_to_core_node("core_b"));
        let message = decoding_error(StackTopicsResponse::decode(&bytes));
        assert!(message.contains("published.to_instance_id"), "{message}");
    }
}
