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
//! Each request is also a clock exchange: the answer holds the wall times at
//! which the node took and answered it, which the monitor compares with the
//! wall times of the daemon when it sent the request and received the
//! answer. The watch of a node in the VM of the containers keeps the
//! exchanges, which measure the clock of the VM.
//!
//! The monitor never touches the liveness of the instance: a slow topic does
//! not make the instance `unhealthy`, and never causes a kill or a restart. A
//! request the node does not answer leaves the watch as it is; whether the
//! node is alive is for the health monitor to say. The monitor judges an
//! instance only while its process runs and no stop claimed it, and an
//! instance that no monitor judges has no flagged topic.

use super::common::unanswered;
use super::contract_links::ContractLinkCoordinator;
use super::stack_log::{StackLog, StackLogEvent};
use super::topic_watch::{
    ClockExchange, InstanceWatch, RateEdge, SlotLinks, TopicRateChange, TopicWatches,
};
use config::node::PairingParticipantDependency;
use config::runtime::Name;
use core_node_api::ServiceId;
use core_node_api::encoding::{
    AnswerWallTimes, ClockOffset, ClockResponse, NodeTopicStatsRequest, NodeTopicStatsResponse,
};
use node_stack::{NodeStack, TimeSource, TrackedNodeInstance, pairing_slot_view};
use peppylib::clock::{ClockSource, ClockSync};
use peppylib::messaging::{ProducerRef, SenderTarget, ServiceTarget};
use peppylib::{MessengerHandle, PeppyResult, ServiceMessenger};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// Cadence of the per-instance topic monitor, whose durations run on the time
/// of the stack.
#[derive(Clone, Copy, Debug)]
pub struct TopicMonitorPolicy {
    /// Pause between two requests to the same instance.
    pub interval: Duration,
    /// Budget for one request to a node for its topic measurements, for one
    /// clock exchange with a peer daemon, and for one question to a peer
    /// daemon about the clock of its instance. A request with no answer
    /// inside it gives no measurement.
    pub timeout: Duration,
}

impl TopicMonitorPolicy {
    /// The longest the daemon takes to answer `stack_topics`: it asks each
    /// node for its measurements and lists the live core nodes at once,
    /// within one [`Self::timeout`]; then it measures the clock of each peer
    /// daemon, which ends before two of them, while it asks each peer daemon
    /// about the clock of each of its instances, within one.
    pub const fn stack_topics_answer_bound(&self) -> Duration {
        self.timeout.saturating_mul(3)
    }
}

/// The topic monitors of a daemon: their cadence, the watches they share with
/// `stack_topics`, and the wall clock of the daemon.
#[derive(Clone)]
pub(crate) struct TopicMonitoring {
    pub(crate) policy: TopicMonitorPolicy,
    pub(crate) watches: TopicWatches,
    /// The wall clock of the machine of the daemon, which stamps the end of
    /// the daemon of each clock exchange with a node.
    pub(crate) wall: Arc<dyn ClockSource>,
}

impl TopicMonitoring {
    pub(crate) fn new(policy: TopicMonitorPolicy, wall: Arc<dyn ClockSource>) -> Self {
        Self {
            policy,
            watches: TopicWatches::default(),
            wall,
        }
    }
}

impl std::fmt::Debug for TopicMonitoring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TopicMonitoring")
            .field("policy", &self.policy)
            .field("watches", &self.watches)
            .finish_non_exhaustive()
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

    /// Asks the node for what it measured of its topics, as
    /// [`Self::topic_stats`] does, and gives with the answer the clock
    /// exchange the request made: `wall` stamps the moments the daemon sent
    /// the request and received the answer, and `time` gives the moment of
    /// the exchange on the time of the stack.
    pub(crate) async fn topic_stats_with_exchange(
        &self,
        time: &TimeSource,
        timeout: Duration,
        wall: &dyn ClockSource,
    ) -> PeppyResult<(NodeTopicStatsResponse, Option<ClockExchange>)> {
        let sent_ns = wall.now_ns().ok();
        let answer = self.topic_stats(false, time, timeout).await?;
        let received_ns = wall.now_ns().ok();
        let exchange = clock_exchange(sent_ns, answer.wall_times, received_ns, time.now());
        Ok((answer, exchange))
    }
}

/// The clock exchange of a request the daemon sent at `sent_ns` and whose
/// answer it received at `received_ns`, on its wall clock, which the node took
/// and answered at `node`, on the clock that stamps its messages. `None` when
/// one of the clocks had no time to give.
fn clock_exchange(
    sent_ns: Option<u64>,
    node: Option<AnswerWallTimes>,
    received_ns: Option<u64>,
    at: Instant,
) -> Option<ClockExchange> {
    let (sent_ns, node, received_ns) = (sent_ns?, node?, received_ns?);
    let sync = ClockSync::from_exchange(
        sent_ns,
        ClockResponse::new(sent_ns, node.received_ns, node.answered_ns),
        received_ns,
    );
    Some(ClockExchange {
        at,
        offset: ClockOffset {
            offset_ns: sync.offset_ns,
            round_trip_ns: sync.round_trip_delay_ns,
        },
    })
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
    /// The links to the endpoints of the instance, which decide the ones it
    /// publishes at.
    pub(crate) contract_links: Arc<ContractLinkCoordinator>,
    pub(crate) shutdown_token: CancellationToken,
    /// Cancelled by the instance's exit watcher once its process exits on its
    /// own, so the monitor stops the moment the process is gone.
    pub(crate) instance_done: CancellationToken,
}

/// Spawns a background task of the instance that asks its node for its topic
/// measurements every [`TopicMonitorPolicy::interval`], on the time of the
/// stack, and follows them in the watch of the instance.
///
/// The caller spawns the monitor once the process committed, before the exit
/// watcher of the process exists. The monitor takes the slot of the instance
/// and follows its watch before it returns: no exit of the process, and so no
/// restart that follows one, comes first, so the slot and the watch are the
/// ones of this process. A task that took them when it first ran could take
/// the slot of the next process and replace its watch.
///
/// The task exits when the instance is no longer in the stack, when a stop
/// claims it, when `instance_done` is cancelled, or when `shutdown_token` is
/// cancelled. The watch of the instance leaves the watches of the daemon
/// with it, and the instance then has no flagged topic: a topic is judged
/// only while its process runs and no stop is in progress, as a node that
/// shuts down publishes no more.
pub(crate) fn spawn_topic_monitor(p: TopicMonitorParams) {
    let TopicMonitorParams {
        node,
        node_stack,
        stack_log,
        monitoring:
            TopicMonitoring {
                policy,
                watches,
                wall,
            },
        watch,
        pairing_slots,
        contract_links,
        shutdown_token,
        instance_done,
    } = p;
    debug_assert!(
        !instance_done.is_cancelled(),
        "the monitor of instance '{}' is spawned before its process can exit",
        node.instance_id
    );
    // The clone shares the stopping flag and the list of flagged topics of
    // the process this monitor follows.
    let Some(instance) = node_stack.find_by_instance_id(&node.instance_id) else {
        return;
    };
    let following = watches.follow(node.instance_id.clone(), watch);
    let flagged_topics = ClearedAtTheEnd(instance);
    let tasks = node_stack.instance_tasks().clone();
    let instance_id = node.instance_id.clone();
    tasks.spawn(&instance_id, async move {
        let _following = following;
        let instance = &flagged_topics.0;
        let time = node_stack.time().clone();
        loop {
            tokio::select! {
                () = shutdown_token.cancelled() => return,
                () = instance_done.cancelled() => return,
                () = time.sleep(policy.interval) => {}
            }
            if !is_judged(&node_stack, instance) {
                return;
            }
            let answer = tokio::select! {
                biased;
                () = shutdown_token.cancelled() => return,
                () = instance_done.cancelled() => return,
                answer = node.topic_stats_with_exchange(&time, policy.timeout, wall.as_ref()) => answer,
            };
            let (answer, exchange) = match answer {
                Ok(answer) => answer,
                Err(error) => {
                    debug!(
                        "Topic monitor: instance '{}' gave no topic measurement: {error}",
                        node.instance_id
                    );
                    continue;
                }
            };
            let links = SlotLinks {
                pairing_slots: pairing_slot_view(
                    &node.core_node_name,
                    node.instance_id.as_str(),
                    &pairing_slots,
                    &node_stack.live_pairs(),
                ),
                slot_bindings: node_stack
                    .find_by_instance_id(&node.instance_id)
                    .map_or_default(|current| current.slot_bindings().clone()),
                linked_members: contract_links.linked_members_of(node.instance_id.as_str()),
            };
            // A stop that claimed the instance while its node answered: the
            // counts of a node that shuts down say nothing of its topics.
            if !is_judged(&node_stack, instance) {
                return;
            }
            let Some(observed) =
                watches.observe(&node.instance_id, &answer, &links, exchange)
            else {
                return;
            };
            instance.set_flagged_topics(observed.flagged);
            for change in observed.changes {
                record_rate_change(&node, &stack_log, change);
            }
        }
    });
}

/// Writes the line of the stack log that `change` of a topic of the instance
/// of `node` gives, and traces it.
fn record_rate_change(node: &MeasuredNode, stack_log: &StackLog, change: TopicRateChange) {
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
        node.instance_id,
        node.node_name,
        node.node_tag,
        stack_log.outcome(&event)
    );
    match change.edge {
        RateEdge::FellBelow => tracing::warn!("{line}"),
        RateEdge::Recovered | RateEdge::PeerLeft => tracing::info!("{line}"),
    }
    stack_log.record(&event);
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
struct ClearedAtTheEnd(TrackedNodeInstance);

impl Drop for ClearedAtTheEnd {
    fn drop(&mut self) {
        self.0.set_flagged_topics(Vec::new());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::node::topic_watch::{ClockHost, InstanceTopics};
    use crate::services::tests::started_mock_messenger;
    use daemon_config::consts::PeppyDirs;
    use log_export::LogExporter;
    use node_stack::ManualTime;
    use peppylib::clock::WallClockSource;

    const CORE_NODE: &str = "core_a";
    const INSTANCE: &str = "arm_1";
    const ROOT_CONFIG: &str = r#"{
        peppy_schema: "node/v1",
        manifest: { name: "arm", tag: "v1", description: ["A test node."] },
        interfaces: {},
        execution: {
            language: "rust",
            parameters: {},
            build_cmd: ["true"],
            run_cmd: ["true"],
        },
    }"#;

    /// A stack whose root instance is [`INSTANCE`], running from its start,
    /// on a time that moves only when a test moves it.
    fn stack_running_the_instance(root: &tempfile::TempDir) -> Arc<NodeStack> {
        let root_config =
            config::node::NodeConfigParser::from_content(ROOT_CONFIG).expect("the config parses");
        Arc::new(
            NodeStack::new(root_config, Some(instance_id()), root.path())
                .with_time_source(TimeSource::Manual(ManualTime::new())),
        )
    }

    fn instance_id() -> Name {
        Name::new(INSTANCE).expect("a valid instance id")
    }

    /// The monitor of one process of [`INSTANCE`], whose watch names the
    /// node with `node_tag` so a test tells the watches of two processes
    /// apart.
    async fn monitor(
        root: &tempfile::TempDir,
        node_stack: &Arc<NodeStack>,
        monitoring: &TopicMonitoring,
        node_tag: &str,
        instance_done: &CancellationToken,
    ) -> TopicMonitorParams {
        let messenger = started_mock_messenger().await;
        TopicMonitorParams {
            contract_links: Arc::new(ContractLinkCoordinator::new(
                Arc::clone(node_stack),
                messenger.clone(),
                ProducerRef::new(CORE_NODE, "core_root_inst"),
                CancellationToken::new(),
            )),
            node: MeasuredNode {
                messenger,
                core_node_name: CORE_NODE.to_owned(),
                caller_instance_id: "core_root_inst".to_owned(),
                node_name: "arm".to_owned(),
                node_tag: node_tag.to_owned(),
                instance_id: instance_id(),
            },
            node_stack: Arc::clone(node_stack),
            stack_log: StackLog::for_instance(
                &PeppyDirs::new(root.path()),
                LogExporter::disabled(),
                CORE_NODE,
                INSTANCE,
                "arm",
                node_tag,
                None,
            ),
            monitoring: monitoring.clone(),
            watch: InstanceWatch::new(
                ProducerRef::new(CORE_NODE, INSTANCE),
                "arm",
                node_tag,
                InstanceTopics::default(),
                ClockHost::Machine,
            ),
            pairing_slots: Vec::new(),
            shutdown_token: CancellationToken::new(),
            instance_done: instance_done.clone(),
        }
    }

    fn followed_tag(monitoring: &TopicMonitoring) -> Option<String> {
        monitoring
            .watches
            .read(&instance_id(), |watch| watch.node_tag().to_owned())
    }

    fn idle_monitoring() -> TopicMonitoring {
        TopicMonitoring::new(
            TopicMonitorPolicy {
                interval: Duration::from_secs(1),
                timeout: Duration::from_secs(1),
            },
            Arc::new(WallClockSource),
        )
    }

    /// The watch of a process is followed when its monitor is spawned, before
    /// the task of the monitor first runs.
    #[tokio::test(flavor = "current_thread")]
    async fn the_monitor_follows_the_watch_of_its_process_before_its_task_runs() {
        let root = tempfile::tempdir().unwrap();
        let node_stack = stack_running_the_instance(&root);
        let monitoring = idle_monitoring();
        let params = monitor(
            &root,
            &node_stack,
            &monitoring,
            "v1",
            &CancellationToken::new(),
        )
        .await;

        spawn_topic_monitor(params);

        assert_eq!(monitoring.watches.instance_ids(), vec![instance_id()]);
        assert_eq!(node_stack.instance_tasks().live(&instance_id()), 1);
    }

    /// A process that exits before the task of its monitor first runs, and
    /// whose instance starts again at once: the monitor of the next process
    /// follows its own watch, and the end of the monitor of the process that
    /// exited leaves it.
    #[tokio::test(flavor = "current_thread")]
    async fn the_monitor_of_a_process_that_exited_leaves_the_watch_of_the_next_one() {
        let root = tempfile::tempdir().unwrap();
        let node_stack = stack_running_the_instance(&root);
        let monitoring = idle_monitoring();
        let exited = CancellationToken::new();
        let first = monitor(&root, &node_stack, &monitoring, "first", &exited).await;
        spawn_topic_monitor(first);
        exited.cancel();
        let next = monitor(
            &root,
            &node_stack,
            &monitoring,
            "next",
            &CancellationToken::new(),
        )
        .await;
        spawn_topic_monitor(next);

        // The task of the first monitor runs now, sees its process gone and
        // ends: one task of the instance is left, the one of the next.
        let tasks = node_stack.instance_tasks();
        while tasks.live(&instance_id()) > 1 {
            tokio::task::yield_now().await;
        }

        assert_eq!(followed_tag(&monitoring).as_deref(), Some("next"));
    }

    /// An instance that is no longer in the stack when its monitor is
    /// spawned gets no watch and no task.
    #[tokio::test(flavor = "current_thread")]
    async fn an_instance_out_of_the_stack_gets_no_monitor() {
        let root = tempfile::tempdir().unwrap();
        let root_config =
            config::node::NodeConfigParser::from_content(ROOT_CONFIG).expect("the config parses");
        let node_stack = Arc::new(NodeStack::new(root_config, None, root.path()));
        let monitoring = idle_monitoring();
        let params = monitor(
            &root,
            &node_stack,
            &monitoring,
            "v1",
            &CancellationToken::new(),
        )
        .await;

        spawn_topic_monitor(params);

        assert!(monitoring.watches.instance_ids().is_empty());
        assert_eq!(node_stack.instance_tasks().live(&instance_id()), 0);
    }

    /// The daemon sent the request at 1000 and received the answer at 1300 on
    /// its clock; the node took it at 6000 and answered it at 6100 on its own.
    /// The node took 100 of the 300, so the round trip is 200, and the clock
    /// of the node leads by 4900.
    #[test]
    fn an_answer_with_the_wall_times_of_the_node_is_one_clock_exchange() {
        let at = Instant::now();
        let node = AnswerWallTimes::read(6_000, 6_100);
        assert_eq!(
            clock_exchange(Some(1_000), node, Some(1_300), at),
            Some(ClockExchange {
                at,
                offset: ClockOffset {
                    offset_ns: 4_900,
                    round_trip_ns: 200,
                },
            })
        );
    }

    /// A clock with no time to give, on either side, makes no exchange.
    #[test]
    fn a_missing_wall_time_makes_no_clock_exchange() {
        let at = Instant::now();
        let node = AnswerWallTimes::read(6_000, 6_100);
        for (sent, node, received) in [
            (None, node, Some(1_300)),
            (Some(1_000), None, Some(1_300)),
            (Some(1_000), node, None),
        ] {
            assert_eq!(clock_exchange(sent, node, received, at), None);
        }
    }
}
