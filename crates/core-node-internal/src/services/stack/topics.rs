//! The `stack_topics` service: what this daemon measured of the topics of the
//! instances it runs.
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
//! A delivery time is the wall time of the arrival less the wall time the
//! producer stamped. A producer on another core node stamps with another
//! clock, so this daemon measures the offset between its clock and the clock
//! of the daemon of that core node ([`PeerClocks`]) and corrects each
//! delivery time with it.

use crate::Result;
use crate::services::current_host_name;
use crate::services::node::common::unanswered;
use crate::services::node::topic_monitor::{MeasuredNode, TopicMonitoring};
use crate::services::node::topic_watch::ProducerClock;
use crate::services::response::into_service_answer;
use config::runtime::Name;
use core_node_api::encoding::{
    NodeTopicStatsResponse, StackTopicsRequest, StackTopicsResponse, UnmeasuredInstance,
};
use core_node_api::{ServiceId, names};
use futures::future::join_all;
use node_stack::{NodeStack, TimeSource};
use parking_lot::Mutex;
use peppylib::clock::{ClockSource, ClockSync, synchronize_with_core_node};
use peppylib::messaging::{SenderTarget, ServiceAnswer, ServiceRequestContext};
use peppylib::types::Payload;
use peppylib::{MessengerHandle, ServiceMessenger};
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
/// How long a measured offset is used before the daemon measures it again.
const CLOCK_OFFSET_LIFETIME: Duration = Duration::from_secs(30);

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
    let measured = join_all(
        context
            .monitoring
            .watches
            .instance_ids()
            .into_iter()
            .map(|instance_id| measure_instance(context, time, instance_id)),
    )
    .await;

    let peers: BTreeSet<String> = measured
        .iter()
        .filter_map(|instance| {
            let answer = instance.answer.as_ref().ok()?;
            context
                .monitoring
                .watches
                .read(&instance.instance_id, |watch| {
                    watch.peer_core_nodes(answer, &context.core_node_name)
                })
        })
        .flatten()
        .collect();
    let peer_clocks: HashMap<String, ProducerClock> =
        join_all(peers.into_iter().map(async |peer: String| {
            let clock = context.clocks.clock_of(&peer).await;
            (peer, clock)
        }))
        .await
        .into_iter()
        .collect();
    // The clock of each peer the answers name was asked just above. A peer
    // with no clock here is one the daemon did not ask: its delivery times
    // are never taken as exact.
    let clock_of = |core_node: &str| {
        if core_node == context.core_node_name {
            return ProducerClock::SameHost;
        }
        peer_clocks
            .get(core_node)
            .cloned()
            .unwrap_or_else(|| ProducerClock::Unreachable {
                core_node: core_node.to_owned(),
                reason: String::from("the daemon did not ask it"),
            })
    };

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
        let Some((published, node_name, node_tag)) =
            context
                .monitoring
                .watches
                .read(&instance.instance_id, |watch| {
                    (
                        watch.published_topics(),
                        watch.node_name().to_owned(),
                        watch.node_tag().to_owned(),
                    )
                })
        else {
            continue;
        };
        response.published.extend(published);
        match instance.answer {
            Ok(answer) => {
                let subscriptions = context
                    .monitoring
                    .watches
                    .read(&instance.instance_id, |watch| {
                        watch.subscriptions(&answer, &clock_of)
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
    offset_ns: i64,
    round_trip_ns: u64,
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

    /// How the clock of the daemon of `peer` compares with the clock of this
    /// daemon: the offset it measured in the last [`CLOCK_OFFSET_LIFETIME`],
    /// or one it measures now. A peer whose clock gives no answer is not
    /// kept, so the next call asks it again.
    pub(crate) async fn clock_of(&self, peer: &str) -> ProducerClock {
        let now = self.0.time.now();
        let kept = self.0.measured.lock().get(peer).copied();
        if let Some(kept) = kept
            && now.saturating_duration_since(kept.at) < CLOCK_OFFSET_LIFETIME
        {
            return kept.clock();
        }
        match self.measure(peer).await {
            Ok(sync) => {
                let measured = MeasuredOffset {
                    offset_ns: sync.offset_ns,
                    round_trip_ns: sync.round_trip_delay_ns,
                    at: now,
                };
                self.0.measured.lock().insert(peer.to_owned(), measured);
                measured.clock()
            }
            Err(reason) => ProducerClock::Unreachable {
                core_node: peer.to_owned(),
                reason,
            },
        }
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

impl MeasuredOffset {
    fn clock(self) -> ProducerClock {
        ProducerClock::Peer {
            offset_ns: self.offset_ns,
            round_trip_ns: self.round_trip_ns,
        }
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
            ProducerClock::Peer {
                offset_ns: 5_000,
                round_trip_ns: 100,
            }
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
        let measured = ProducerClock::Peer {
            offset_ns: 0,
            round_trip_ns: 100,
        };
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
            ProducerClock::Peer {
                offset_ns: 700,
                round_trip_ns: 200,
            },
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
            ProducerClock::Peer {
                offset_ns: 500,
                round_trip_ns: 200,
            }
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
            ProducerClock::Peer {
                round_trip_ns: 200,
                ..
            }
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
        let ProducerClock::Unreachable { core_node, reason } = clocks.clock_of(PEER).await else {
            panic!("no daemon serves the clock of the peer");
        };
        assert_eq!(core_node, PEER);
        assert!(!reason.is_empty());
        assert_eq!(local.read(), 2, "one exchange was tried, and no other");

        let _peer = peer_clock(&messenger, &[(2_700, 2_700)]).await;
        assert_eq!(
            clocks.clock_of(PEER).await,
            ProducerClock::Peer {
                offset_ns: 500,
                round_trip_ns: 400,
            }
        );
    }
}
