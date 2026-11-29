//! Background monitor of the topics of a running node instance.
//!
//! The core node asks every running instance for what its node measured of
//! its topics (`node_topic_stats`) on a fixed cadence, and takes each answer
//! into the watch of the instance, which follows the rate of each topic and
//! judges it against its declared rate (see `topic_watch`). The monitor
//! records the topics the instance publishes below their declared rate on the
//! instance, which `stack list` shows as `degraded`, and writes one line of
//! the stack log when a topic falls below its rate and one when it is back.
//!
//! The monitor never touches the liveness of the instance: a slow topic does
//! not make the instance `unhealthy`, and never causes a kill or a restart. A
//! request the node does not answer leaves the watch as it is; whether the
//! node is alive is for the health monitor to say. The monitor judges an
//! instance only while its process runs and no stop claimed it, and an
//! instance that no monitor judges has no flagged topic.

use super::common::unanswered;
use super::stack_log::{StackLog, StackLogEvent};
use super::topic_watch::{InstanceWatch, RateEdge, TopicWatches};
use config::node::PairingParticipantDependency;
use config::runtime::Name;
use core_node_api::ServiceId;
use core_node_api::encoding::{NodeTopicStatsRequest, NodeTopicStatsResponse};
use node_stack::{NodeStack, TimeSource, TrackedNodeInstance, pairing_slot_view};
use peppylib::messaging::{ProducerRef, SenderTarget, ServiceTarget};
use peppylib::{MessengerHandle, PeppyResult, ServiceMessenger};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// Cadence of the per-instance topic monitor, whose durations run on the time
/// of the stack.
#[derive(Clone, Copy, Debug)]
pub struct TopicMonitorPolicy {
    /// Pause between two requests to the same instance.
    pub interval: Duration,
    /// Budget for one request to a node for its topic measurements, and for
    /// one clock exchange with a peer daemon. A request with no answer
    /// inside it gives no measurement.
    pub timeout: Duration,
}

/// The topic monitors of a daemon: their cadence, and the watches they share
/// with `stack_topics`.
#[derive(Debug, Clone)]
pub(crate) struct TopicMonitoring {
    pub(crate) policy: TopicMonitorPolicy,
    pub(crate) watches: TopicWatches,
}

impl TopicMonitoring {
    pub(crate) fn new(policy: TopicMonitorPolicy) -> Self {
        Self {
            policy,
            watches: TopicWatches::default(),
        }
    }
}

/// The node of one instance, as a request for its topic measurements
/// addresses it.
#[derive(Debug, Clone)]
pub(crate) struct MeasuredNode {
    pub(crate) messenger: MessengerHandle,
    /// The core node the daemon calls as, and its instance id.
    pub(crate) core_node_name: String,
    pub(crate) caller_instance_id: String,
    pub(crate) node_name: String,
    pub(crate) node_tag: String,
    pub(crate) instance_id: Name,
}

impl MeasuredNode {
    /// Asks the node for what it measured of its topics, with the delivery
    /// times of each source when `delivery_samples` is set, and waits at most
    /// `timeout` on `time` for the answer.
    pub(crate) async fn topic_stats(
        &self,
        delivery_samples: bool,
        time: &TimeSource,
        timeout: Duration,
    ) -> PeppyResult<NodeTopicStatsResponse> {
        let service = ServiceId::NodeTopicStats.name();
        let request = NodeTopicStatsRequest { delivery_samples }.encode()?;
        let producer = ProducerRef::new(self.core_node_name.as_str(), self.instance_id.as_str());
        let reply = time
            .bounded(
                timeout,
                |budget| {
                    ServiceMessenger::poll(
                        &self.messenger,
                        &self.core_node_name,
                        &self.caller_instance_id,
                        SenderTarget::node_from_validated(&self.node_name, &self.node_tag),
                        service,
                        ServiceTarget::Producer(&producer),
                        request,
                        budget,
                    )
                },
                unanswered(Some(self.instance_id.as_str()), service),
            )
            .await?;
        Ok(NodeTopicStatsResponse::decode(
            reply.payload_bytes().as_ref(),
        )?)
    }
}

pub(crate) struct TopicMonitorParams {
    pub(crate) node: MeasuredNode,
    pub(crate) node_stack: Arc<NodeStack>,
    pub(crate) stack_log: StackLog,
    /// The cadence of the monitor, and the watches of the daemon, which take
    /// the watch of this instance for as long as the monitor runs.
    pub(crate) monitoring: TopicMonitoring,
    pub(crate) watch: InstanceWatch,
    /// The pairing slots of the node, whose peers decide the keys the
    /// instance publishes its pairing topics on.
    pub(crate) pairing_slots: Vec<PairingParticipantDependency>,
    pub(crate) shutdown_token: CancellationToken,
    /// Cancelled by the instance's exit watcher once its process exits on its
    /// own, so the monitor stops the moment the process is gone.
    pub(crate) instance_done: CancellationToken,
}

/// Spawns a background task of the instance that asks its node for its topic
/// measurements every [`TopicMonitorPolicy::interval`], on the time of the
/// stack, and follows them in the watch of the instance.
///
/// The task exits when the instance is no longer in the stack, when a stop
/// claims it, when `instance_done` is cancelled, or when `shutdown_token` is
/// cancelled. The watch of the instance leaves the watches of the daemon
/// with it, and the instance then has no flagged topic: a topic is judged
/// only while its process runs and no stop is in progress, as a node that
/// shuts down publishes no more.
pub(crate) fn spawn_topic_monitor(p: TopicMonitorParams) {
    let tasks = p.node_stack.instance_tasks().clone();
    let instance_id = p.node.instance_id.clone();
    tasks.spawn(&instance_id, async move {
        let time = p.node_stack.time().clone();
        let TopicMonitoring { policy, watches } = p.monitoring;
        // The clone shares the stopping flag and the list of flagged topics
        // of the process this monitor follows.
        let Some(instance) = p.node_stack.find_by_instance_id(&p.node.instance_id) else {
            return;
        };
        let _flagged_topics = ClearedAtTheEnd(&instance);
        let _following = watches.follow(p.node.instance_id.clone(), p.watch);
        loop {
            tokio::select! {
                () = p.shutdown_token.cancelled() => return,
                () = p.instance_done.cancelled() => return,
                () = time.sleep(policy.interval) => {}
            }
            if !is_judged(&p.node_stack, &instance) {
                return;
            }
            let answer = tokio::select! {
                biased;
                () = p.shutdown_token.cancelled() => return,
                () = p.instance_done.cancelled() => return,
                answer = p.node.topic_stats(false, &time, policy.timeout) => answer,
            };
            let answer = match answer {
                Ok(answer) => answer,
                Err(error) => {
                    debug!(
                        "Topic monitor: instance '{}' gave no topic measurement: {error}",
                        p.node.instance_id
                    );
                    continue;
                }
            };
            let pairing_slots = pairing_slot_view(
                &p.node.core_node_name,
                p.node.instance_id.as_str(),
                &p.pairing_slots,
                &p.node_stack.live_pairs(),
            );
            // A stop that claimed the instance while its node answered: the
            // counts of a node that shuts down say nothing of its topics.
            if !is_judged(&p.node_stack, &instance) {
                return;
            }
            let Some(observed) = watches.observe(&p.node.instance_id, &answer, &pairing_slots)
            else {
                return;
            };
            instance.set_flagged_topics(observed.flagged);
            for change in observed.changes {
                let flagged = change.flagged;
                let event = match change.edge {
                    RateEdge::FellBelow => StackLogEvent::TopicBelowRate {
                        topic: flagged.topic,
                        declared: flagged.declared_hz,
                        measured: flagged.measured_hz,
                    },
                    RateEdge::Recovered => StackLogEvent::TopicRateRecovered {
                        topic: flagged.topic,
                        declared: flagged.declared_hz,
                        measured: flagged.measured_hz,
                    },
                    RateEdge::PeerLeft => StackLogEvent::TopicPeerLeft {
                        topic: flagged.topic,
                        declared: flagged.declared_hz,
                    },
                };
                let line = format!(
                    "Topic monitor: instance '{}' of node '{}:{}' {}",
                    p.node.instance_id,
                    p.node.node_name,
                    p.node.node_tag,
                    p.stack_log.outcome(&event)
                );
                match change.edge {
                    RateEdge::FellBelow => tracing::warn!("{line}"),
                    RateEdge::Recovered | RateEdge::PeerLeft => tracing::info!("{line}"),
                }
                p.stack_log.record(&event);
            }
        }
    });
}

/// Whether the monitor of `instance` still judges its topics: the instance
/// is in the stack, and no stop claimed it.
fn is_judged(node_stack: &NodeStack, instance: &TrackedNodeInstance) -> bool {
    if instance.is_stopping() {
        return false;
    }
    let in_stack = node_stack
        .find_by_instance_id(instance.instance_id())
        .is_some();
    if !in_stack {
        debug!(
            "Topic monitor: instance '{}' no longer in stack, exiting",
            instance.instance_id()
        );
    }
    in_stack
}

/// Empties the list of flagged topics of an instance when its monitor ends,
/// so an instance whose topics no monitor judges shows none.
struct ClearedAtTheEnd<'a>(&'a TrackedNodeInstance);

impl Drop for ClearedAtTheEnd<'_> {
    fn drop(&mut self) {
        self.0.set_flagged_topics(Vec::new());
    }
}
