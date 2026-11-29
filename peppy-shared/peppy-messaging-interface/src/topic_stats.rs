//! What a session measures of the topics it publishes and subscribes to.
//!
//! Each message of a topic carries a [`TopicAttachment`]: the stream of its
//! publisher, its sequence number in that stream, and the wall time at which
//! its publisher sent it. A [`PublishStream`] numbers and counts the messages
//! one session puts on one publish key. A [`SubscriptionMeter`] reads the
//! attachment of each message a subscription receives and keeps, for each
//! publish key the messages come from, how many arrived, how many the
//! transport lost, and the delivery time of the newest ones.
//!
//! The measurement runs for every topic at all times. One message costs its
//! publisher one lock with no other holder, one clock read and one counter,
//! and its subscriber one clock read, one lock and one write into a ring of
//! a fixed size. Neither side allocates for a message of a publish key it
//! already knows.
//!
//! [`TopicMeters`] is the list of the streams and the meters of one session,
//! which [`TopicMeters::snapshot`] reads at any time.

use crate::subscription_buffer::SubscriptionSink;
use crate::wire::zenoh_format::TopicAttachment;
use config::node::TopicRetention;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

/// How many delivery times a subscription keeps for each publish key it
/// receives from: the newest ones.
pub const DELIVERY_RING_CAPACITY: usize = 128;

/// How many publish keys one subscription measures at once. A subscription
/// that receives from more keeps the ones it heard from last.
pub const MAX_MEASURED_SOURCES: usize = 64;

/// The wall clock a session stamps and times its messages with: the time in
/// nanoseconds since the Unix epoch, or `0` when the clock has none to give. A
/// message stamped `0` has no send time.
#[derive(Clone)]
pub(crate) struct WallClock(Arc<dyn Fn() -> u64 + Send + Sync>);

impl WallClock {
    /// The clock of the system, which gives `0` while it is set before the
    /// epoch.
    fn system() -> Self {
        Self(Arc::new(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, config::duration::saturating_nanos)
        }))
    }

    fn now_ns(&self) -> u64 {
        (self.0)()
    }
}

impl std::fmt::Debug for WallClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WallClock")
    }
}

/// The messages one session publishes on one key, numbered in the order it
/// puts them on the wire.
#[derive(Debug)]
pub(crate) struct PublishStream {
    stream_id: u64,
    /// Held across each put: a message takes its sequence number and goes out
    /// before the next one starts, so the numbers of a stream arrive in
    /// order. An async lock: a put that waits holds it across its await and
    /// leaves the worker thread to other tasks.
    put_order: tokio::sync::Mutex<()>,
    /// The messages the stream put on the wire, which is also the sequence
    /// number of its next message.
    published: AtomicU64,
    clock: WallClock,
}

impl PublishStream {
    /// A new stream, with an id of its own, that stamps its messages with
    /// `clock`.
    fn new(clock: WallClock) -> Self {
        Self {
            stream_id: rand::random(),
            put_order: tokio::sync::Mutex::default(),
            published: AtomicU64::new(0),
            clock,
        }
    }

    /// Publishes the next message of the stream through `put`, which sends it
    /// with the attachment it receives. A message `put` fails to send takes no
    /// sequence number, so the next one does not look like a loss.
    pub(crate) async fn publish<E>(
        &self,
        is_primary: bool,
        put: impl AsyncFnOnce(TopicAttachment) -> Result<(), E>,
    ) -> Result<(), E> {
        let _in_order = self.put_order.lock().await;
        let seq = self.published.load(Ordering::Relaxed);
        put(TopicAttachment {
            is_primary,
            stream_id: self.stream_id,
            seq,
            send_wall_ns: self.clock.now_ns(),
        })
        .await?;
        self.published.store(seq + 1, Ordering::Relaxed);
        Ok(())
    }

    fn stats(&self, keyexpr: &str) -> PublisherStats {
        PublisherStats {
            keyexpr: keyexpr.to_string(),
            stream_id: self.stream_id,
            published: self.published.load(Ordering::Relaxed),
        }
    }
}

/// What a subscription measures of the messages it receives.
#[derive(Debug)]
pub(crate) struct SubscriptionMeter {
    keyexpr: String,
    /// The wall time at which a subscription that replays retained messages
    /// was declared. A message sent before it waited in its publisher, so it
    /// gives no delivery time.
    replays_sent_before_ns: Option<u64>,
    /// The unread messages the queue of the subscription dropped.
    queue_dropped: Arc<AtomicU64>,
    sources: Mutex<Sources>,
}

impl SubscriptionMeter {
    fn new(
        keyexpr: &str,
        replays_sent_before_ns: Option<u64>,
        queue_dropped: Arc<AtomicU64>,
    ) -> Self {
        Self {
            keyexpr: keyexpr.to_string(),
            replays_sent_before_ns,
            queue_dropped,
            sources: Mutex::default(),
        }
    }

    /// Counts one message that arrived on `source_keyexpr` at `recv_wall_ns`.
    pub(crate) fn record(
        &self,
        source_keyexpr: &str,
        attachment: &TopicAttachment,
        recv_wall_ns: u64,
    ) {
        let delivery_ns = self.delivery_ns(attachment.send_wall_ns, recv_wall_ns);
        let mut sources = self.lock_sources();
        sources.arrivals += 1;
        let arrival = sources.arrivals;
        if let Some(source) = sources.by_keyexpr.get_mut(source_keyexpr) {
            source.take(attachment, delivery_ns, arrival);
            return;
        }
        sources.make_room_for_one();
        sources.by_keyexpr.insert(
            source_keyexpr.into(),
            SourceMeter::starting_at(attachment, delivery_ns, arrival),
        );
    }

    /// How long the message took from its publisher's stamp to its arrival,
    /// on the two wall clocks as they are: negative when the publisher's
    /// clock leads. `None` for a message with no send time, one that arrived
    /// with no time to compare, and a replay of a retained message.
    fn delivery_ns(&self, send_wall_ns: u64, recv_wall_ns: u64) -> Option<i64> {
        if send_wall_ns == 0 || recv_wall_ns == 0 {
            return None;
        }
        if self
            .replays_sent_before_ns
            .is_some_and(|declared| send_wall_ns < declared)
        {
            return None;
        }
        i64::try_from(i128::from(recv_wall_ns) - i128::from(send_wall_ns)).ok()
    }

    fn lock_sources(&self) -> MutexGuard<'_, Sources> {
        self.sources.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stats(&self, samples: DeliverySamples) -> SubscriptionStats {
        let sources = self.lock_sources();
        let mut sources: Vec<SourceStats> = sources
            .by_keyexpr
            .iter()
            .map(|(keyexpr, source)| source.stats(keyexpr, samples))
            .collect();
        sources.sort_by(|a, b| a.keyexpr.cmp(&b.keyexpr));
        SubscriptionStats {
            keyexpr: self.keyexpr.clone(),
            queue_dropped: self.queue_dropped.load(Ordering::Relaxed),
            sources,
        }
    }
}

/// Whether a subscription is one a session measures.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Measured {
    /// A topic subscription. `drops_secondary` is whether it keeps only the
    /// primary publish of a message its publisher sent under several
    /// `link_ids`.
    Topic { drops_secondary: bool },
    /// A goal's feedback stream, which is not a topic.
    Feedback,
}

/// What a subscription does with each message before it queues it: whether
/// it takes the message, and what it measures of it.
#[derive(Debug, Clone)]
pub(crate) struct Intake {
    /// Whether the subscription keeps only the primary publish of a message
    /// its publisher sent under several `link_ids`.
    drops_secondary: bool,
    /// The meter of a topic subscription, and the clock that gives the time
    /// at which each message arrives. A goal's feedback stream is not a topic
    /// and has none.
    meter: Option<(Arc<SubscriptionMeter>, WallClock)>,
}

impl Intake {
    /// The intake of a topic subscription, measured by `meter` on `clock`.
    fn of_topic(drops_secondary: bool, meter: Arc<SubscriptionMeter>, clock: WallClock) -> Self {
        Self {
            drops_secondary,
            meter: Some((meter, clock)),
        }
    }

    /// The intake of a goal's feedback stream, which takes every message and
    /// measures none.
    fn of_feedback() -> Self {
        Self {
            drops_secondary: false,
            meter: None,
        }
    }

    /// Whether the subscription takes the message that arrived on
    /// `source_keyexpr` with `attachment`, which it counts when it does. A
    /// message with no attachment comes from another publisher than a peppy
    /// session: it is taken, as a publish without the marker is not a
    /// secondary, and nothing of it is measured.
    pub(crate) fn takes(&self, source_keyexpr: &str, attachment: Option<&TopicAttachment>) -> bool {
        let Some(attachment) = attachment else {
            return true;
        };
        if self.drops_secondary && !attachment.is_primary {
            return false;
        }
        if let Some((meter, clock)) = &self.meter {
            meter.record(source_keyexpr, attachment, clock.now_ns());
        }
        true
    }
}

/// The publish keys one subscription measures.
#[derive(Debug, Default)]
struct Sources {
    by_keyexpr: HashMap<Box<str>, SourceMeter>,
    /// The messages the subscription counted, which orders the sources by
    /// their last message.
    arrivals: u64,
}

impl Sources {
    /// Forgets the source heard from the longest ago when the subscription
    /// measures [`MAX_MEASURED_SOURCES`] already.
    fn make_room_for_one(&mut self) {
        if self.by_keyexpr.len() < MAX_MEASURED_SOURCES {
            return;
        }
        let Some(oldest) = self
            .by_keyexpr
            .iter()
            .min_by_key(|(_, source)| source.last_arrival)
            .map(|(keyexpr, _)| keyexpr.clone())
        else {
            return;
        };
        self.by_keyexpr.remove(&oldest);
    }
}

/// What a subscription measures of the messages of one publish key.
#[derive(Debug)]
struct SourceMeter {
    /// The stream of the last message. A publisher that starts again has a
    /// new one.
    stream_id: u64,
    /// The sequence number the next message of the stream has when the
    /// transport lost none.
    expected_seq: u64,
    received: u64,
    transport_lost: u64,
    deliveries: DeliveryRing,
    /// [`Sources::arrivals`] at the last message.
    last_arrival: u64,
}

impl SourceMeter {
    /// The meter of a source whose first message the subscription received is
    /// `attachment`'s. The messages its stream sent before are not lost: the
    /// subscription joined late, or the message is a replay of a retained one.
    fn starting_at(attachment: &TopicAttachment, delivery_ns: Option<i64>, arrival: u64) -> Self {
        let mut source = Self {
            stream_id: attachment.stream_id,
            expected_seq: attachment.seq.saturating_add(1),
            received: 1,
            transport_lost: 0,
            deliveries: DeliveryRing::default(),
            last_arrival: arrival,
        };
        source.deliveries.push_some(delivery_ns);
        source
    }

    fn take(&mut self, attachment: &TopicAttachment, delivery_ns: Option<i64>, arrival: u64) {
        self.received += 1;
        self.last_arrival = arrival;
        self.deliveries.push_some(delivery_ns);
        if attachment.stream_id != self.stream_id {
            // The publisher started a new stream, which this message begins.
            self.stream_id = attachment.stream_id;
            self.expected_seq = attachment.seq.saturating_add(1);
            return;
        }
        // A message older than the expected one is a duplicate or arrives
        // late: it changes no count of lost messages.
        let Some(missing) = attachment.seq.checked_sub(self.expected_seq) else {
            return;
        };
        self.transport_lost += missing;
        self.expected_seq = attachment.seq.saturating_add(1);
    }

    fn stats(&self, keyexpr: &str, samples: DeliverySamples) -> SourceStats {
        SourceStats {
            keyexpr: keyexpr.to_string(),
            stream_id: self.stream_id,
            received: self.received,
            transport_lost: self.transport_lost,
            delivery_ns: match samples {
                DeliverySamples::Included => self.deliveries.oldest_first(),
                DeliverySamples::Omitted => Vec::new(),
            },
        }
    }
}

/// The newest [`DELIVERY_RING_CAPACITY`] delivery times of one source.
#[derive(Debug)]
struct DeliveryRing {
    deliveries_ns: [i64; DELIVERY_RING_CAPACITY],
    len: usize,
    /// Where the next delivery time goes.
    next: usize,
}

impl Default for DeliveryRing {
    fn default() -> Self {
        Self {
            deliveries_ns: [0; DELIVERY_RING_CAPACITY],
            len: 0,
            next: 0,
        }
    }
}

impl DeliveryRing {
    fn push_some(&mut self, delivery_ns: Option<i64>) {
        let Some(delivery_ns) = delivery_ns else {
            return;
        };
        self.deliveries_ns[self.next] = delivery_ns;
        self.next = (self.next + 1) % DELIVERY_RING_CAPACITY;
        self.len = (self.len + 1).min(DELIVERY_RING_CAPACITY);
    }

    fn oldest_first(&self) -> Vec<i64> {
        let (newer, older) = self.deliveries_ns.split_at(self.next);
        if self.len < DELIVERY_RING_CAPACITY {
            return newer.to_vec();
        }
        [older, newer].concat()
    }
}

/// Whether a snapshot holds the delivery times of each source, which are the
/// larger part of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliverySamples {
    Included,
    Omitted,
}

/// What a session measured of its topics at one moment.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TopicStatsSnapshot {
    /// One entry for each key the session publishes on, in the order of the
    /// keys.
    pub publishers: Vec<PublisherStats>,
    /// One entry for each subscription of the session, in the order of their
    /// key expressions.
    pub subscriptions: Vec<SubscriptionStats>,
}

/// What a session measured of the messages it publishes on one key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublisherStats {
    /// The publish key expression.
    pub keyexpr: String,
    /// The stream the messages belong to. A session that declares the key
    /// again after it dropped every publisher of it starts a new stream.
    pub stream_id: u64,
    /// The messages the stream put on the wire.
    pub published: u64,
}

/// What a session measured of one of its subscriptions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionStats {
    /// The key expression the subscription was declared with.
    pub keyexpr: String,
    /// The unread messages a keep-latest queue dropped because its reader was
    /// behind. Always `0` for a subscription that waits for its reader.
    pub queue_dropped: u64,
    /// One entry for each publish key the subscription received from, in the
    /// order of the keys.
    pub sources: Vec<SourceStats>,
}

/// What a subscription measured of the messages of one publish key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceStats {
    /// The publish key expression the messages arrived on.
    pub keyexpr: String,
    /// The stream of the last message.
    pub stream_id: u64,
    /// The messages that arrived.
    pub received: u64,
    /// The messages the publisher sent and the transport did not deliver,
    /// counted from the gaps in the sequence numbers.
    pub transport_lost: u64,
    /// The newest delivery times, oldest first, in nanoseconds: the wall time
    /// at which the message arrived less the wall time its publisher stamped.
    /// The two clocks are read as they are, so a value is negative when the
    /// publisher's clock leads. Empty when the snapshot omits the samples.
    pub delivery_ns: Vec<i64>,
}

/// The streams and the subscription meters of one session. Cloning it shares
/// the same list.
#[derive(Debug, Clone)]
pub struct TopicMeters {
    listed: Arc<Mutex<Listed>>,
    clock: WallClock,
}

impl Default for TopicMeters {
    fn default() -> Self {
        Self::on_clock(WallClock::system())
    }
}

#[derive(Debug, Default)]
struct Listed {
    streams: HashMap<String, ListedStream>,
    subscriptions: Vec<Weak<SubscriptionMeter>>,
}

/// The streams, each with its publish key, and the meters that measure at one
/// moment.
struct Live {
    streams: Vec<(String, Arc<PublishStream>)>,
    meters: Vec<Arc<SubscriptionMeter>>,
}

/// How the list keeps the stream of one publish key.
#[derive(Debug)]
enum ListedStream {
    /// The publishers declared on the key hold the stream, which leaves the
    /// list with the last of them.
    Declared(Weak<PublishStream>),
    /// The session published on the key with no publisher, so the list holds
    /// the stream until the session ends.
    Kept(Arc<PublishStream>),
}

impl ListedStream {
    fn stream(&self) -> Option<Arc<PublishStream>> {
        match self {
            Self::Declared(stream) => stream.upgrade(),
            Self::Kept(stream) => Some(Arc::clone(stream)),
        }
    }
}

impl TopicMeters {
    fn on_clock(clock: WallClock) -> Self {
        Self {
            listed: Arc::default(),
            clock,
        }
    }

    /// Meters that read `now_ns` for the wall time, for a test that sets the
    /// time of each message.
    #[cfg(test)]
    pub(crate) fn on_test_clock(now_ns: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        Self::on_clock(WallClock(Arc::new(now_ns)))
    }

    /// A stream no snapshot lists: the stream of a publisher that is not a
    /// topic's.
    pub(crate) fn unlisted_stream(&self) -> Arc<PublishStream> {
        Arc::new(PublishStream::new(self.clock.clone()))
    }

    /// The stream of a publisher declared on `keyexpr`, which every publisher
    /// of the key shares while one of them lives.
    pub(crate) fn declared_stream(&self, keyexpr: &str) -> Arc<PublishStream> {
        let mut listed = self.lock();
        if let Some(stream) = listed.streams.get(keyexpr).and_then(ListedStream::stream) {
            return stream;
        }
        let stream = self.unlisted_stream();
        listed.streams.insert(
            keyexpr.to_string(),
            ListedStream::Declared(Arc::downgrade(&stream)),
        );
        stream
    }

    /// The stream of the messages the session publishes on `keyexpr` with no
    /// declared publisher.
    pub(crate) fn kept_stream(&self, keyexpr: &str) -> Arc<PublishStream> {
        let mut listed = self.lock();
        if let Some(stream) = listed.streams.get(keyexpr).and_then(ListedStream::stream) {
            return stream;
        }
        let stream = self.unlisted_stream();
        listed
            .streams
            .insert(keyexpr.to_string(), ListedStream::Kept(Arc::clone(&stream)));
        stream
    }

    /// The intake of the subscription a session declares now on `keyexpr`,
    /// which fills `sink`. A topic subscription gets a meter the list holds
    /// until the subscription drops it.
    pub(crate) fn intake(
        &self,
        keyexpr: &str,
        measured: Measured,
        retention: TopicRetention,
        sink: &SubscriptionSink,
    ) -> Intake {
        let Measured::Topic { drops_secondary } = measured else {
            return Intake::of_feedback();
        };
        // A message sent before this moment waited in its publisher, so the
        // meter takes it as a replay of a retained message.
        let replays_sent_before_ns = match retention {
            TopicRetention::Latest { .. } => Some(self.clock.now_ns()),
            TopicRetention::LiveOnly => None,
        };
        let meter = self.subscription_meter(keyexpr, replays_sent_before_ns, sink.dropped_count());
        Intake::of_topic(drops_secondary, meter, self.clock.clone())
    }

    /// The meter of a topic subscription declared on `keyexpr`, listed until
    /// the subscription drops it. `replays_sent_before_ns` is the wall time
    /// of the declaration when the subscription replays retained messages.
    /// `queue_dropped` counts the unread messages its queue drops.
    fn subscription_meter(
        &self,
        keyexpr: &str,
        replays_sent_before_ns: Option<u64>,
        queue_dropped: Arc<AtomicU64>,
    ) -> Arc<SubscriptionMeter> {
        let meter = Arc::new(SubscriptionMeter::new(
            keyexpr,
            replays_sent_before_ns,
            queue_dropped,
        ));
        let mut listed = self.lock();
        listed
            .subscriptions
            .retain(|listed| listed.strong_count() > 0);
        listed.subscriptions.push(Arc::downgrade(&meter));
        meter
    }

    /// Forgets every stream and every meter, as a session does when it starts
    /// and when it stops.
    pub(crate) fn clear(&self) {
        let mut listed = self.lock();
        listed.streams.clear();
        listed.subscriptions.clear();
    }

    /// What the session measured up to now. The streams no publisher holds
    /// any more and the subscriptions that were dropped are not in it.
    pub fn snapshot(&self, samples: DeliverySamples) -> TopicStatsSnapshot {
        let live = self.live();
        let mut publishers: Vec<PublisherStats> = live
            .streams
            .iter()
            .map(|(keyexpr, stream)| stream.stats(keyexpr))
            .collect();
        publishers.sort_by(|a, b| a.keyexpr.cmp(&b.keyexpr));
        let mut subscriptions: Vec<SubscriptionStats> = live
            .meters
            .iter()
            .map(|meter| meter.stats(samples))
            .collect();
        subscriptions.sort_by(|a, b| a.keyexpr.cmp(&b.keyexpr));
        TopicStatsSnapshot {
            publishers,
            subscriptions,
        }
    }

    /// The streams and the meters that still measure, after the list forgot
    /// the others. The list is unlocked before a meter is read, so a snapshot
    /// holds up no declaration.
    fn live(&self) -> Live {
        let mut listed = self.lock();
        listed.streams.retain(|_, stream| stream.stream().is_some());
        listed
            .subscriptions
            .retain(|meter| meter.strong_count() > 0);
        let streams = listed
            .streams
            .iter()
            .filter_map(|(keyexpr, stream)| Some((keyexpr.clone(), stream.stream()?)))
            .collect();
        let meters = listed
            .subscriptions
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        Live { streams, meters }
    }

    fn lock(&self) -> MutexGuard<'_, Listed> {
        self.listed.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "*/core/*/producer/topic/node/camera/v1/_/frames";
    const OTHER_SOURCE: &str = "*/core/*/other/topic/node/camera/v1/_/frames";
    const SUBSCRIPTION: &str = "core/*/consumer/*/topic/node/camera/v1/*/frames";
    /// A wall time well after the epoch, so no test time is the `0` of a
    /// message with no send time.
    const T0: u64 = 1_000_000_000;

    fn attachment(stream_id: u64, seq: u64, send_wall_ns: u64) -> TopicAttachment {
        TopicAttachment {
            is_primary: true,
            stream_id,
            seq,
            send_wall_ns,
        }
    }

    fn live_meter() -> SubscriptionMeter {
        SubscriptionMeter::new(SUBSCRIPTION, None, Arc::default())
    }

    /// Records the sequence numbers `seqs` of stream `stream_id` from
    /// [`SOURCE`], each delivered in 5 ns.
    fn record_seqs(meter: &SubscriptionMeter, stream_id: u64, seqs: impl IntoIterator<Item = u64>) {
        for seq in seqs {
            meter.record(SOURCE, &attachment(stream_id, seq, T0), T0 + 5);
        }
    }

    fn only_source(meter: &SubscriptionMeter) -> SourceStats {
        let mut sources = meter.stats(DeliverySamples::Included).sources;
        assert_eq!(sources.len(), 1, "one source: {sources:?}");
        sources.remove(0)
    }

    #[test]
    fn messages_in_order_lose_nothing() {
        let meter = live_meter();
        record_seqs(&meter, 7, 0..4);
        let source = only_source(&meter);
        assert_eq!(source.keyexpr, SOURCE);
        assert_eq!(source.stream_id, 7);
        assert_eq!(source.received, 4);
        assert_eq!(source.transport_lost, 0);
    }

    #[test]
    fn a_gap_in_the_sequence_counts_each_missing_message() {
        let meter = live_meter();
        record_seqs(&meter, 7, [0, 1, 5, 6, 9]);
        let source = only_source(&meter);
        assert_eq!(source.received, 5);
        assert_eq!(source.transport_lost, 3 + 2);
    }

    /// A subscription that joins a stream late, or that first receives a
    /// replay of a retained message, counts nothing the stream sent before.
    #[test]
    fn the_first_message_of_a_source_is_its_baseline() {
        let meter = live_meter();
        record_seqs(&meter, 7, [400, 401, 402]);
        let source = only_source(&meter);
        assert_eq!(source.received, 3);
        assert_eq!(source.transport_lost, 0);
    }

    #[test]
    fn a_new_stream_starts_a_new_baseline() {
        let meter = live_meter();
        record_seqs(&meter, 7, [10, 11]);
        // The publisher started again: its sequence restarts under a new id.
        record_seqs(&meter, 8, [0, 1, 3]);
        let source = only_source(&meter);
        assert_eq!(source.stream_id, 8);
        assert_eq!(source.received, 5, "the counts run on over the new stream");
        assert_eq!(
            source.transport_lost, 1,
            "only the gap inside the new stream"
        );
    }

    #[test]
    fn an_old_sequence_number_changes_no_loss() {
        let meter = live_meter();
        record_seqs(&meter, 7, [0, 1, 4]);
        // A duplicate, and a message that arrives after the gap it left.
        record_seqs(&meter, 7, [1, 2]);
        let source = only_source(&meter);
        assert_eq!(source.received, 5);
        assert_eq!(source.transport_lost, 2);
        // The next message in order is still the one after the newest.
        record_seqs(&meter, 7, [5]);
        assert_eq!(only_source(&meter).transport_lost, 2);
    }

    #[test]
    fn each_source_has_counts_of_its_own() {
        let meter = live_meter();
        record_seqs(&meter, 7, [0, 2]);
        meter.record(OTHER_SOURCE, &attachment(9, 50, T0), T0 + 1);
        let sources = meter.stats(DeliverySamples::Included).sources;
        let by_key: Vec<(&str, u64, u64)> = sources
            .iter()
            .map(|source| {
                (
                    source.keyexpr.as_str(),
                    source.received,
                    source.transport_lost,
                )
            })
            .collect();
        assert_eq!(by_key, vec![(OTHER_SOURCE, 1, 0), (SOURCE, 2, 1)]);
    }

    #[test]
    fn a_delivery_time_is_the_arrival_less_the_stamp_on_the_clocks_as_they_are() {
        let meter = live_meter();
        meter.record(SOURCE, &attachment(7, 0, T0), T0 + 250);
        // The publisher's clock leads the subscriber's.
        meter.record(SOURCE, &attachment(7, 1, T0 + 900), T0 + 400);
        assert_eq!(only_source(&meter).delivery_ns, vec![250, -500]);
    }

    #[test]
    fn a_message_with_no_time_to_compare_gives_no_delivery_time() {
        let meter = live_meter();
        meter.record(SOURCE, &attachment(7, 0, 0), T0);
        meter.record(SOURCE, &attachment(7, 1, T0), 0);
        let source = only_source(&meter);
        assert_eq!(source.received, 2);
        assert_eq!(source.delivery_ns, Vec::<i64>::new());
    }

    #[test]
    fn a_replay_of_a_retained_message_gives_no_delivery_time() {
        let declared = T0 + 1_000;
        let meter = SubscriptionMeter::new(SUBSCRIPTION, Some(declared), Arc::default());
        // Sent before the subscription existed, replayed at its declaration.
        meter.record(SOURCE, &attachment(7, 3, T0), declared + 10);
        // Sent after it: a live message.
        meter.record(SOURCE, &attachment(7, 4, declared + 20), declared + 50);
        let source = only_source(&meter);
        assert_eq!(source.received, 2);
        assert_eq!(source.transport_lost, 0);
        assert_eq!(source.delivery_ns, vec![30]);
    }

    #[test]
    fn the_ring_keeps_the_newest_delivery_times_oldest_first() {
        let meter = live_meter();
        let total = DELIVERY_RING_CAPACITY as u64 + 3;
        for seq in 0..total {
            meter.record(SOURCE, &attachment(7, seq, T0), T0 + seq);
        }
        let deliveries = only_source(&meter).delivery_ns;
        let expected: Vec<i64> = (3..total).map(u64::cast_signed).collect();
        assert_eq!(deliveries, expected);
    }

    #[test]
    fn a_snapshot_without_samples_keeps_the_counts() {
        let meter = live_meter();
        record_seqs(&meter, 7, [0, 2]);
        let source = meter.stats(DeliverySamples::Omitted).sources.remove(0);
        assert_eq!((source.received, source.transport_lost), (2, 1));
        assert_eq!(source.delivery_ns, Vec::<i64>::new());
    }

    #[test]
    fn a_subscription_past_its_sources_forgets_the_one_heard_from_longest_ago() {
        let meter = live_meter();
        let source_key = |index: usize| format!("*/core/*/producer-{index}/topic/node/n/v1/_/t");
        for index in 0..MAX_MEASURED_SOURCES {
            meter.record(&source_key(index), &attachment(1, 0, T0), T0 + 1);
        }
        // Source 0 is heard from again, so source 1 is now the oldest.
        meter.record(&source_key(0), &attachment(1, 1, T0), T0 + 1);
        meter.record(
            &source_key(MAX_MEASURED_SOURCES),
            &attachment(1, 0, T0),
            T0 + 1,
        );
        let keys: Vec<String> = meter
            .stats(DeliverySamples::Omitted)
            .sources
            .into_iter()
            .map(|source| source.keyexpr)
            .collect();
        assert_eq!(keys.len(), MAX_MEASURED_SOURCES);
        assert!(keys.contains(&source_key(0)));
        assert!(!keys.contains(&source_key(1)), "the oldest source is gone");
        assert!(keys.contains(&source_key(MAX_MEASURED_SOURCES)));
    }

    #[test]
    fn a_subscription_reports_the_drops_of_its_queue() {
        let queue_dropped = Arc::new(AtomicU64::new(0));
        let meter = SubscriptionMeter::new(SUBSCRIPTION, None, Arc::clone(&queue_dropped));
        queue_dropped.store(4, Ordering::Relaxed);
        let stats = meter.stats(DeliverySamples::Omitted);
        assert_eq!(stats.keyexpr, SUBSCRIPTION);
        assert_eq!(stats.queue_dropped, 4);
    }

    fn secondary(seq: u64) -> TopicAttachment {
        TopicAttachment {
            is_primary: false,
            ..attachment(7, seq, T0)
        }
    }

    /// A clock that stands at [`T0`].
    fn fixed_clock() -> WallClock {
        WallClock(Arc::new(|| T0))
    }

    /// A stream on a clock that stands at [`T0`].
    fn stream() -> PublishStream {
        PublishStream::new(fixed_clock())
    }

    #[test]
    fn an_intake_that_keeps_primaries_drops_a_secondary_and_counts_nothing_of_it() {
        let meter = Arc::new(live_meter());
        let intake = Intake::of_topic(true, Arc::clone(&meter), fixed_clock());
        assert!(intake.takes(SOURCE, Some(&attachment(7, 0, T0))));
        assert!(!intake.takes(OTHER_SOURCE, Some(&secondary(0))));
        let source = only_source(&meter);
        assert_eq!((source.keyexpr.as_str(), source.received), (SOURCE, 1));
    }

    #[test]
    fn an_intake_pinned_to_one_link_takes_a_secondary() {
        let meter = Arc::new(live_meter());
        let intake = Intake::of_topic(false, Arc::clone(&meter), fixed_clock());
        assert!(intake.takes(SOURCE, Some(&secondary(0))));
        assert_eq!(only_source(&meter).received, 1);
    }

    /// A publish that carries no attachment must not make a wildcard
    /// subscriber drop every message: the failure mode is "duplicates", not
    /// "silence".
    #[test]
    fn an_intake_takes_a_message_with_no_attachment_and_measures_nothing() {
        let meter = Arc::new(live_meter());
        let intake = Intake::of_topic(true, Arc::clone(&meter), fixed_clock());
        assert!(intake.takes(SOURCE, None));
        assert_eq!(meter.stats(DeliverySamples::Included).sources, Vec::new());
    }

    #[test]
    fn a_feedback_intake_takes_every_message() {
        let intake = Intake::of_feedback();
        assert!(intake.takes(SOURCE, Some(&secondary(0))));
        assert!(intake.takes(SOURCE, None));
    }

    /// Publishes one message of `stream` and returns its attachment.
    async fn publish_one(stream: &PublishStream) -> TopicAttachment {
        let mut sent = None;
        stream
            .publish(true, async |attachment| {
                sent = Some(attachment);
                Ok::<(), ()>(())
            })
            .await
            .expect("the put succeeds");
        sent.expect("the put received an attachment")
    }

    #[tokio::test]
    async fn a_stream_numbers_its_messages_from_zero() {
        let stream = stream();
        let first = publish_one(&stream).await;
        let second = publish_one(&stream).await;
        assert_eq!((first.seq, second.seq), (0, 1));
        assert_eq!(first.stream_id, second.stream_id);
        assert!(first.is_primary);
        assert_eq!(first.send_wall_ns, T0, "the message carries its send time");
        assert_eq!(stream.stats(SOURCE).published, 2);
    }

    #[tokio::test]
    async fn a_failed_put_takes_no_sequence_number() {
        let stream = stream();
        let failed = stream
            .publish(true, async |_| Err::<(), &str>("no route"))
            .await;
        assert_eq!(failed, Err("no route"));
        assert_eq!(stream.stats(SOURCE).published, 0);
        assert_eq!(publish_one(&stream).await.seq, 0);
    }

    #[tokio::test]
    async fn the_marker_of_a_secondary_publish_rides_on_its_attachment() {
        let stream = stream();
        let mut sent = None;
        stream
            .publish(false, async |attachment| {
                sent = Some(attachment);
                Ok::<(), ()>(())
            })
            .await
            .expect("the put succeeds");
        assert!(!sent.expect("an attachment").is_primary);
    }

    #[tokio::test]
    async fn the_publishers_of_one_key_share_one_stream() {
        let meters = TopicMeters::default();
        let first = meters.declared_stream(SOURCE);
        let second = meters.declared_stream(SOURCE);
        assert!(Arc::ptr_eq(&first, &second));
        publish_one(&first).await;
        publish_one(&second).await;
        let snapshot = meters.snapshot(DeliverySamples::Omitted);
        assert_eq!(snapshot.publishers.len(), 1);
        assert_eq!(snapshot.publishers[0].keyexpr, SOURCE);
        assert_eq!(snapshot.publishers[0].published, 2);
    }

    #[tokio::test]
    async fn a_key_declared_again_after_its_last_publisher_starts_a_new_stream() {
        let meters = TopicMeters::default();
        let first = meters.declared_stream(SOURCE);
        let first_id = publish_one(&first).await.stream_id;
        drop(first);
        assert_eq!(
            meters.snapshot(DeliverySamples::Omitted).publishers,
            Vec::new(),
            "a stream no publisher holds is not in the snapshot"
        );
        let again = meters.declared_stream(SOURCE);
        let attachment = publish_one(&again).await;
        assert_ne!(attachment.stream_id, first_id);
        assert_eq!(attachment.seq, 0);
    }

    #[tokio::test]
    async fn a_stream_with_no_publisher_stays_until_the_session_ends() {
        let meters = TopicMeters::default();
        publish_one(&meters.kept_stream(SOURCE)).await;
        publish_one(&meters.kept_stream(SOURCE)).await;
        let snapshot = meters.snapshot(DeliverySamples::Omitted);
        assert_eq!(snapshot.publishers.len(), 1);
        assert_eq!(snapshot.publishers[0].published, 2);
        // A publisher declared on the key joins the stream the session keeps.
        let declared = meters.declared_stream(SOURCE);
        assert_eq!(publish_one(&declared).await.seq, 2);
        meters.clear();
        assert_eq!(
            meters.snapshot(DeliverySamples::Omitted),
            TopicStatsSnapshot::default()
        );
    }

    #[test]
    fn a_dropped_subscription_leaves_the_snapshot() {
        let meters = TopicMeters::default();
        let kept = meters.subscription_meter(SUBSCRIPTION, None, Arc::default());
        let dropped = meters.subscription_meter("core/*/gone/*/topic/x", None, Arc::default());
        record_seqs(&kept, 7, [0]);
        drop(dropped);
        let snapshot = meters.snapshot(DeliverySamples::Omitted);
        assert_eq!(snapshot.subscriptions.len(), 1);
        assert_eq!(snapshot.subscriptions[0].keyexpr, SUBSCRIPTION);
        assert_eq!(snapshot.subscriptions[0].sources[0].received, 1);
    }

    /// The intake of a topic subscription times each message on the clock of
    /// its meters, and takes a message sent before its declaration as a
    /// replay when it replays retained messages.
    #[test]
    fn an_intake_times_its_messages_on_the_clock_of_its_meters() {
        let now = Arc::new(AtomicU64::new(T0));
        let clock = Arc::clone(&now);
        let meters = TopicMeters::on_test_clock(move || clock.load(Ordering::Relaxed));
        let (sink, _rx) = crate::subscription_buffer::subscription_channel(
            SUBSCRIPTION,
            4,
            crate::subscription_buffer::Buffering::Topic(crate::TopicBuffer::KeepLatest),
        );
        let retaining = TopicRetention::latest(1).expect("a depth in range");
        let intake = meters.intake(
            SUBSCRIPTION,
            Measured::Topic {
                drops_secondary: false,
            },
            retaining,
            &sink,
        );
        now.store(T0 + 70, Ordering::Relaxed);
        // Sent before the declaration at T0: a replay.
        assert!(intake.takes(SOURCE, Some(&attachment(7, 0, T0 - 5))));
        // Sent after it, and delivered in 30 ns.
        assert!(intake.takes(SOURCE, Some(&attachment(7, 1, T0 + 40))));
        let snapshot = meters.snapshot(DeliverySamples::Included);
        let source = &snapshot.subscriptions[0].sources[0];
        assert_eq!(source.received, 2);
        assert_eq!(source.delivery_ns, vec![30]);
    }

    #[test]
    fn the_system_clock_reads_a_time_after_the_epoch() {
        assert!(WallClock::system().now_ns() > 0);
    }
}
