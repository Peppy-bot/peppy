//! The `stack_topics` service: what this daemon measured of the topics of the
//! instances it runs. Beside it, the `instance_clock` service, which tells a
//! peer daemon how the clock of one instance of this daemon compares with the
//! clock of this daemon.
//!
//! One daemon answers only for itself. `peppy stack topics` asks every live
//! daemon and joins the answers on the publish key expression, which is what
//! shows a topic published on one machine and read on another as the single
//! thing it is.
//!
//! The rate of each topic and its comparison with the declared rate come
//! from the watches the topic monitors keep. The counts of what each
//! instance receives and its delivery times come from one request to each
//! node, sent when the service is called: the delivery times are the larger
//! part of an answer, so the monitors do not ask for them.
//!
//! A delivery time is the wall time of the arrival, on the clock of the
//! subscriber, less the wall time the producer stamped, on its own clock. Two
//! instances of this daemon on the clock of its machine, or two in the VM of
//! its containers, read one clock. A node in the VM reads the clock of the
//! VM, which the answers of its node measure (see `topic_monitor`). A
//! producer on another core node reads a clock of that core node: this daemon
//! measures the offset to the clock of the daemon there ([`PeerClocks`]), and
//! asks that daemon how the clock of the producer compares with its own.
//!
//! A source whose producer is gone is left out: a producer of this daemon
//! that it no longer follows, a producer on a core node that has no daemon
//! now, and a producer that the daemon of its core node does not run.

use crate::Result;
use crate::services::current_host_name;
use crate::services::node::common::unanswered;
use crate::services::node::topic_monitor::{MeasuredNode, TopicMonitoring};
use crate::services::node::topic_watch::{
    CLOCK_OFFSET_LIFETIME, Correction, StampClock, TopicWatches, unmeasured_vm_note,
};
use crate::services::response::into_service_answer;
use config::runtime::{Name, ProducerRef};
use core_node_api::encoding::{
    ClockOffset, InstanceClockRequest, InstanceClockResponse, NodeTopicStatsResponse,
    StackTopicsRequest, StackTopicsResponse, UnmeasuredInstance,
};
use core_node_api::{ServiceId, names};
use futures::future::join_all;
use node_stack::{NodeStack, TimeSource};
use parking_lot::Mutex;
use peppylib::clock::{ClockSource, ClockSync, synchronize_with_core_node};
use peppylib::messaging::{SenderTarget, ServiceAnswer, ServiceRequestContext};
use peppylib::types::Payload;
use peppylib::{CoreNodePresenceMessenger, MessengerHandle, ServiceMessenger};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tracing::debug;

/// Clock exchanges this daemon makes with a peer daemon to measure the offset
/// between their clocks. The offset of one exchange is wrong by half the
/// difference between the two legs of its round trip, so the daemon keeps the
/// exchange with the shortest round trip: the one the least delayed.
const CLOCK_EXCHANGES: u32 = 5;

/// What the handler of `stack_topics` reads and calls.
#[derive(Clone)]
pub(crate) struct StackTopicsContext {
    pub(crate) messenger: MessengerHandle,
    pub(crate) core_node_name: String,
    /// The instance id of the daemon, which it calls its nodes as.
    pub(crate) instance_id: String,
    pub(crate) node_stack: Arc<NodeStack>,
    pub(crate) monitoring: TopicMonitoring,
    pub(crate) clocks: PeerClocks,
}

pub(crate) async fn listen_for_stack_topics(
    node_name: &str,
    context: StackTopicsContext,
) -> Result<JoinHandle<Result<()>>> {
    let mut endpoint = ServiceMessenger::listen(
        &context.messenger,
        &context.core_node_name,
        &context.instance_id,
        SenderTarget::node(node_name, names::CORE_NODE_TAG)?,
        ServiceId::StackTopics.name(),
    )
    .await?;

    let handle = tokio::spawn(async move {
        endpoint
            .handle_requests(move |request| {
                let context = context.clone();
                async move { handle_stack_topics(&request, &context).await }
            })
            .await
            .map_err(Into::into)
    });
    Ok(handle)
}

async fn handle_stack_topics(
    request: &ServiceRequestContext,
    context: &StackTopicsContext,
) -> ServiceAnswer {
    into_service_answer(answer(request, context).await)
}

async fn answer(request: &ServiceRequestContext, context: &StackTopicsContext) -> Result<Payload> {
    StackTopicsRequest::decode(request.message().payload_bytes().as_ref())?;
    debug!(
        "Received `stack_topics` request from {}",
        request.message().instance_id()
    );
    Ok(stack_topics(context).await.encode()?)
}

/// What the daemon measured of the topics of its instances, with one fresh
/// answer of each node for what it receives.
async fn stack_topics(context: &StackTopicsContext) -> StackTopicsResponse {
    let time = context.node_stack.time();
    let watches = &context.monitoring.watches;
    let (measured, live) = tokio::join!(
        join_all(
            watches
                .instance_ids()
                .into_iter()
                .map(|instance_id| measure_instance(context, time, instance_id)),
        ),
        live_core_nodes(context),
    );

    let producers: BTreeSet<ProducerRef> = measured
        .iter()
        .filter_map(|instance| {
            let answer = instance.answer.as_ref().ok()?;
            watches.read(&instance.instance_id, |watch| watch.producers(answer))
        })
        .flatten()
        .collect();
    let producer_clocks = producer_clocks(context, producers, live.as_ref()).await;
    let clock_of = |producer: &ProducerRef| producer_clocks.get(producer).cloned();
    let now = time.now();

    let mut response = StackTopicsResponse {
        core_node: context.core_node_name.clone(),
        instance_id: context.instance_id.clone(),
        host_name: current_host_name(),
        published: Vec::new(),
        subscriptions: Vec::new(),
        unmeasured: Vec::new(),
    };
    for instance in measured {
        // An instance that stopped since it was listed has no watch left.
        let Some((published, node_name, node_tag)) = watches.read(&instance.instance_id, |watch| {
            (
                watch.published_topics(),
                watch.node_name().to_owned(),
                watch.node_tag().to_owned(),
            )
        }) else {
            continue;
        };
        response.published.extend(published);
        match instance.answer {
            Ok(answer) => {
                let subscriptions = watches.read(&instance.instance_id, |watch| {
                    let own = watch.stamp_clock(now, &context.core_node_name);
                    watch.subscriptions(&answer, &own, &clock_of)
                });
                response
                    .subscriptions
                    .extend(subscriptions.unwrap_or_default());
            }
            Err(reason) => response.unmeasured.push(UnmeasuredInstance {
                instance_id: instance.instance_id.to_string(),
                node_name,
                node_tag,
                reason,
            }),
        }
    }
    response
}

/// One instance with the answer of its node, or why the node gave none.
struct MeasuredInstance {
    instance_id: Name,
    answer: std::result::Result<NodeTopicStatsResponse, String>,
}

/// Asks the node of `instance_id` for what it measured, delivery times
/// included.
async fn measure_instance(
    context: &StackTopicsContext,
    time: &TimeSource,
    instance_id: Name,
) -> MeasuredInstance {
    let node = context
        .monitoring
        .watches
        .read(&instance_id, |watch| MeasuredNode {
            messenger: context.messenger.clone(),
            core_node_name: context.core_node_name.clone(),
            caller_instance_id: context.instance_id.clone(),
            node_name: watch.node_name().to_owned(),
            node_tag: watch.node_tag().to_owned(),
            instance_id: instance_id.clone(),
        });
    let answer = match node {
        Some(node) => node
            .topic_stats(true, time, context.monitoring.policy.timeout)
            .await
            .map_err(|error| error.to_string()),
        None => Err(String::from("the instance stopped")),
    };
    MeasuredInstance {
        instance_id,
        answer,
    }
}

/// The core nodes that have a daemon now, as presence lists them, or `None`
/// when presence gave no list: each core node then counts as live.
async fn live_core_nodes(context: &StackTopicsContext) -> Option<BTreeSet<String>> {
    match CoreNodePresenceMessenger::list_live(
        &context.messenger,
        None,
        context.monitoring.policy.timeout,
    )
    .await
    {
        Ok(live) => Some(
            live.into_iter()
                .map(|presence| presence.core_node)
                .collect(),
        ),
        Err(error) => {
            debug!("`stack_topics`: presence gave no list of the live core nodes: {error}");
            None
        }
    }
}

/// The clock that stamped the messages of each of `producers` that is still
/// there, as this daemon compares it with its own. A producer that is gone
/// has none: a producer of this daemon that it no longer follows, a producer
/// on a core node that is not in `live`, and a producer that the daemon of its
/// core node does not run.
async fn producer_clocks(
    context: &StackTopicsContext,
    producers: BTreeSet<ProducerRef>,
    live: Option<&BTreeSet<String>>,
) -> HashMap<ProducerRef, StampClock> {
    let own = context.core_node_name.as_str();
    let now = context.node_stack.time().now();
    let mut clocks = HashMap::new();
    let mut remote = Vec::new();
    for producer in producers {
        if producer.core_node == own {
            if let Some(clock) =
                local_clock(&context.monitoring.watches, &producer.instance_id, now, own)
            {
                clocks.insert(producer, clock);
            }
            continue;
        }
        if live.is_some_and(|live| !live.contains(&producer.core_node)) {
            continue;
        }
        remote.push(producer);
    }

    let peers: BTreeSet<String> = remote
        .iter()
        .map(|producer| producer.core_node.clone())
        .collect();
    let (peer_clocks, instance_clocks) = tokio::join!(
        join_all(peers.into_iter().map(async |peer: String| {
            let clock = context.clocks.clock_of(&peer).await;
            (peer, clock)
        })),
        join_all(remote.into_iter().map(async |producer: ProducerRef| {
            let instance_clock = ask_instance_clock(context, &producer).await;
            (producer, instance_clock)
        })),
    );
    let peer_clocks: HashMap<String, PeerClock> = peer_clocks.into_iter().collect();
    for (producer, instance_clock) in instance_clocks {
        let Some(peer_clock) = peer_clocks.get(&producer.core_node) else {
            continue;
        };
        if let Some(clock) = remote_clock(&producer, peer_clock, instance_clock) {
            clocks.insert(producer, clock);
        }
    }
    clocks
}

/// The clock of the instance `instance_id` of this daemon, of the core node
/// `own`, at `now`; `None` when the daemon no longer follows it.
fn local_clock(
    watches: &TopicWatches,
    instance_id: &str,
    now: Instant,
    own: &str,
) -> Option<StampClock> {
    let instance_id = Name::new(instance_id).ok()?;
    watches.read(&instance_id, |watch| watch.stamp_clock(now, own))
}

/// Asks the daemon of the core node of `producer` how the clock of the
/// producer compares with its own clock.
async fn ask_instance_clock(
    context: &StackTopicsContext,
    producer: &ProducerRef,
) -> std::result::Result<InstanceClockResponse, String> {
    let request = InstanceClockRequest {
        instance_id: producer.instance_id.clone(),
    };
    context
        .node_stack
        .time()
        .bounded(
            context.monitoring.policy.timeout,
            |budget| {
                peppylib::core_node::transport::poll(
                    &request,
                    &context.messenger,
                    &context.core_node_name,
                    &context.instance_id,
                    &producer.core_node,
                    budget,
                )
            },
            unanswered(None, ServiceId::InstanceClock.name()),
        )
        .await
        .map_err(|error| error.to_string())
}

/// The clock that stamped the messages of `producer`, an instance of another
/// core node: the clock of that core node, as `peer_clock` measured it,
/// corrected by what its daemon answered about the clock of the instance.
/// `None` for an instance that the daemon does not run.
fn remote_clock(
    producer: &ProducerRef,
    peer_clock: &PeerClock,
    instance_clock: std::result::Result<InstanceClockResponse, String>,
) -> Option<StampClock> {
    let (core_node, instance_id) = (&producer.core_node, &producer.instance_id);
    let peer = peer_clock
        .as_ref()
        .map(|offset| Correction::measured(*offset))
        .map_err(|reason| {
            format!(
                "the clock of core node `{core_node}` gave no answer ({reason}), so the delivery \
                 times cannot be corrected; synchronize the machines with PTP or NTP"
            )
        });
    let comparison = match instance_clock {
        Ok(InstanceClockResponse::NotRunning) => return None,
        Ok(InstanceClockResponse::DaemonClock) => peer,
        Ok(InstanceClockResponse::VmClock(offset)) => {
            peer.map(|peer| peer.then(Correction::measured(offset)))
        }
        Ok(InstanceClockResponse::Unmeasured { reason }) => {
            peer.and(Err(unmeasured_vm_note(core_node, instance_id, &reason)))
        }
        Err(reason) => peer.and(Err(format!(
            "core node `{core_node}` gave no answer about the clock of instance `{instance_id}` \
             ({reason}), so the delivery times cannot be corrected"
        ))),
    };
    Some(StampClock::Remote(comparison))
}

/// Answers each `instance_clock` request with how the clock of the instance
/// it names compares with the clock of this daemon, as the watch of the
/// instance knows it at the time of the request on `time`.
pub(crate) async fn listen_for_instance_clock(
    messenger: &MessengerHandle,
    core_node_name: &str,
    instance_id: &str,
    node_name: &str,
    time: TimeSource,
    watches: TopicWatches,
) -> Result<JoinHandle<Result<()>>> {
    let mut endpoint = ServiceMessenger::listen(
        messenger,
        core_node_name,
        instance_id,
        SenderTarget::node(node_name, names::CORE_NODE_TAG)?,
        ServiceId::InstanceClock.name(),
    )
    .await?;

    let handle = tokio::spawn(async move {
        endpoint
            .handle_requests(move |request| {
                let answer = answer_instance_clock(&request, &watches, time.now());
                std::future::ready(into_service_answer(answer))
            })
            .await
            .map_err(Into::into)
    });
    Ok(handle)
}

fn answer_instance_clock(
    request: &ServiceRequestContext,
    watches: &TopicWatches,
    now: Instant,
) -> Result<Payload> {
    let request = InstanceClockRequest::decode(request.message().payload_bytes().as_ref())?;
    Ok(instance_clock(watches, &request.instance_id, now).encode()?)
}

/// How the clock of the instance `instance_id` compares with the clock of this
/// daemon at `now`: an instance the daemon does not follow does not run here.
fn instance_clock(
    watches: &TopicWatches,
    instance_id: &str,
    now: Instant,
) -> InstanceClockResponse {
    Name::new(instance_id)
        .ok()
        .and_then(|instance_id| watches.read(&instance_id, |watch| watch.instance_clock(now)))
        .unwrap_or(InstanceClockResponse::NotRunning)
}

/// The offset this daemon measured to the clock of a peer daemon, or why it
/// has none.
pub(crate) type PeerClock = std::result::Result<ClockOffset, String>;

/// The offset between the clock of this daemon and the clock of each peer
/// daemon it compares delivery times with. A measured offset is kept for
/// [`CLOCK_OFFSET_LIFETIME`], so the daemon measures the clock of a peer when
/// `stack_topics` needs it and no more often than that. Cloning it shares the
/// same offsets.
#[derive(Clone)]
pub(crate) struct PeerClocks(Arc<PeerClocksInner>);

struct PeerClocksInner {
    messenger: MessengerHandle,
    core_node_name: String,
    instance_id: String,
    /// The clock of this daemon, which stamps its end of each exchange.
    local: Arc<dyn ClockSource>,
    time: TimeSource,
    /// The budget of one exchange.
    exchange_timeout: Duration,
    measured: Mutex<HashMap<String, MeasuredOffset>>,
}

/// The offset to one peer daemon, and when the daemon measured it.
#[derive(Debug, Clone, Copy)]
struct MeasuredOffset {
    offset: ClockOffset,
    at: Instant,
}

impl PeerClocks {
    pub(crate) fn new(
        messenger: MessengerHandle,
        core_node_name: &str,
        instance_id: &str,
        local: Arc<dyn ClockSource>,
        time: TimeSource,
        exchange_timeout: Duration,
    ) -> Self {
        Self(Arc::new(PeerClocksInner {
            messenger,
            core_node_name: core_node_name.to_owned(),
            instance_id: instance_id.to_owned(),
            local,
            time,
            exchange_timeout,
            measured: Mutex::default(),
        }))
    }

    /// The offset from the clock of this daemon to the clock of the daemon of
    /// `peer`: the one it measured in the last [`CLOCK_OFFSET_LIFETIME`], or
    /// one it measures now. A peer whose clock gives no answer is not kept, so
    /// the next call asks it again.
    pub(crate) async fn clock_of(&self, peer: &str) -> PeerClock {
        let now = self.0.time.now();
        let kept = self.0.measured.lock().get(peer).copied();
        if let Some(kept) = kept
            && now.saturating_duration_since(kept.at) < CLOCK_OFFSET_LIFETIME
        {
            return Ok(kept.offset);
        }
        let sync = self.measure(peer).await?;
        let offset = ClockOffset {
            offset_ns: sync.offset_ns,
            round_trip_ns: sync.round_trip_delay_ns,
        };
        self.0
            .measured
            .lock()
            .insert(peer.to_owned(), MeasuredOffset { offset, at: now });
        Ok(offset)
    }

    /// The clock exchange with the shortest round trip among
    /// [`CLOCK_EXCHANGES`] with the daemon of `peer`. A peer that does not
    /// answer an exchange is not asked again: with no answer to the first
    /// one it has no clock to give, and after it the daemon keeps the best
    /// of the exchanges it has. A peer that answers slowly is not asked
    /// again either, once the measurement took the budget of one exchange.
    /// So one measurement lasts less than the budgets of two exchanges, and
    /// the answer to `stack_topics` does not wait longer for a slow peer.
    async fn measure(&self, peer: &str) -> std::result::Result<ClockSync, String> {
        let inner = &self.0;
        let started = inner.time.now();
        let mut best = self
            .exchange(peer)
            .await
            .map_err(|error| error.to_string())?;
        for _ in 1..CLOCK_EXCHANGES {
            let took = inner.time.now().saturating_duration_since(started);
            if took >= inner.exchange_timeout {
                break;
            }
            let Ok(sync) = self.exchange(peer).await else {
                break;
            };
            if sync.round_trip_delay_ns < best.round_trip_delay_ns {
                best = sync;
            }
        }
        Ok(best)
    }

    async fn exchange(&self, peer: &str) -> peppylib::PeppyResult<ClockSync> {
        let inner = &self.0;
        inner
            .time
            .bounded(
                inner.exchange_timeout,
                |budget| {
                    synchronize_with_core_node(
                        &inner.messenger,
                        &inner.core_node_name,
                        &inner.instance_id,
                        peer,
                        inner.local.as_ref(),
                        budget,
                    )
                },
                unanswered(None, ServiceId::Clock.name()),
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::tests::started_mock_messenger;
    use config::failure_kind::PeppyFailureKind;
    use core_node_api::encoding::{ClockRequest, ClockResponse};
    use node_stack::ManualTime;
    use peppylib::clock::ClockSourceError;
    use peppylib::messaging::Failure;
    use peppylib::runtime::TaskHandle;
    use std::collections::VecDeque;

    const OWN: &str = "core_a";
    const PEER: &str = "core_b";

    /// The clock of this daemon, which reads the times a test wrote for it,
    /// in order: two for each exchange, its start and its end.
    struct ScriptedClock(Mutex<VecDeque<u64>>);

    impl ScriptedClock {
        fn reading(times: &[u64]) -> Arc<Self> {
            Arc::new(Self(Mutex::new(times.iter().copied().collect())))
        }

        fn read(&self) -> usize {
            self.0.lock().len()
        }
    }

    impl ClockSource for ScriptedClock {
        fn now_ns(&self) -> std::result::Result<u64, ClockSourceError> {
            self.0.lock().pop_front().ok_or(ClockSourceError::NotReady)
        }
    }

    /// Serves the `clock` service of the daemon of [`PEER`]: each request
    /// takes the next of `answers`, the times at which the peer received it
    /// and answered it on its own clock, or fails once they are used up.
    async fn peer_clock(
        messenger: &MessengerHandle,
        answers: &[(u64, u64)],
    ) -> TaskHandle<peppylib::PeppyResult<()>> {
        let mut endpoint = ServiceMessenger::listen(
            messenger,
            PEER,
            "peer_daemon",
            SenderTarget::node(PEER, names::CORE_NODE_TAG).expect("a core node target"),
            ServiceId::Clock.name(),
        )
        .await
        .expect("the peer daemon listens");
        let answers = Mutex::new(answers.iter().copied().collect::<VecDeque<_>>());
        peppylib::runtime::spawn(async move {
            endpoint
                .handle_requests(move |request| {
                    let next = answers.lock().pop_front();
                    std::future::ready(answer_clock(&request, next))
                })
                .await
        })
    }

    fn answer_clock(request: &ServiceRequestContext, times: Option<(u64, u64)>) -> ServiceAnswer {
        let (received, answered) = times.ok_or_else(|| {
            Failure::new(PeppyFailureKind::AttemptFailed, "the peer clock stopped")
        })?;
        let request = ClockRequest::decode(request.message().payload_bytes().as_ref())
            .expect("a clock request");
        ClockResponse::new(request.client_send_time, received, answered)
            .encode()
            .map_err(|error| Failure::new(PeppyFailureKind::AttemptFailed, error.to_string()))
    }

    fn peer_clocks(
        messenger: &MessengerHandle,
        local: Arc<ScriptedClock>,
        time: &ManualTime,
    ) -> PeerClocks {
        PeerClocks::new(
            messenger.clone(),
            OWN,
            "own_daemon",
            local,
            TimeSource::Manual(time.clone()),
            Duration::from_secs(1),
        )
    }

    /// Five exchanges with the clock of a peer that leads by 5000 ns. The
    /// offset of each one is wrong by half the difference between its two
    /// legs, so the exchange with the shortest round trip is the one kept.
    #[tokio::test]
    async fn the_offset_is_the_one_of_the_exchange_with_the_shortest_round_trip() {
        let messenger = started_mock_messenger().await;
        // Each exchange: sent at t0, received at t3 on this clock, and
        // received and answered at one moment on the peer's clock.
        let local = ScriptedClock::reading(&[
            1_000, 1_900, // round trip 900
            2_000, 2_400, // round trip 400
            3_000, 3_100, // round trip 100
            4_000, 4_700, // round trip 700
            5_000, 5_300, // round trip 300
        ]);
        let _peer = peer_clock(
            &messenger,
            &[
                (6_800, 6_800),   // offset 5350: a slow way out
                (7_100, 7_100),   // offset 4900
                (8_050, 8_050),   // offset 5000: the two legs take 50 each
                (9_100, 9_100),   // offset 4750
                (10_200, 10_200), // offset 5050
            ],
        )
        .await;
        let clocks = peer_clocks(&messenger, Arc::clone(&local), &ManualTime::new());
        assert_eq!(
            clocks.clock_of(PEER).await,
            Ok(ClockOffset {
                offset_ns: 5_000,
                round_trip_ns: 100,
            })
        );
        assert_eq!(local.read(), 0, "five exchanges read the clock ten times");
    }

    /// A measured offset is used for 30 s with no new exchange, and measured
    /// again after that.
    #[tokio::test]
    async fn a_measured_offset_is_kept_for_its_lifetime() {
        let messenger = started_mock_messenger().await;
        let time = ManualTime::new();
        let first = [
            1_000, 1_100, 2_000, 2_100, 3_000, 3_100, 4_000, 4_100, 5_000, 5_100,
        ];
        let second = [9_000, 9_200];
        let local = ScriptedClock::reading(&[first.as_slice(), second.as_slice()].concat());
        let _peer = peer_clock(
            &messenger,
            &[
                (1_050, 1_050),
                (2_050, 2_050),
                (3_050, 3_050),
                (4_050, 4_050),
                (5_050, 5_050),
                // After the lifetime: the clock of the peer now leads by 700.
                (9_800, 9_800),
            ],
        )
        .await;
        let clocks = peer_clocks(&messenger, Arc::clone(&local), &time);
        let measured = Ok(ClockOffset {
            offset_ns: 0,
            round_trip_ns: 100,
        });
        assert_eq!(clocks.clock_of(PEER).await, measured);

        let one_tick = Duration::from_nanos(1);
        time.advance(CLOCK_OFFSET_LIFETIME.saturating_sub(one_tick));
        assert_eq!(clocks.clock_of(PEER).await, measured);
        assert_eq!(
            local.read(),
            second.len(),
            "no exchange inside the lifetime"
        );

        time.advance(one_tick);
        assert_eq!(
            clocks.clock_of(PEER).await,
            Ok(ClockOffset {
                offset_ns: 700,
                round_trip_ns: 200,
            }),
            "one exchange answered, and the one after it failed"
        );
    }

    /// A peer that stops answering is not asked again: the measurement ends
    /// at the first exchange with no answer and keeps the best one it has, so
    /// it waits for one answer that does not come at the most.
    #[tokio::test]
    async fn a_peer_that_stops_answering_ends_the_measurement() {
        let messenger = started_mock_messenger().await;
        let local = ScriptedClock::reading(&[
            1_000, 1_400, // round trip 400
            2_000, 2_200, // round trip 200
            3_000, 3_100, 4_000, 4_100, 5_000, 5_100,
        ]);
        let _peer = peer_clock(&messenger, &[(1_700, 1_700), (2_600, 2_600)]).await;
        let clocks = peer_clocks(&messenger, Arc::clone(&local), &ManualTime::new());
        assert_eq!(
            clocks.clock_of(PEER).await,
            Ok(ClockOffset {
                offset_ns: 500,
                round_trip_ns: 200,
            })
        );
        assert_eq!(
            local.read(),
            5,
            "two exchanges answered, the third one started, and no other was tried"
        );
    }

    /// A peer that answers slowly is not asked for each of its exchanges: the
    /// measurement ends once it took the budget of one exchange, and keeps
    /// the best exchange it has.
    #[tokio::test]
    async fn a_slow_peer_ends_the_measurement_at_the_budget_of_one_exchange() {
        /// How long the peer takes for each answer: the budget of one
        /// exchange is 1 s, so the second answer comes after it.
        const ANSWER_TIME: Duration = Duration::from_millis(600);
        let messenger = started_mock_messenger().await;
        let time = ManualTime::new();
        let local = ScriptedClock::reading(&[
            1_000, 1_400, // round trip 400
            2_000, 2_200, // round trip 200
            3_000, 3_100, 4_000, 4_100, 5_000, 5_100,
        ]);
        let mut endpoint = ServiceMessenger::listen(
            &messenger,
            PEER,
            "peer_daemon",
            SenderTarget::node(PEER, names::CORE_NODE_TAG).expect("a core node target"),
            ServiceId::Clock.name(),
        )
        .await
        .expect("the peer daemon listens");
        let _peer = peppylib::runtime::spawn({
            let time = time.clone();
            async move {
                endpoint
                    .handle_requests(move |request| {
                        // The time of the daemon moves while the peer answers.
                        time.advance(ANSWER_TIME);
                        std::future::ready(answer_clock(&request, Some((1_700, 1_700))))
                    })
                    .await
            }
        });

        let clocks = peer_clocks(&messenger, Arc::clone(&local), &time);
        assert!(matches!(
            clocks.clock_of(PEER).await,
            Ok(ClockOffset {
                round_trip_ns: 200,
                ..
            })
        ));
        assert_eq!(
            local.read(),
            6,
            "two exchanges, which took 1.2 s together, and no third one"
        );
    }

    /// A peer whose clock gives no answer is unreachable, with the reason,
    /// and is asked again at the next call.
    #[tokio::test]
    async fn a_peer_with_no_clock_is_unreachable_and_is_asked_again() {
        let messenger = started_mock_messenger().await;
        let local = ScriptedClock::reading(&[1_000, 2_000, 2_400]);
        let clocks = peer_clocks(&messenger, Arc::clone(&local), &ManualTime::new());
        let Err(reason) = clocks.clock_of(PEER).await else {
            panic!("no daemon serves the clock of the peer");
        };
        assert!(!reason.is_empty());
        assert_eq!(local.read(), 2, "one exchange was tried, and no other");

        let _peer = peer_clock(&messenger, &[(2_700, 2_700)]).await;
        assert_eq!(
            clocks.clock_of(PEER).await,
            Ok(ClockOffset {
                offset_ns: 500,
                round_trip_ns: 400,
            })
        );
    }

    // ─── The clock of a producer of another core node ────────────────────

    fn camera() -> ProducerRef {
        ProducerRef::new(PEER, "camera_1")
    }

    fn peer_leading_by(offset_ns: i64) -> ClockOffset {
        ClockOffset {
            offset_ns,
            round_trip_ns: 400,
        }
    }

    /// A producer that reads the clock of its daemon reads the clock this
    /// daemon measured; one in the VM of its daemon reads that clock plus
    /// the offset of the VM, and the two uncertainties add up.
    #[test]
    fn the_clock_of_a_remote_producer_is_the_clock_of_its_daemon_then_of_its_vm() {
        assert_eq!(
            remote_clock(
                &camera(),
                &Ok(peer_leading_by(5_000)),
                Ok(InstanceClockResponse::DaemonClock)
            ),
            Some(StampClock::Remote(Ok(Correction {
                offset_ns: 5_000,
                uncertainty_ns: 200,
            })))
        );
        assert_eq!(
            remote_clock(
                &camera(),
                &Ok(peer_leading_by(5_000)),
                Ok(InstanceClockResponse::VmClock(ClockOffset {
                    offset_ns: -40_000_000,
                    round_trip_ns: 1_000_000,
                }))
            ),
            Some(StampClock::Remote(Ok(Correction {
                offset_ns: -39_995_000,
                uncertainty_ns: 500_200,
            })))
        );
    }

    /// A producer that the daemon of its core node does not run is gone.
    #[test]
    fn a_remote_producer_that_its_daemon_does_not_run_is_gone() {
        assert_eq!(
            remote_clock(
                &camera(),
                &Ok(peer_leading_by(0)),
                Ok(InstanceClockResponse::NotRunning)
            ),
            None
        );
    }

    /// With no comparison, the note says which clock is missing: the clock
    /// of the peer daemon first, as nothing is corrected without it.
    #[test]
    fn a_remote_producer_with_no_comparison_has_the_note_of_the_missing_clock() {
        let note = |peer: &PeerClock, instance| match remote_clock(&camera(), peer, instance) {
            Some(StampClock::Remote(Err(note))) => note,
            other => panic!("no comparison, got {other:?}"),
        };
        let unreachable: PeerClock = Err("no answer in 2 s".to_owned());
        assert_eq!(
            note(&unreachable, Ok(InstanceClockResponse::DaemonClock)),
            "the clock of core node `core_b` gave no answer (no answer in 2 s), so the delivery \
             times cannot be corrected; synchronize the machines with PTP or NTP"
        );
        assert_eq!(
            note(&unreachable, Err("no answer".to_owned())),
            note(&unreachable, Ok(InstanceClockResponse::DaemonClock)),
        );
        assert_eq!(
            note(
                &Ok(peer_leading_by(0)),
                Ok(InstanceClockResponse::Unmeasured {
                    reason: "no answer of its node yet".to_owned(),
                })
            ),
            "core node `core_b` has not measured the clock of the VM in which instance \
             `camera_1` runs (no answer of its node yet), so the delivery times cannot be \
             corrected"
        );
        assert_eq!(
            note(&Ok(peer_leading_by(0)), Err("no answer in 2 s".to_owned())),
            "core node `core_b` gave no answer about the clock of instance `camera_1` (no answer \
             in 2 s), so the delivery times cannot be corrected"
        );
    }

    // ─── The clock of an instance of this daemon ─────────────────────────

    /// The daemon answers for an instance it follows from its watch, and an
    /// instance it does not follow does not run on it.
    #[test]
    fn the_daemon_answers_for_the_clock_of_the_instances_it_follows() {
        use crate::services::node::topic_watch::{ClockHost, InstanceTopics, InstanceWatch};
        let watches = TopicWatches::default();
        let watch = |instance_id: &str, clock_host| {
            InstanceWatch::new(
                ProducerRef::new(OWN, instance_id),
                "camera",
                "v1",
                InstanceTopics::default(),
                clock_host,
            )
        };
        let name = |instance_id: &str| Name::new(instance_id).expect("a valid id");
        let _native = watches.follow(name("native_1"), watch("native_1", ClockHost::Machine));
        let _boxed = watches.follow(name("boxed_1"), watch("boxed_1", ClockHost::Vm));
        let now = Instant::now();
        assert_eq!(
            instance_clock(&watches, "native_1", now),
            InstanceClockResponse::DaemonClock
        );
        assert!(matches!(
            instance_clock(&watches, "boxed_1", now),
            InstanceClockResponse::Unmeasured { .. }
        ));
        assert_eq!(
            instance_clock(&watches, "gone_1", now),
            InstanceClockResponse::NotRunning
        );
        assert_eq!(
            instance_clock(&watches, "not a valid id", now),
            InstanceClockResponse::NotRunning
        );
    }
}
