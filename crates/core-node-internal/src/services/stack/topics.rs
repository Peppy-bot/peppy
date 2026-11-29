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
    let clock_of = |core_node: &str| {
        peer_clocks
            .get(core_node)
            .cloned()
            .unwrap_or(ProducerClock::SameHost)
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
    /// answer the first one is not asked again; an exchange that fails after
    /// one that succeeded is left out.
    async fn measure(&self, peer: &str) -> std::result::Result<ClockSync, String> {
        let mut best = self
            .exchange(peer)
            .await
            .map_err(|error| error.to_string())?;
        for _ in 1..CLOCK_EXCHANGES {
            let Ok(sync) = self.exchange(peer).await else {
                continue;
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
