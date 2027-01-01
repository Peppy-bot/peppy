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
//! publisher one lock with no other holder, one clock read, one counter and
//! the buffer the transport takes the attachment in, and its subscriber one
//! clock read, one lock and one write into a ring of a fixed size. A
//! subscriber allocates nothing for a message of a publish key it already
//! knows.
//!
//! [`TopicMeters`] is the list of the streams and the meters of one session,
//! which [`TopicMeters::snapshot`] reads at any time.

use crate::subscription_buffer::SubscriptionSink;
use crate::wire::honez_format::{ReadAttachment, TopicAttachment};
use config::node::TopicRetention;
use config::write_access::TurnId;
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

/// How many sequence numbers before the newest one a subscription keeps the
/// gaps of. A message that arrives after newer ones, as one of these numbers,
/// fills its gap and is not lost; a message further behind stays lost.
pub const REORDER_WINDOW: u64 = 64;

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
        turn: Option<TurnId>,
        put: impl AsyncFnOnce(TopicAttachment) -> Result<(), E>,
    ) -> Result<(), E> {
        let _in_order = self.put_order.lock().await;
        let seq = self.published.load(Ordering::Relaxed);
        put(TopicAttachment {
            is_primary,
            stream_id: self.stream_id,
            seq,
            send_wall_ns: self.clock.now_ns(),
            turn,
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
    /// How many retained messages each publisher replays to the
    /// subscription: 0 for a subscription that receives live messages only.
    replay_depth: u64,
    /// The unread messages the queue of the subscription dropped.
    queue_dropped: Arc<AtomicU64>,
    sources: Mutex<Sources>,
}

impl SubscriptionMeter {
    fn new(keyexpr: &str, replay_depth: u64, queue_dropped: Arc<AtomicU64>) -> Self {
        Self {
            keyexpr: keyexpr.to_string(),
            replay_depth,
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
        let delivery_ns = delivery_ns(attachment.send_wall_ns, recv_wall_ns);
        let mut sources = self.lock_sources();
        sources.arrivals += 1;
        let arrival = sources.arrivals;
        if let Some(source) = sources.by_keyexpr.get_mut(source_keyexpr) {
            source.take(attachment, delivery_ns, arrival, self.replay_depth);
            return;
        }
        sources.make_room_for_one();
        sources.by_keyexpr.insert(
            source_keyexpr.into(),
            SourceMeter::starting_at(attachment, delivery_ns, arrival, self.replay_depth),
        );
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

/// How long a message took from its publisher's stamp to its arrival, on the
/// two wall clocks as they are: negative when the publisher's clock leads.
/// `None` for a message with no send time and for one that arrived with no
/// time to compare.
fn delivery_ns(send_wall_ns: u64, recv_wall_ns: u64) -> Option<i64> {
    if send_wall_ns == 0 || recv_wall_ns == 0 {
        return None;
    }
    i64::try_from(i128::from(recv_wall_ns) - i128::from(send_wall_ns)).ok()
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
    /// `source_keyexpr` with `attachment`, which it counts when it does. The
    /// marker of the attachment decides, in each of its layouts. A message
    /// whose attachment the subscriber reads the marker of alone is taken or
    /// dropped as the others, and nothing of it is measured.
    pub(crate) fn takes(&self, source_keyexpr: &str, attachment: ReadAttachment) -> bool {
        if self.drops_secondary && !attachment.is_primary() {
            return false;
        }
        if let (Some((meter, clock)), ReadAttachment::Whole(attachment)) = (&self.meter, attachment)
        {
            meter.record(source_keyexpr, &attachment, clock.now_ns());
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
    /// The gaps among the [`REORDER_WINDOW`] sequence numbers before the
    /// newest one.
    gaps: GapWindow,
    deliveries: DeliveryRing,
    /// [`Sources::arrivals`] at the last message.
    last_arrival: u64,
    /// How many of the next messages of the stream can be a replay of a
    /// retained message, which waited in its publisher and so gives no
    /// delivery time. The publisher replays its newest retained messages to
    /// a subscription that hears from its stream for the first time, so the
    /// first messages of a stream are the ones that can be a replay.
    possible_replays: u64,
}

impl SourceMeter {
    /// The meter of a source whose first message the subscription received is
    /// `attachment`'s. The messages its stream sent before are not lost: the
    /// subscription joined late, or the message is a replay of a retained one.
    /// `replay_depth` is how many retained messages the publisher replays.
    fn starting_at(
        attachment: &TopicAttachment,
        delivery_ns: Option<i64>,
        arrival: u64,
        replay_depth: u64,
    ) -> Self {
        let mut source = Self {
            stream_id: attachment.stream_id,
            expected_seq: attachment.seq.saturating_add(1),
            received: 1,
            transport_lost: 0,
            gaps: GapWindow::default(),
            deliveries: DeliveryRing::default(),
            last_arrival: arrival,
            possible_replays: replay_depth,
        };
        source.time(delivery_ns);
        source
    }

    fn take(
        &mut self,
        attachment: &TopicAttachment,
        delivery_ns: Option<i64>,
        arrival: u64,
        replay_depth: u64,
    ) {
        self.received += 1;
        self.last_arrival = arrival;
        if attachment.stream_id != self.stream_id {
            // The publisher started a new stream, which this message begins.
            self.stream_id = attachment.stream_id;
            self.expected_seq = attachment.seq.saturating_add(1);
            self.gaps = GapWindow::default();
            self.possible_replays = replay_depth;
            self.time(delivery_ns);
            return;
        }
        let Some(missing) = attachment.seq.checked_sub(self.expected_seq) else {
            self.take_late(attachment.seq);
            return;
        };
        self.transport_lost = self.transport_lost.saturating_add(missing);
        self.gaps.move_forward(missing);
        self.expected_seq = attachment.seq.saturating_add(1);
        self.time(delivery_ns);
    }

    /// Takes a message older than the expected one: a message the transport
    /// delivered after newer ones, a duplicate, or a retained message
    /// replayed after a newer one. A message that fills a gap is not lost.
    /// None of them gives a delivery time, as a replay waited in its
    /// publisher.
    fn take_late(&mut self, seq: u64) {
        // The expected sequence number follows a received one, so it is one
        // at the least.
        let newest = self.expected_seq - 1;
        if self.gaps.fill(newest - seq) {
            self.transport_lost = self.transport_lost.saturating_sub(1);
        }
    }

    /// Keeps the delivery time of a message that moved the stream forward,
    /// unless the message can be a replay.
    fn time(&mut self, delivery_ns: Option<i64>) {
        if self.possible_replays > 0 {
            self.possible_replays -= 1;
            return;
        }
        self.deliveries.push_some(delivery_ns);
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

/// Which of the [`REORDER_WINDOW`] sequence numbers before the newest one of a
/// stream are missing: bit `i` is set while the message `i + 1` numbers
/// before the newest one has not arrived. The numbers before the first
/// message of a stream are not missing: the subscription joined after them.
#[derive(Debug, Default, Clone, Copy)]
struct GapWindow(u64);

const _: () = assert!(REORDER_WINDOW == u64::BITS as u64);

impl GapWindow {
    /// Moves the window to a newer message, which arrived `missing` numbers
    /// after the newest one before it: the numbers between the two are
    /// missing.
    fn move_forward(&mut self, missing: u64) {
        let shifted = u32::try_from(missing.saturating_add(1))
            .ok()
            .and_then(|shift| self.0.checked_shl(shift))
            .unwrap_or(0);
        let new_gaps = u32::try_from(missing)
            .ok()
            .and_then(|missing| 1_u64.checked_shl(missing))
            .map_or(u64::MAX, |bit| bit - 1);
        self.0 = shifted | new_gaps;
    }

    /// Takes the message `behind` numbers before the newest one, and gives
    /// whether it filled a gap. A message that is no gap of the window is a
    /// duplicate, one from before the first message of the stream, or one
    /// further behind than the window.
    fn fill(&mut self, behind: u64) -> bool {
        let Some(bit) = behind
            .checked_sub(1)
            .and_then(|index| u32::try_from(index).ok())
            .and_then(|index| 1_u64.checked_shl(index))
        else {
            return false;
        };
        let was_missing = self.0 & bit != 0;
        self.0 &= !bit;
        was_missing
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
    /// counted from the gaps in the sequence numbers. A message that arrives
    /// after newer ones fills its gap, when it is one of the
    /// [`REORDER_WINDOW`] numbers before the newest one.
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
    /// The meters of the subscriptions whose handles live: each leaves with
    /// its [`ListedMeter`].
    subscriptions: Vec<Arc<SubscriptionMeter>>,
}

impl Listed {
    /// The stream listed for `keyexpr`, when a publisher or the list still
    /// holds it.
    fn live_stream(&self, keyexpr: &str) -> Option<Arc<PublishStream>> {
        self.streams.get(keyexpr).and_then(ListedStream::stream)
    }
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

/// The place of one subscription's meter in the list of its session, which the
/// handle of the subscription holds. The meter leaves the list when this
/// drops, whether or not the transport still runs the callback of the
/// subscription, whose [`Intake`] shares the meter.
#[derive(Debug)]
pub(crate) struct ListedMeter {
    meters: TopicMeters,
    meter: Arc<SubscriptionMeter>,
}

impl Drop for ListedMeter {
    fn drop(&mut self) {
        self.meters
            .lock()
            .subscriptions
            .retain(|listed| !Arc::ptr_eq(listed, &self.meter));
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
        if let Some(stream) = listed.live_stream(keyexpr) {
            return stream;
        }
        listed.streams.retain(|_, stream| stream.stream().is_some());
        let stream = self.unlisted_stream();
        listed.streams.insert(
            keyexpr.to_string(),
            ListedStream::Declared(Arc::downgrade(&stream)),
        );
        stream
    }

    /// The stream of the messages the session publishes on `keyexpr` with no
    /// declared publisher, which the list keeps until the session stops. A
    /// stream that a declared publisher of the key holds becomes that stream.
    pub(crate) fn kept_stream(&self, keyexpr: &str) -> Arc<PublishStream> {
        let mut listed = self.lock();
        if let Some(ListedStream::Kept(stream)) = listed.streams.get(keyexpr) {
            return Arc::clone(stream);
        }
        let stream = listed
            .live_stream(keyexpr)
            .unwrap_or_else(|| self.unlisted_stream());
        listed
            .streams
            .insert(keyexpr.to_string(), ListedStream::Kept(Arc::clone(&stream)));
        stream
    }

    /// The intake of the subscription a session declares now on `keyexpr`,
    /// which fills `sink`. A topic subscription gets a meter, listed while the
    /// handle of the subscription holds the [`ListedMeter`].
    pub(crate) fn intake(
        &self,
        keyexpr: &str,
        measured: Measured,
        retention: TopicRetention,
        sink: &SubscriptionSink,
    ) -> (Intake, Option<ListedMeter>) {
        let Measured::Topic { drops_secondary } = measured else {
            return (Intake::of_feedback(), None);
        };
        let replay_depth = match retention {
            TopicRetention::Latest { depth } => u64::try_from(depth.get()).unwrap_or(u64::MAX),
            TopicRetention::LiveOnly => 0,
        };
        let listed = self.subscription_meter(keyexpr, replay_depth, sink.dropped_count());
        let meter = Arc::clone(&listed.meter);
        let intake = Intake::of_topic(drops_secondary, meter, self.clock.clone());
        (intake, Some(listed))
    }

    /// Lists the meter of a topic subscription declared on `keyexpr`.
    /// `replay_depth` is how many retained messages each publisher replays to
    /// the subscription. `queue_dropped` counts the unread messages its queue
    /// drops.
    fn subscription_meter(
        &self,
        keyexpr: &str,
        replay_depth: u64,
        queue_dropped: Arc<AtomicU64>,
    ) -> ListedMeter {
        let meter = Arc::new(SubscriptionMeter::new(keyexpr, replay_depth, queue_dropped));
        self.lock().subscriptions.push(Arc::clone(&meter));
        ListedMeter {
            meters: self.clone(),
            meter,
        }
    }

    /// Forgets every stream and every meter, as a session does when it starts
    /// and when it stops.
    pub(crate) fn clear(&self) {
        let mut listed = self.lock();
        listed.streams.clear();
        listed.subscriptions.clear();
    }

    /// The wall time of the clock that stamps and times the messages of the
    /// session, in nanoseconds since the Unix epoch, or `0` when the clock has
    /// no time to give.
    pub fn wall_now_ns(&self) -> u64 {
        self.clock.now_ns()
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

    /// The streams that a publisher or the list still holds, after the list
    /// forgot the others, and the listed meters. The list is unlocked before a
    /// meter is read, so a snapshot holds up no declaration.
    fn live(&self) -> Live {
        let mut listed = self.lock();
        listed.streams.retain(|_, stream| stream.stream().is_some());
        let streams = listed
            .streams
            .iter()
            .filter_map(|(keyexpr, stream)| Some((keyexpr.clone(), stream.stream()?)))
            .collect();
        Live {
            streams,
            meters: listed.subscriptions.clone(),
        }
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
            turn: None,
        }
    }

    fn live_meter() -> SubscriptionMeter {
        SubscriptionMeter::new(SUBSCRIPTION, 0, Arc::default())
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

    /// Messages that the transport delivers out of order arrive in the end:
    /// each one fills the gap it left, so none is lost.
    #[test]
    fn a_message_that_arrives_after_newer_ones_is_not_lost() {
        let meter = live_meter();
        record_seqs(&meter, 7, [0, 1, 4, 2, 3]);
        let source = only_source(&meter);
        assert_eq!(source.received, 5);
        assert_eq!(source.transport_lost, 0);
        // The next message in order is still the one after the newest.
        record_seqs(&meter, 7, [5]);
        assert_eq!(only_source(&meter).transport_lost, 0);
    }

    #[test]
    fn a_duplicate_changes_no_loss() {
        let meter = live_meter();
        record_seqs(&meter, 7, [0, 1, 4]);
        assert_eq!(only_source(&meter).transport_lost, 2);
        // A duplicate of a message that arrived, of the newest one, then of a
        // message that filled its gap.
        record_seqs(&meter, 7, [1, 4, 2, 2]);
        let source = only_source(&meter);
        assert_eq!(source.received, 7);
        assert_eq!(source.transport_lost, 1, "only message 3 is missing");
    }

    /// The gaps of the newest [`REORDER_WINDOW`] numbers are kept: a message
    /// further behind the newest one than that stays lost.
    #[test]
    fn a_message_behind_the_reorder_window_stays_lost() {
        let meter = live_meter();
        let newest = REORDER_WINDOW + 1;
        record_seqs(&meter, 7, [0, newest]);
        assert_eq!(only_source(&meter).transport_lost, REORDER_WINDOW);
        // Message 1 is the oldest number of the window, and message 0 arrived.
        record_seqs(&meter, 7, [1]);
        assert_eq!(only_source(&meter).transport_lost, REORDER_WINDOW - 1);
        // Two newer messages move the window past message 2.
        record_seqs(&meter, 7, [newest + 1, newest + 2, 2]);
        let source = only_source(&meter);
        assert_eq!(source.transport_lost, REORDER_WINDOW - 1);
        // Message 3 is still in it.
        record_seqs(&meter, 7, [3]);
        assert_eq!(only_source(&meter).transport_lost, REORDER_WINDOW - 2);
    }

    /// A gap longer than the window counts each missing message, and keeps
    /// the gaps of the window alone.
    #[test]
    fn a_gap_longer_than_the_reorder_window_keeps_the_newest_gaps() {
        let meter = live_meter();
        let newest = 3 * REORDER_WINDOW;
        record_seqs(&meter, 7, [0, newest]);
        assert_eq!(only_source(&meter).transport_lost, newest - 1);
        record_seqs(&meter, 7, [newest - 1, newest - REORDER_WINDOW]);
        assert_eq!(only_source(&meter).transport_lost, newest - 3);
        record_seqs(&meter, 7, [newest - REORDER_WINDOW - 1, 1]);
        assert_eq!(
            only_source(&meter).transport_lost,
            newest - 3,
            "behind the window"
        );
    }

    /// The gaps of a stream are its own: a new stream starts with none.
    #[test]
    fn a_new_stream_forgets_the_gaps_of_the_one_before() {
        let meter = live_meter();
        record_seqs(&meter, 7, [0, 3]);
        record_seqs(&meter, 8, [5, 6]);
        // Numbers of the new stream, before its first message.
        record_seqs(&meter, 8, [1, 2]);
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

    /// A subscription of a topic that retains 2 messages: a publisher
    /// replays 2 messages at most, so the first 2 messages of its stream give
    /// no delivery time.
    fn retaining_meter() -> SubscriptionMeter {
        SubscriptionMeter::new(SUBSCRIPTION, 2, Arc::default())
    }

    #[test]
    fn the_messages_that_can_be_a_replay_give_no_delivery_time() {
        let meter = retaining_meter();
        // The 2 retained messages, sent long before they arrive.
        meter.record(SOURCE, &attachment(7, 3, T0), T0 + 9_000);
        meter.record(SOURCE, &attachment(7, 4, T0 + 10), T0 + 9_001);
        // The live messages after them.
        meter.record(SOURCE, &attachment(7, 5, T0 + 9_020), T0 + 9_050);
        meter.record(SOURCE, &attachment(7, 6, T0 + 9_100), T0 + 9_140);
        let source = only_source(&meter);
        assert_eq!(source.received, 4);
        assert_eq!(source.transport_lost, 0);
        assert_eq!(source.delivery_ns, vec![30, 40]);
    }

    /// The meter reads no clock to tell a replay, so the clock of a publisher
    /// that leads or lags the clock of the subscriber changes nothing: the
    /// same messages give a delivery time, as a raw difference of the two.
    #[test]
    fn a_replay_is_told_with_no_comparison_of_the_two_clocks() {
        const HOUR_NS: u64 = 3_600_000_000_000;
        let received_at = T0 + 2 * HOUR_NS;
        for (publisher_clock, raw_ns) in [
            (received_at + HOUR_NS, -HOUR_NS.cast_signed()),
            (received_at - HOUR_NS, HOUR_NS.cast_signed()),
        ] {
            let meter = retaining_meter();
            for seq in 0..3 {
                meter.record(SOURCE, &attachment(7, seq, publisher_clock), received_at);
            }
            let source = only_source(&meter);
            assert_eq!(source.received, 3);
            assert_eq!(source.delivery_ns, vec![raw_ns], "{publisher_clock}");
        }
    }

    /// A publisher that starts again replays the retained messages of its
    /// new stream.
    #[test]
    fn a_new_stream_can_replay_again() {
        let meter = retaining_meter();
        for seq in 0..3 {
            meter.record(SOURCE, &attachment(7, seq, T0), T0 + 5);
        }
        for seq in 0..3 {
            meter.record(SOURCE, &attachment(8, seq, T0 + 100), T0 + 108);
        }
        assert_eq!(only_source(&meter).delivery_ns, vec![5, 8]);
    }

    /// A retained message that the publisher replays after a newer message
    /// arrived is older than the expected one.
    #[test]
    fn a_message_older_than_the_expected_one_gives_no_delivery_time() {
        let meter = live_meter();
        meter.record(SOURCE, &attachment(7, 5, T0), T0 + 30);
        meter.record(SOURCE, &attachment(7, 4, T0 - 9_000), T0 + 31);
        meter.record(SOURCE, &attachment(7, 5, T0), T0 + 32);
        let source = only_source(&meter);
        assert_eq!(source.received, 3);
        assert_eq!(source.transport_lost, 0);
        assert_eq!(source.delivery_ns, vec![30]);
    }

    /// Sequence numbers at the end of the range count their gap and wrap no
    /// counter.
    #[test]
    fn a_gap_at_the_end_of_the_sequence_range_saturates() {
        let meter = live_meter();
        record_seqs(&meter, 7, [0, u64::MAX - 1, u64::MAX]);
        record_seqs(&meter, 8, [0, u64::MAX]);
        let source = only_source(&meter);
        assert_eq!(source.received, 5);
        assert_eq!(source.transport_lost, u64::MAX);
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
        let meter = SubscriptionMeter::new(SUBSCRIPTION, 0, Arc::clone(&queue_dropped));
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
        assert!(intake.takes(SOURCE, attachment(7, 0, T0).into()));
        assert!(!intake.takes(OTHER_SOURCE, secondary(0).into()));
        let source = only_source(&meter);
        assert_eq!((source.keyexpr.as_str(), source.received), (SOURCE, 1));
    }

    #[test]
    fn an_intake_pinned_to_one_link_takes_a_secondary() {
        let meter = Arc::new(live_meter());
        let intake = Intake::of_topic(false, Arc::clone(&meter), fixed_clock());
        assert!(intake.takes(SOURCE, secondary(0).into()));
        assert_eq!(only_source(&meter).received, 1);
    }

    /// A publish that carries no attachment must not make a wildcard
    /// subscriber drop every message: the failure mode is "duplicates", not
    /// "silence".
    #[test]
    fn an_intake_takes_a_message_with_no_attachment_and_measures_nothing() {
        let meter = Arc::new(live_meter());
        let intake = Intake::of_topic(true, Arc::clone(&meter), fixed_clock());
        assert!(intake.takes(SOURCE, ReadAttachment::read(None)));
        assert_eq!(meter.stats(DeliverySamples::Included).sources, Vec::new());
    }

    /// A publisher that writes the attachment in another layout still marks
    /// its secondary publishes in the first byte: the subscriber drops them,
    /// takes the primary one, and measures nothing of a message it cannot
    /// read the rest of.
    #[test]
    fn an_intake_reads_the_marker_of_an_attachment_in_another_layout() {
        let meter = Arc::new(live_meter());
        let intake = Intake::of_topic(true, Arc::clone(&meter), fixed_clock());
        let one_byte_secondary = ReadAttachment::read(Some(&[0x00]));
        let one_byte_primary = ReadAttachment::read(Some(&[0x01]));
        assert!(!intake.takes(SOURCE, one_byte_secondary));
        assert!(intake.takes(SOURCE, one_byte_primary));
        assert_eq!(meter.stats(DeliverySamples::Included).sources, Vec::new());

        let pinned = Intake::of_topic(false, Arc::clone(&meter), fixed_clock());
        assert!(
            pinned.takes(SOURCE, one_byte_secondary),
            "a subscription pinned to one link takes a secondary"
        );
    }

    #[test]
    fn a_feedback_intake_takes_every_message() {
        let intake = Intake::of_feedback();
        assert!(intake.takes(SOURCE, secondary(0).into()));
        assert!(intake.takes(SOURCE, ReadAttachment::read(None)));
    }

    /// The intake of a subscription declared on [`SUBSCRIPTION`], and the place
    /// of its meter in the list of `meters`.
    fn topic_intake(
        meters: &TopicMeters,
        retention: TopicRetention,
    ) -> (Intake, Option<ListedMeter>) {
        let (sink, _rx) = crate::subscription_buffer::subscription_channel(
            SUBSCRIPTION,
            4,
            crate::subscription_buffer::Buffering::Topic(crate::TopicBuffer::KeepLatest),
        );
        let measured = Measured::Topic {
            drops_secondary: false,
        };
        meters.intake(SUBSCRIPTION, measured, retention, &sink)
    }

    fn subscriptions(meters: &TopicMeters) -> Vec<SubscriptionStats> {
        meters.snapshot(DeliverySamples::Omitted).subscriptions
    }

    /// Publishes one message of `stream` and returns its attachment.
    async fn publish_one(stream: &PublishStream) -> TopicAttachment {
        let mut sent = None;
        stream
            .publish(true, None, async |attachment| {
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
            .publish(true, None, async |_| Err::<(), &str>("no route"))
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
            .publish(false, None, async |attachment| {
                sent = Some(attachment);
                Ok::<(), ()>(())
            })
            .await
            .expect("the put succeeds");
        assert!(!sent.expect("an attachment").is_primary);
    }

    /// The lock of a stream holds from the stamp of a message to the end of
    /// its put: a second publish waits for the first put to end, so the
    /// messages reach the wire in the order of their sequence numbers.
    #[tokio::test]
    async fn a_publish_waits_for_the_put_before_it() {
        let stream = Arc::new(stream());
        let (first_put_started, when_first_put_started) = tokio::sync::oneshot::channel();
        let (end_first_put, first_put_can_end) = tokio::sync::oneshot::channel::<()>();
        let first = tokio::spawn({
            let stream = Arc::clone(&stream);
            async move {
                let mut seq = None;
                stream
                    .publish(true, None, async |attachment| {
                        seq = Some(attachment.seq);
                        first_put_started.send(()).expect("the test waits");
                        first_put_can_end.await.map_err(|_| ())
                    })
                    .await
                    .expect("the put succeeds");
                seq.expect("the put received an attachment")
            }
        });
        when_first_put_started.await.expect("the first put starts");

        let mut second = std::pin::pin!(publish_one(&stream));
        let mut polled_once = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(
            second.as_mut().poll(&mut polled_once).is_pending(),
            "the second publish waits for the first put"
        );
        assert_eq!(stream.stats(SOURCE).published, 0);

        end_first_put.send(()).expect("the first put waits");
        assert_eq!(first.await.expect("the first publish ends"), 0);
        assert_eq!(second.await.seq, 1);
        assert_eq!(stream.stats(SOURCE).published, 2);
    }

    /// A key the session publishes on with and without a declared publisher
    /// has one stream, which the list keeps after the publisher dropped.
    #[tokio::test]
    async fn a_key_published_with_no_publisher_keeps_the_stream_of_its_publisher() {
        let meters = TopicMeters::default();
        let declared = meters.declared_stream(SOURCE);
        publish_one(&declared).await;
        let kept = meters.kept_stream(SOURCE);
        assert!(Arc::ptr_eq(&declared, &kept));
        drop((declared, kept));
        let again = meters.kept_stream(SOURCE);
        assert_eq!(publish_one(&again).await.seq, 1, "the same stream goes on");
        assert_eq!(
            meters.snapshot(DeliverySamples::Omitted).publishers.len(),
            1
        );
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
        let kept = meters.subscription_meter(SUBSCRIPTION, 0, Arc::default());
        let dropped = meters.subscription_meter("core/*/gone/*/topic/x", 0, Arc::default());
        record_seqs(&kept.meter, 7, [0]);
        drop(dropped);
        let snapshot = meters.snapshot(DeliverySamples::Omitted);
        assert_eq!(snapshot.subscriptions.len(), 1);
        assert_eq!(snapshot.subscriptions[0].keyexpr, SUBSCRIPTION);
        assert_eq!(snapshot.subscriptions[0].sources[0].received, 1);
    }

    /// The transport can still run the callback of a subscription, which holds
    /// the intake, when the handle of the subscription drops.
    #[test]
    fn a_dropped_subscription_leaves_the_snapshot_while_its_callback_still_takes_messages() {
        let meters = TopicMeters::default();
        let (intake, listed) = topic_intake(&meters, TopicRetention::LiveOnly);
        assert!(intake.takes(SOURCE, attachment(7, 0, T0).into()));
        assert_eq!(subscriptions(&meters).len(), 1);

        drop(listed);
        assert_eq!(subscriptions(&meters), Vec::new());
        assert!(intake.takes(SOURCE, attachment(7, 1, T0).into()));
        assert_eq!(subscriptions(&meters), Vec::new());
    }

    /// Two subscriptions on one key have a meter each.
    #[test]
    fn a_dropped_subscription_leaves_the_others_of_its_key_in_the_snapshot() {
        let meters = TopicMeters::default();
        let (kept, _listed) = topic_intake(&meters, TopicRetention::LiveOnly);
        let (_, dropped) = topic_intake(&meters, TopicRetention::LiveOnly);
        assert!(kept.takes(SOURCE, attachment(7, 0, T0).into()));
        drop(dropped);
        let left = subscriptions(&meters);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].sources[0].received, 1);
    }

    /// A session that stops forgets the meters of the subscriptions whose
    /// handles live on. A handle that drops later takes out no other meter.
    #[test]
    fn a_subscription_dropped_after_its_session_stopped_leaves_the_new_meters() {
        let meters = TopicMeters::default();
        let (_, earlier) = topic_intake(&meters, TopicRetention::LiveOnly);
        meters.clear();
        assert_eq!(subscriptions(&meters), Vec::new());
        let (_, _later) = topic_intake(&meters, TopicRetention::LiveOnly);
        drop(earlier);
        assert_eq!(subscriptions(&meters).len(), 1);
    }

    /// The intake of a topic subscription times each message on the clock of
    /// its meters, and takes the first messages of a stream as a replay when
    /// its topic retains messages, as many as the topic retains.
    #[test]
    fn an_intake_times_its_messages_on_the_clock_of_its_meters() {
        let now = Arc::new(AtomicU64::new(T0));
        let clock = Arc::clone(&now);
        let meters = TopicMeters::on_test_clock(move || clock.load(Ordering::Relaxed));
        let retaining = TopicRetention::latest(1).expect("a depth in range");
        let (intake, _listed) = topic_intake(&meters, retaining);
        now.store(T0 + 70, Ordering::Relaxed);
        // The one message the topic retains: a replay.
        assert!(intake.takes(SOURCE, attachment(7, 0, T0 - 5).into()));
        // The message after it, delivered in 30 ns.
        assert!(intake.takes(SOURCE, attachment(7, 1, T0 + 40).into()));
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
