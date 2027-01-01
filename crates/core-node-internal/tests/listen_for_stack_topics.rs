//! The topics of a running stack: the topic monitor of each instance, which
//! follows the rate of each topic and flags one below its declared rate, and
//! the `stack_topics` service, which reports what the daemon measured.
//!
//! The daemon of each test runs on a manual time, which only the test
//! advances: a topic monitor asks its instance for its measurements only when
//! the test moves the time by its interval. The node of each instance is a
//! mock that answers with the counts and the times the test wrote, so a rate
//! is the count the test chose over the time the test chose. So no test waits
//! for time to pass, and none depends on the speed of the host: the only time
//! bound of a test is its wait for an event it expects.

mod common;

use common::{
    CALLER_INSTANCE_ID, StartedCoreNode, TEST_NODE_TAG, TestPackagesCache, WAIT, core_node_target,
    default_instance_plan, mocks, never, node_service_mock, peer_daemon_service, poll_core_node,
    run, run_plan, send_node_add_then_build, stack_log, start_core_node_with_topic_monitor,
    state_of, wait_for_state, wait_for_supervision_end, write_peppy_json5,
};
use config::failure_kind::PeppyFailureKind;
use config::rate::{MeasuredHz, RateHz, TopicRateOverrides};
use config::runtime::{BoundProducers, NodeInstancePlan, ProducerRef, SlotBindings};
use core_node::{ManualTime, TimeSource};
use core_node_api::encoding::{
    ClockOffset, ClockRequest, ClockResponse, DeliveryLatency, InstanceClockRequest,
    InstanceClockResponse, LatencyStats, LinkAck, NodeInfoRequest, NodeInfoResponse,
    NodePublisherStats, NodeSourceStats, NodeStopRequest, NodeSubscriptionStats,
    NodeTopicStatsRequest, NodeTopicStatsResponse, PublishedTopic, RateCheck, StackTopicsRequest,
    StackTopicsResponse, TopicOwnerKind, WriteAdmissionResponse,
};
use core_node_api::{FlaggedTopic, InstanceHealth, InstanceState, SerializedInstance, ServiceId};
use node_stack::action_log::test_support::lines_without_time;
use peppylib::core_node::transport::poll_node_stop;
use peppylib::messaging::{Failure, SenderTarget, ServiceAnswer, ServiceRequestContext};
use peppylib::{CoreNodePresenceMessenger, LivelinessToken};
use pmi::TopicWireSender;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

/// The pause between two requests of a topic monitor to its instance.
const TOPIC_INTERVAL: Duration = Duration::from_secs(1);
const SECOND_NS: u64 = 1_000_000_000;

const ARM: &str = "arm";
const ARM_ID: &str = "arm_1";
const VIEWER: &str = "viewer";
const VIEWER_ID: &str = "viewer_1";
/// The core node of a daemon that these tests do not run.
const PEER: &str = "core_b";

/// An arm that declares a rate for its joint state and none for its events.
fn arm_manifest() -> String {
    format!(
        r#"{{
            peppy_schema: "node/v1",
            manifest: {{ name: "{ARM}", tag: "{TEST_NODE_TAG}", description: ["A test node."] }},
            interfaces: {{ topics: {{ emits: [
                {{ name: "joint_state", description: "A test member.", rate_hz: 100 }},
                {{ name: "events", description: "A test member." }},
            ] }} }},
            execution: {{ language: "rust", run_cmd: ["sleep", "300"] }},
        }}"#
    )
}

/// A viewer that reads the joint state of every arm it is linked to.
fn viewer_manifest() -> String {
    format!(
        r#"{{
            peppy_schema: "node/v1",
            manifest: {{
                name: "{VIEWER}",
                tag: "{TEST_NODE_TAG}",
                description: ["A test node."],
                depends_on: {{ nodes: [
                    {{ name: "{ARM}", tag: "{TEST_NODE_TAG}", link_id: "arms", cardinality: "zero_or_more" }},
                ] }},
            }},
            interfaces: {{ topics: {{ consumes: [{{ link_id: "arms", name: "joint_state" }}] }} }},
            execution: {{ language: "rust", run_cmd: ["sleep", "300"] }},
        }}"#
    )
}

/// Adds and builds the node `manifest` declares.
async fn add_node(started: &StartedCoreNode, manifest: &str) -> TempDir {
    let dir = TempDir::new().expect("temp node dir");
    write_peppy_json5(dir.path(), manifest);
    send_node_add_then_build(&started.caller_handle, &started.core_node_name, dir.path())
        .await
        .expect("node_add and node_build complete");
    dir
}

/// The key the instance `instance_id` of the arm on `core_node` publishes
/// `topic` on.
fn arm_key(core_node: &str, instance_id: &str, topic: &str) -> String {
    TopicWireSender::new(
        core_node,
        instance_id,
        SenderTarget::node(ARM, TEST_NODE_TAG).expect("a node target"),
        None,
        topic,
    )
    .expect("a topic sender")
    .publish_keyexpr()
}

/// The node of one instance: it answers each `node_topic_stats` request with
/// the measurements the test last wrote, with the delivery times only when
/// the request asks for them, as a node does.
#[derive(Clone, Default)]
struct ScriptedNode {
    measured: Arc<Mutex<NodeTopicStatsResponse>>,
    /// Whether each request so far asked for the delivery times.
    asked_for_samples: Arc<Mutex<Vec<bool>>>,
}

impl ScriptedNode {
    /// Serves the `node_topic_stats` service of `instance_id` of `node`.
    async fn serve(
        &self,
        started: &StartedCoreNode,
        node: &str,
        instance_id: &str,
    ) -> common::AbortOnDrop<peppylib::PeppyResult<()>> {
        let scripted = self.clone();
        node_service_mock(
            started,
            node,
            instance_id,
            ServiceId::NodeTopicStats.name(),
            move |request| std::future::ready(scripted.answer(&request)),
        )
        .await
    }

    fn answer(&self, request: &ServiceRequestContext) -> ServiceAnswer {
        let request = NodeTopicStatsRequest::decode(request.message().payload_bytes().as_ref())
            .expect("a topic stats request");
        self.asked_for_samples
            .lock()
            .unwrap()
            .push(request.delivery_samples);
        let mut measured = self.measured.lock().unwrap().clone();
        if !request.delivery_samples {
            for source in measured
                .subscriptions
                .iter_mut()
                .flat_map(|subscription| &mut subscription.sources)
            {
                source.delivery_ns.clear();
            }
        }
        measured
            .encode()
            .map_err(|error| Failure::new(PeppyFailureKind::AttemptFailed, error.to_string()))
    }

    fn set(&self, measured: NodeTopicStatsResponse) {
        *self.measured.lock().unwrap() = measured;
    }
}

/// The time the supervision of the daemon runs on, which only the test
/// moves.
fn time(started: &StartedCoreNode) -> &ManualTime {
    match started.node_stack.time() {
        TimeSource::Manual(time) => time,
        TimeSource::System => panic!("the daemons of these tests run on manual time"),
    }
}

/// Waits until each of the `monitors` topic monitors of the daemon waits for
/// its next request.
async fn wait_for_monitors(started: &StartedCoreNode, monitors: usize) {
    let time = time(started);
    tokio::time::timeout(WAIT, time.sleeping(monitors, TOPIC_INTERVAL))
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{monitors} topic monitors wait for their next request; the time left of each \
                 sleep: {:?}; stack log:\n{}",
                time.pending(),
                stack_log(started)
            )
        });
}

/// One turn of `monitors` topic monitors: once each waits for its next
/// request, the time moves by [`TOPIC_INTERVAL`], and the test waits until
/// each took the answer of its node and waits again.
async fn turn(started: &StartedCoreNode, monitors: usize) {
    wait_for_monitors(started, monitors).await;
    time(started).advance(TOPIC_INTERVAL);
    wait_for_monitors(started, monitors).await;
}

/// What the arm measured `second` seconds after its start, when it has
/// published `joint_states` joint states and no event.
fn arm_measured(core_node: &str, second: u64, joint_states: u64) -> NodeTopicStatsResponse {
    NodeTopicStatsResponse {
        taken_at_ns: second * SECOND_NS,
        publishers: vec![NodePublisherStats {
            keyexpr: arm_key(core_node, ARM_ID, "joint_state"),
            stream_id: 7,
            published: joint_states,
        }],
        subscriptions: Vec::new(),
        wall_times: None,
    }
}

/// Runs the arm for `seconds` turns of its monitor, from `from_second`, at
/// `joint_states_per_second`, beside `other_monitors` other monitored
/// instances.
async fn publish_for(
    started: &StartedCoreNode,
    arm: &ScriptedNode,
    from_second: u64,
    seconds: u64,
    joint_states_per_second: u64,
    joint_states: &mut u64,
    other_monitors: usize,
) {
    for second in from_second..from_second + seconds {
        *joint_states += joint_states_per_second;
        wait_for_monitors(started, 1 + other_monitors).await;
        arm.set(arm_measured(&started.core_node_name, second, *joint_states));
        turn(started, 1 + other_monitors).await;
    }
}

fn serialized(started: &StartedCoreNode, instance_id: &str) -> SerializedInstance {
    started
        .node_stack
        .to_serialized_graph()
        .nodes
        .into_iter()
        .flat_map(|node| node.instances)
        .find(|instance| instance.instance_id == instance_id)
        .unwrap_or_else(|| panic!("`{instance_id}` is in the stack"))
}

/// The lines of the stack log that say how a topic compares with its rate.
fn topic_lines(started: &StartedCoreNode) -> Vec<String> {
    lines_without_time(&stack_log(started))
        .into_iter()
        .filter(|line| line.contains("publishes topic"))
        .collect()
}

fn hertz(hz: f64) -> RateHz {
    RateHz::new(hz).expect("a rate above zero")
}

fn measured(hz: f64) -> MeasuredHz {
    MeasuredHz::new(hz).expect("a rate from zero up")
}

fn flagged_joint_state(measured_hz: f64) -> FlaggedTopic {
    FlaggedTopic {
        topic: "joint_state".to_owned(),
        declared_hz: hertz(100.0),
        measured_hz: measured(measured_hz),
    }
}

/// A daemon with the arm added and one instance of it running, whose node is
/// `arm`.
async fn daemon_with_an_arm(
    arm: &ScriptedNode,
) -> (StartedCoreNode, TempDir, impl Sized, impl Sized) {
    let started = start_core_node_with_topic_monitor(TOPIC_INTERVAL).await;
    let dir = add_node(&started, &arm_manifest()).await;
    let probes = mocks(&started, ARM, ARM_ID).await;
    let stats = arm.serve(&started, ARM, ARM_ID).await;
    run(&started, ARM, ARM_ID, never()).await;
    (started, dir, probes, stats)
}

/// A topic that falls below its declared rate makes its instance `degraded`
/// and writes one line of the stack log; the line of its recovery follows
/// when it is at its rate again. The instance stays healthy and running
/// throughout: a slow topic is no reason to kill or to restart it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_topic_below_its_declared_rate_degrades_its_instance_until_it_recovers() {
    let arm = ScriptedNode::default();
    let (started, _dir, _probes, _stats) = daemon_with_an_arm(&arm).await;
    let mut joint_states = 0;

    // At its rate for more than one window: nothing is flagged.
    publish_for(&started, &arm, 0, 8, 100, &mut joint_states, 0).await;
    let instance = serialized(&started, ARM_ID);
    assert_eq!(instance.flagged_topics, Vec::new());
    assert_eq!(instance.health(), Some(InstanceHealth::Healthy));
    assert_eq!(topic_lines(&started), Vec::<String>::new());

    // About 30 states a second, as in ROBOTCTRL-23: flagged at the first
    // window whose rate is below three quarters of the declared 100.
    publish_for(&started, &arm, 8, 6, 30, &mut joint_states, 0).await;
    let instance = serialized(&started, ARM_ID);
    assert_eq!(instance.flagged_topics, vec![flagged_joint_state(30.0)]);
    assert_eq!(instance.health(), Some(InstanceHealth::Degraded));
    assert!(instance.healthy, "the health checks are a matter apart");
    let below = format!(
        "Instance '{ARM_ID}' of node '{ARM}:{TEST_NODE_TAG}' publishes topic `joint_state` at \
         72 Hz, below 75 % of its declared rate of 100 Hz"
    );
    assert_eq!(topic_lines(&started), vec![below.clone()]);

    // `node info` shows the same flagged topics.
    let info = poll_core_node(
        &started,
        &NodeInfoRequest {
            node_name: ARM.to_owned(),
            node_tag: TEST_NODE_TAG.to_owned(),
        },
    )
    .await;
    let NodeInfoResponse::Found(info) = info else {
        panic!("the arm is in the stack");
    };
    assert_eq!(
        info.instances[0].flagged_topics,
        vec![flagged_joint_state(30.0)]
    );
    assert_eq!(info.instances[0].health(), Some(InstanceHealth::Degraded));

    // Back near its rate: cleared at the first window at 85 % or more.
    publish_for(&started, &arm, 14, 6, 100, &mut joint_states, 0).await;
    let instance = serialized(&started, ARM_ID);
    assert_eq!(instance.flagged_topics, Vec::new());
    assert_eq!(instance.health(), Some(InstanceHealth::Healthy));
    let recovered = format!(
        "Instance '{ARM_ID}' of node '{ARM}:{TEST_NODE_TAG}' publishes topic `joint_state` at \
         86 Hz, back at 85 % or more of its declared rate of 100 Hz"
    );
    assert_eq!(topic_lines(&started), vec![below, recovered]);

    assert_eq!(state_of(&started, ARM_ID), Some(InstanceState::Running));
    assert_eq!(instance.restart_status.restart_count, 0);
    assert!(
        arm.asked_for_samples
            .lock()
            .unwrap()
            .iter()
            .all(|asked| !asked),
        "the monitor asks for the counts alone"
    );
}

/// A node that does not serve its measurements leaves its instance as it is:
/// nothing is flagged, and whether the node is alive is for the health
/// monitor to say. `stack_topics` names the instance as not measured.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_gives_no_measurement_is_not_flagged() {
    let started = start_core_node_with_topic_monitor(TOPIC_INTERVAL).await;
    let _dir = add_node(&started, &arm_manifest()).await;
    let _probes = mocks(&started, ARM, ARM_ID).await;
    run(&started, ARM, ARM_ID, never()).await;
    for _ in 0..8 {
        turn(&started, 1).await;
    }
    let instance = serialized(&started, ARM_ID);
    assert_eq!(instance.flagged_topics, Vec::new());
    assert_eq!(instance.health(), Some(InstanceHealth::Healthy));
    assert_eq!(topic_lines(&started), Vec::<String>::new());

    let topics = poll_core_node(&started, &StackTopicsRequest::new()).await;
    assert_eq!(topics.unmeasured.len(), 1);
    assert_eq!(topics.unmeasured[0].instance_id, ARM_ID);
    assert_eq!(topics.unmeasured[0].node_name, ARM);
    assert_eq!(
        topics.published,
        Vec::new(),
        "the daemon reports no count that no node gave"
    );
}

/// The topic `topic` of what `topics` reports as published.
fn published<'a>(topics: &'a StackTopicsResponse, topic: &str) -> &'a PublishedTopic {
    topics
        .published
        .iter()
        .find(|published| published.name.topic == topic)
        .unwrap_or_else(|| panic!("`{topic}` is published: {topics:?}"))
}

/// What the viewer measured `second` seconds after its start: `received`
/// joint states from the arm `from`, with the delivery times `delivery_ns`.
fn viewer_measured(
    second: u64,
    from_keyexpr: &str,
    received: u64,
    delivery_ns: Vec<i64>,
) -> NodeTopicStatsResponse {
    NodeTopicStatsResponse {
        taken_at_ns: second * SECOND_NS,
        publishers: Vec::new(),
        subscriptions: vec![NodeSubscriptionStats {
            keyexpr: "the/subscription/of/the/viewer".to_owned(),
            queue_dropped: 5,
            sources: vec![NodeSourceStats {
                keyexpr: from_keyexpr.to_owned(),
                stream_id: 7,
                received,
                transport_lost: 2,
                delivery_ns,
            }],
        }],
        wall_times: None,
    }
}

/// `stack_topics` reports, for the instances of the daemon, what each one
/// publishes with its rate and its check, and what each one receives with
/// its rate, its losses and its delivery latency.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stack_topics_reports_what_each_instance_publishes_and_receives() {
    let arm = ScriptedNode::default();
    let (started, _arm_dir, _arm_probes, _arm_stats) = daemon_with_an_arm(&arm).await;
    let core_node = started.core_node_name.clone();
    let joint_state_key = arm_key(&core_node, ARM_ID, "joint_state");

    let viewer = ScriptedNode::default();
    let _viewer_dir = add_node(&started, &viewer_manifest()).await;
    let _viewer_probes = mocks(&started, VIEWER, VIEWER_ID).await;
    let _viewer_stats = viewer.serve(&started, VIEWER, VIEWER_ID).await;
    run(&started, VIEWER, VIEWER_ID, never()).await;

    // The arm publishes 100 joint states a second, and the viewer receives 98
    // of them a second.
    for second in 0..8 {
        wait_for_monitors(&started, 2).await;
        arm.set(arm_measured(&core_node, second, second * 100));
        viewer.set(viewer_measured(
            second,
            &joint_state_key,
            second * 98,
            vec![400_000, 100_000, 300_000, 200_000],
        ));
        turn(&started, 2).await;
    }

    let topics = poll_core_node(&started, &StackTopicsRequest::new()).await;
    assert_eq!(topics.core_node, core_node);
    assert_eq!(topics.unmeasured, Vec::new());

    let joint_state = published(&topics, "joint_state");
    assert_eq!(joint_state.keyexpr, joint_state_key);
    assert_eq!(joint_state.name.owner_kind, TopicOwnerKind::Node);
    assert_eq!(
        (
            joint_state.instance_id.as_str(),
            joint_state.node_name.as_str(),
            joint_state.node_tag.as_str()
        ),
        (ARM_ID, ARM, TEST_NODE_TAG)
    );
    assert_eq!(joint_state.published, 700);
    assert_eq!(joint_state.rate_hz, Some(measured(100.0)));
    assert_eq!(joint_state.check, RateCheck::OnRate(hertz(100.0)));

    let events = published(&topics, "events");
    assert_eq!(events.published, 0);
    assert_eq!(events.rate_hz, Some(MeasuredHz::ZERO));
    assert_eq!(events.check, RateCheck::Unchecked);

    assert_eq!(topics.subscriptions.len(), 1);
    let subscription = &topics.subscriptions[0];
    assert_eq!(
        (
            subscription.instance_id.as_str(),
            subscription.node_name.as_str(),
            subscription.queue_dropped
        ),
        (VIEWER_ID, VIEWER, 5)
    );
    assert_eq!(subscription.sources.len(), 1);
    let from_arm = &subscription.sources[0];
    assert_eq!(
        from_arm.keyexpr, joint_state_key,
        "the key the publisher has"
    );
    assert_eq!(from_arm.name, joint_state.name);
    assert_eq!(from_arm.from, ProducerRef::new(core_node.as_str(), ARM_ID));
    assert_eq!(from_arm.received, 686);
    assert_eq!(from_arm.rate_hz, Some(measured(98.0)));
    assert_eq!(from_arm.transport_lost, 2);
    assert_eq!(
        from_arm.delivery,
        DeliveryLatency::SameHost(LatencyStats {
            p50_ns: 300_000,
            p90_ns: 400_000,
            mean_ns: 250_000,
            count: 4,
        })
    );

    assert_eq!(
        viewer.asked_for_samples.lock().unwrap().last(),
        Some(&true),
        "the service asks each node for its delivery times"
    );
}

/// The daemon of [`PEER`] as the daemon of a test sees it: its presence,
/// and its answer to each `instance_clock` request. Both end when it drops.
struct PeerDaemon {
    _presence: LivelinessToken,
    _instance_clock: common::AbortOnDrop<peppylib::PeppyResult<()>>,
}

impl PeerDaemon {
    /// A daemon of [`PEER`] that is live and answers `instance_clock` for
    /// `arm_9` with `answer`.
    async fn answering(started: &StartedCoreNode, answer: InstanceClockResponse) -> Self {
        let presence =
            CoreNodePresenceMessenger::declare(&started.caller_handle, PEER, "core_b_root")
                .await
                .expect("the peer daemon declares its presence");
        let instance_clock =
            peer_daemon_service(started, PEER, ServiceId::InstanceClock, move |request| {
                let request =
                    InstanceClockRequest::decode(request.message().payload_bytes().as_ref())
                        .expect("an instance clock request");
                assert_eq!(request.instance_id, "arm_9");
                std::future::ready(answer.encode().map_err(|error| {
                    Failure::new(PeppyFailureKind::AttemptFailed, error.to_string())
                }))
            })
            .await;
        Self {
            _presence: presence,
            _instance_clock: instance_clock,
        }
    }
}

/// Serves the `clock` service of the daemon of [`PEER`], on a clock that
/// leads the clock of this daemon by `leads_ns`, and counts its requests. The
/// peer answers each exchange at once.
async fn peer_clock_leading_by(
    started: &StartedCoreNode,
    leads_ns: u64,
) -> (
    common::AbortOnDrop<peppylib::PeppyResult<()>>,
    Arc<Mutex<usize>>,
) {
    let requests = Arc::new(Mutex::new(0));
    let counted = Arc::clone(&requests);
    let service = peer_daemon_service(started, PEER, ServiceId::Clock, move |request| {
        *counted.lock().unwrap() += 1;
        let request = ClockRequest::decode(request.message().payload_bytes().as_ref())
            .expect("a clock request");
        let peer_time = request.client_send_time + leads_ns;
        std::future::ready(
            ClockResponse::new(request.client_send_time, peer_time, peer_time)
                .encode()
                .map_err(|error| Failure::new(PeppyFailureKind::AttemptFailed, error.to_string())),
        )
    })
    .await;
    (service, requests)
}

/// What `stack_topics` reports for a viewer that receives the joint state of
/// the arm `arm_9` on [`PEER`]: each subscription of the viewer.
async fn reported_from_a_peer_arm(
    started: &StartedCoreNode,
    delivery_ns: Vec<i64>,
) -> StackTopicsResponse {
    let arm_dir = add_node(started, &arm_manifest()).await;
    let viewer = ScriptedNode::default();
    let viewer_dir = add_node(started, &viewer_manifest()).await;
    let _viewer_probes = mocks(started, VIEWER, VIEWER_ID).await;
    let _viewer_stats = viewer.serve(started, VIEWER, VIEWER_ID).await;
    run(started, VIEWER, VIEWER_ID, never()).await;
    viewer.set(viewer_measured(
        1,
        &arm_key(PEER, "arm_9", "joint_state"),
        100,
        delivery_ns,
    ));
    turn(started, 1).await;

    let topics = poll_core_node(started, &StackTopicsRequest::new()).await;
    drop((arm_dir, viewer_dir));
    assert_eq!(topics.published, Vec::new(), "the arm runs on the peer");
    topics
}

/// The delivery latency `stack_topics` reports from the arm on [`PEER`].
async fn delivery_from_a_peer_arm(
    started: &StartedCoreNode,
    delivery_ns: Vec<i64>,
) -> DeliveryLatency {
    let topics = reported_from_a_peer_arm(started, delivery_ns).await;
    let source = &topics.subscriptions[0].sources[0];
    assert_eq!(source.from, ProducerRef::new(PEER, "arm_9"));
    source.delivery.clone()
}

const HOUR_NS: u64 = 3_600 * SECOND_NS;

/// A delivery time of 2 s, as a clock that leads the clock of this daemon by
/// `leads_ns` makes it look.
fn two_seconds_stamped_ahead_by(leads_ns: u64) -> i64 {
    let two_seconds = i64::try_from(2 * SECOND_NS).expect("two seconds fit");
    two_seconds - i64::try_from(leads_ns).expect("the lead fits")
}

/// Asserts that `delivery` is corrected to 2 s, to within its uncertainty.
fn assert_corrected_to_two_seconds(delivery: &DeliveryLatency) {
    let DeliveryLatency::Corrected {
        stats,
        uncertainty_ns,
    } = delivery
    else {
        panic!("the delivery times are corrected, got {delivery:?}");
    };
    assert_eq!(stats.count, 3);
    let two_seconds = 2 * SECOND_NS;
    assert!(
        stats.p50_ns.abs_diff(two_seconds) <= *uncertainty_ns,
        "2 s to within the error of the correction, which is at most {uncertainty_ns} ns: \
         {stats:?}"
    );
}

/// The delivery times of a topic from another core node are corrected with
/// the offset between the clocks of the two daemons, which this daemon
/// measures against the `clock` service of the other one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivery_times_from_another_core_node_are_corrected_with_its_clock() {
    let started = start_core_node_with_topic_monitor(TOPIC_INTERVAL).await;
    let _peer = PeerDaemon::answering(&started, InstanceClockResponse::DaemonClock).await;
    // The clock of the peer leads by one hour: the offset this daemon
    // measures is that hour, less at most half the round trip of the
    // exchange.
    let _peer_clock = peer_clock_leading_by(&started, HOUR_NS).await;

    // The producer stamped each message with the clock of its daemon, so each
    // raw delivery time is one hour too short. Corrected, each one is about
    // 2 s: far above the error of the offset, whatever the speed of the host.
    let raw_ns = two_seconds_stamped_ahead_by(HOUR_NS);
    assert_corrected_to_two_seconds(&delivery_from_a_peer_arm(&started, vec![raw_ns; 3]).await);
}

/// A producer in the VM of the containers of another core node stamps its
/// messages with the clock of that VM: the delivery times are corrected with
/// the offset to the clock of its daemon, then the offset of the VM that
/// daemon measured.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivery_times_from_the_vm_of_another_core_node_are_corrected_with_both_clocks() {
    /// How far the clock of the VM lags the clock of its daemon.
    const VM_LAGS_NS: u64 = 40_000_000;
    let started = start_core_node_with_topic_monitor(TOPIC_INTERVAL).await;
    let _peer = PeerDaemon::answering(
        &started,
        InstanceClockResponse::VmClock(ClockOffset {
            offset_ns: -i64::try_from(VM_LAGS_NS).expect("the lag fits"),
            round_trip_ns: 2_000_000,
        }),
    )
    .await;
    let _peer_clock = peer_clock_leading_by(&started, HOUR_NS).await;

    let raw_ns = two_seconds_stamped_ahead_by(HOUR_NS - VM_LAGS_NS);
    let delivery = delivery_from_a_peer_arm(&started, vec![raw_ns; 3]).await;
    let DeliveryLatency::Corrected { uncertainty_ns, .. } = &delivery else {
        panic!("the delivery times are corrected, got {delivery:?}");
    };
    assert!(
        *uncertainty_ns >= 1_000_000,
        "the uncertainty holds half the round trip of the VM: {uncertainty_ns} ns"
    );
    assert_corrected_to_two_seconds(&delivery);
}

/// With no answer from the clock of the other daemon, the delivery times
/// cannot be corrected: they are flagged, with the reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivery_times_from_a_core_node_with_no_clock_are_flagged() {
    let started = start_core_node_with_topic_monitor(TOPIC_INTERVAL).await;
    let _peer = PeerDaemon::answering(&started, InstanceClockResponse::DaemonClock).await;
    let delivery = delivery_from_a_peer_arm(&started, vec![1_000, 2_000]).await;
    let DeliveryLatency::Flagged { note } = delivery else {
        panic!("the delivery times are flagged, got {delivery:?}");
    };
    assert!(
        note.starts_with(&format!("the clock of core node `{PEER}` gave no answer")),
        "{note}"
    );
    assert!(
        note.ends_with("synchronize the machines with PTP or NTP"),
        "{note}"
    );
}

/// The producer of a source is on a core node that has no daemon now: the
/// source is left out, and the daemon asks no clock of that core node.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_source_from_a_core_node_with_no_daemon_is_left_out() {
    let started = start_core_node_with_topic_monitor(TOPIC_INTERVAL).await;
    let (_peer_clock, clock_requests) = peer_clock_leading_by(&started, 0).await;
    let topics = reported_from_a_peer_arm(&started, vec![1_000, 2_000]).await;
    assert_eq!(topics.subscriptions, Vec::new());
    assert_eq!(*clock_requests.lock().unwrap(), 0, "no clock was asked");
}

/// The daemon of the core node of the producer does not run it: the source
/// is left out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_source_whose_producer_its_daemon_does_not_run_is_left_out() {
    let started = start_core_node_with_topic_monitor(TOPIC_INTERVAL).await;
    let _peer = PeerDaemon::answering(&started, InstanceClockResponse::NotRunning).await;
    let _peer_clock = peer_clock_leading_by(&started, 0).await;
    let topics = reported_from_a_peer_arm(&started, vec![1_000, 2_000]).await;
    assert_eq!(topics.subscriptions, Vec::new());
}

/// The daemon answers `instance_clock` for the instances it runs: an
/// instance of a node that runs as a process of the machine reads the clock
/// of the daemon, and an instance it does not run is not running.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_daemon_answers_for_the_clock_of_its_instances() {
    let arm = ScriptedNode::default();
    let (started, _arm_dir, _arm_probes, _arm_stats) = daemon_with_an_arm(&arm).await;
    let ask = async |instance_id: &str| {
        poll_core_node(
            &started,
            &InstanceClockRequest {
                instance_id: instance_id.to_owned(),
            },
        )
        .await
    };
    assert_eq!(ask(ARM_ID).await, InstanceClockResponse::DaemonClock);
    assert_eq!(ask("gone_1").await, InstanceClockResponse::NotRunning);
}

/// The watch of an instance leaves with the instance: once it stopped, the
/// daemon reports none of its topics.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_instance_leaves_the_report() {
    let arm = ScriptedNode::default();
    let (started, _dir, _probes, _stats) = daemon_with_an_arm(&arm).await;
    turn(&started, 1).await;
    assert_eq!(
        poll_core_node(&started, &StackTopicsRequest::new())
            .await
            .published
            .len(),
        2
    );

    let to_the_end_of_the_grace = async {
        wait_for_the_stop_to_wait(&started).await;
        time(&started).advance(stop_grace(&started));
    };
    tokio::join!(stop_the_arm(&started), to_the_end_of_the_grace);
    wait_for_supervision_end(&started, ARM_ID).await;

    let topics = poll_core_node(&started, &StackTopicsRequest::new()).await;
    assert_eq!(topics.published, Vec::new());
    assert_eq!(topics.unmeasured, Vec::new());
}

/// Stops the arm. The stop asks the node to shut down, which this node never
/// answers, and then kills it at the end of [`stop_grace`], which only the
/// test reaches.
async fn stop_the_arm(started: &StartedCoreNode) {
    let request = NodeStopRequest::new(ARM_ID);
    poll_node_stop(
        &request,
        &started.caller_handle,
        &started.core_node_name,
        CALLER_INSTANCE_ID,
        core_node_target(&started.core_node_name),
        &started.core_node_name,
        core_node::node_stop_bound(started.node_stack.shutdown_grace()) + WAIT,
    )
    .await
    .expect("the instance stops");
}

/// How long a stop waits for its node to shut down before it kills it.
fn stop_grace(started: &StartedCoreNode) -> Duration {
    core_node::force_kill_deadline(started.node_stack.shutdown_grace())
}

/// Waits until a stop holds its instance: it asked the node to shut down and
/// waits for the end of its grace.
async fn wait_for_the_stop_to_wait(started: &StartedCoreNode) {
    tokio::time::timeout(WAIT, time(started).sleeping_for(stop_grace(started)))
        .await
        .expect("the stop waits for its force-kill deadline");
}

/// Waits until the daemon follows no topic: the monitor of each instance
/// ended and took its watch out.
async fn wait_for_no_followed_topic(started: &StartedCoreNode) {
    tokio::time::timeout(WAIT, async {
        while !poll_core_node(started, &StackTopicsRequest::new())
            .await
            .published
            .is_empty()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the daemon follows no topic any more; stack log:\n{}",
            stack_log(started)
        )
    });
}

/// A stop ends the judgment of its instance. The node of an instance that
/// shuts down publishes no more while it still answers, so its counts stand
/// still: the monitor reads them no more once the stop holds the instance,
/// and writes no line for a topic that the stop itself made silent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_ends_the_judgment_of_its_instance() {
    let arm = ScriptedNode::default();
    let (started, _dir, _probes, _stats) = daemon_with_an_arm(&arm).await;
    let mut joint_states = 0;
    publish_for(&started, &arm, 0, 8, 100, &mut joint_states, 0).await;
    let asked_before_the_stop = arm.asked_for_samples.lock().unwrap().len();

    let while_the_stop_waits = async {
        wait_for_the_stop_to_wait(&started).await;
        // The node still answers, 12 seconds later, with the count it had.
        arm.set(arm_measured(&started.core_node_name, 20, joint_states));
        time(&started).advance(TOPIC_INTERVAL);
        wait_for_no_followed_topic(&started).await;
        assert_eq!(serialized(&started, ARM_ID).flagged_topics, Vec::new());
        time(&started).advance(stop_grace(&started));
    };
    tokio::join!(stop_the_arm(&started), while_the_stop_waits);
    wait_for_supervision_end(&started, ARM_ID).await;

    assert_eq!(topic_lines(&started), Vec::<String>::new());
    assert_eq!(
        arm.asked_for_samples.lock().unwrap().len(),
        asked_before_the_stop,
        "the monitor asked the node no more once the stop held the instance"
    );
}

/// The flagged topics of an instance leave with its process: an instance
/// with no process has no health and no flagged topic, in `stack list` and
/// in `node info`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_flagged_topics_of_an_instance_leave_with_its_process() {
    let arm = ScriptedNode::default();
    let started = start_core_node_with_topic_monitor(TOPIC_INTERVAL).await;
    let _dir = add_node(&started, &arm_manifest()).await;
    let _probes = mocks(&started, ARM, ARM_ID).await;
    let _stats = arm.serve(&started, ARM, ARM_ID).await;
    let pid = run(&started, ARM, ARM_ID, never()).await;
    let mut joint_states = 0;
    publish_for(&started, &arm, 0, 8, 30, &mut joint_states, 0).await;
    assert_eq!(
        serialized(&started, ARM_ID).health(),
        Some(InstanceHealth::Degraded)
    );

    let killed = std::process::Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .expect("run kill");
    assert!(killed.success(), "the process of the arm is killed");
    wait_for_state(&started, ARM_ID, InstanceState::Failed).await;
    wait_for_supervision_end(&started, ARM_ID).await;

    let instance = serialized(&started, ARM_ID);
    assert_eq!(instance.health(), None);
    assert_eq!(instance.flagged_topics, Vec::new());
    let info = poll_core_node(
        &started,
        &NodeInfoRequest {
            node_name: ARM.to_owned(),
            node_tag: TEST_NODE_TAG.to_owned(),
        },
    )
    .await;
    let NodeInfoResponse::Found(info) = info else {
        panic!("the arm is in the stack");
    };
    assert_eq!(info.instances[0].flagged_topics, Vec::new());
    assert_eq!(
        topic_lines(&started).len(),
        1,
        "the line of the fall, and no line of a recovery"
    );
}

const ARM_CONTRACT: &str = r#"{
    peppy_schema: "contract/v1",
    manifest: { name: "arm", tag: "v1", description: ["A test contract."] },
    interfaces: { topics: { emits: [
        { name: "joint_state", description: "A test topic.", rate_hz: 100,
          message_format: { positions: { $type: "array", $items: "f64" } } },
        { name: "wrench", description: "A test topic.", rate_hz: 500,
          message_format: { force: "f64" } },
    ] } },
}"#;

const ARM_DRIVER: &str = "arm_driver";
const ARM_DRIVER_ID: &str = "arm_driver_1";

/// A driver that implements the contract `arm:v1`: it states no rate for
/// the joint state, its own rate for the wrench, and declares two topics of
/// its own.
fn arm_driver_manifest() -> String {
    format!(
        r#"{{
            peppy_schema: "node/v1",
            manifest: {{
                name: "{ARM_DRIVER}",
                tag: "{TEST_NODE_TAG}",
                description: ["A test node."],
                implements: [{{ name: "arm", tag: "v1", link_id: "arm" }}],
            }},
            interfaces: {{ topics: {{ emits: [
                {{ link_id: "arm", name: "joint_state" }},
                {{ link_id: "arm", name: "wrench", rate_hz: 250 }},
                {{ name: "diagnostics", description: "A test member.", rate_hz: 2 }},
                {{ name: "events", description: "A test member." }},
            ] }} }},
            execution: {{ language: "rust", run_cmd: ["sleep", "300"] }},
        }}"#
    )
}

/// The rate declared for each topic of an instance comes from the launcher,
/// then from the `topics.emits` entry of its node, then from the contract of
/// the topic: the daemon gives each one to the watch of the instance.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_declared_rate_comes_from_the_launcher_then_the_node_then_the_contract() {
    let started = start_core_node_with_topic_monitor(TOPIC_INTERVAL).await;
    let contract_dir = TempDir::new().expect("contract dir");
    let contract_path = contract_dir.path().join("arm.json5");
    std::fs::write(&contract_path, ARM_CONTRACT).expect("write the contract");
    TestPackagesCache::new()
        .contract_fs_entry("arm", "v1", &contract_path, ARM_CONTRACT)
        .write(&started.peppy_dirs);
    let _dir = add_node(&started, &arm_driver_manifest()).await;
    let _probes = mocks(&started, ARM_DRIVER, ARM_DRIVER_ID).await;
    let driver = ScriptedNode::default();
    let _stats = driver.serve(&started, ARM_DRIVER, ARM_DRIVER_ID).await;

    // The launcher states a rate for a topic the node declares a rate for,
    // and one for a topic the node declares none for.
    let launcher_rates: TopicRateOverrides = json5::from_str(
        r#"[{ name: "diagnostics", rate_hz: 5 }, { name: "events", rate_hz: 50 }]"#,
    )
    .expect("the rates of the launcher");
    let plan = NodeInstancePlan {
        topic_rates: launcher_rates,
        ..default_instance_plan(ARM_DRIVER_ID)
    };
    run_plan(&started, ARM_DRIVER, plan, never())
        .await
        .expect("node_run completes")
        .completed();
    turn(&started, 1).await;

    let topics = poll_core_node(&started, &StackTopicsRequest::new()).await;
    let declared: Vec<(String, Option<RateHz>)> = topics
        .published
        .iter()
        .map(|topic| (topic.name.to_string(), topic.check.declared()))
        .collect();
    assert_eq!(
        declared,
        vec![
            (
                "joint_state (contract arm:v1)".to_owned(),
                Some(hertz(100.0))
            ),
            ("wrench (contract arm:v1)".to_owned(), Some(hertz(250.0))),
            ("diagnostics".to_owned(), Some(hertz(5.0))),
            ("events".to_owned(), Some(hertz(50.0))),
        ]
    );
}

/// A two-way contract whose command carries a declared rate.
const JOINT_LINK: &str = r#"{
    peppy_schema: "contract/v1",
    manifest: { name: "joint_link", tag: "v1", description: ["A test contract."] },
    interfaces: { topics: {
        emits: [
            { name: "states", description: "A test topic.",
              message_format: { positions: { $type: "array", $items: "f64" } } },
        ],
        consumes: [
            { name: "setpoints", description: "A test topic.", rate_hz: 250,
              message_format: { positions: { $type: "array", $items: "f64" } } },
        ],
    } },
}"#;

const FOLLOWER: &str = "follower";
const FOLLOWER_ID: &str = "follower_1";
const LEADER: &str = "leader";
/// The slot of [`LEADER`] that writes to the devices of `joint_link:v1`.
const LEADER_SLOT: &str = "arms";

/// A node with one slot `link_id` of `joint_link:v1`, which `relation`
/// declares.
fn joint_link_manifest(
    node: &str,
    relation: &str,
    link_id: &str,
    emits: &str,
    consumes: &str,
) -> String {
    format!(
        r#"{{
            peppy_schema: "node/v1",
            manifest: {{
                name: "{node}",
                tag: "{TEST_NODE_TAG}",
                description: ["A test node."],
                {relation},
            }},
            interfaces: {{ topics: {{
                emits: [{{ link_id: "{link_id}", name: "{emits}" }}],
                consumes: [{{ link_id: "{link_id}", name: "{consumes}" }}],
            }} }},
            execution: {{ language: "rust", run_cmd: ["sleep", "300"] }},
        }}"#
    )
}

/// The service `service` of [`FOLLOWER`], which gives `answer` to each
/// request of the daemon.
async fn follower_answers(
    started: &StartedCoreNode,
    service: ServiceId,
    answer: core_node_api::Result<peppylib::Payload>,
) -> common::AbortOnDrop<peppylib::PeppyResult<()>> {
    let answer = answer.expect("the answer encodes");
    node_service_mock(started, FOLLOWER, FOLLOWER_ID, service.name(), move |_| {
        std::future::ready(Ok(answer.clone()))
    })
    .await
}

/// A command is judged only while its slot holds a device. A leader with no
/// device publishes its setpoints to nobody: the daemon follows no key for
/// them and flags nothing. A leader linked to a follower publishes them to
/// that follower, at the rate the contract declares: silent, the topic is
/// flagged, and the flag names the follower.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_is_judged_only_while_its_slot_holds_a_device() {
    const FREE_ID: &str = "leader_free";
    const LINKED_ID: &str = "leader_linked";
    let started = start_core_node_with_topic_monitor(TOPIC_INTERVAL).await;
    let contract_dir = TempDir::new().expect("contract dir");
    let contract_path = contract_dir.path().join("joint_link.json5");
    std::fs::write(&contract_path, JOINT_LINK).expect("write the contract");
    TestPackagesCache::new()
        .contract_fs_entry("joint_link", "v1", &contract_path, JOINT_LINK)
        .write(&started.peppy_dirs);

    let implements = r#"implements: [{ name: "joint_link", tag: "v1", link_id: "arm" }]"#;
    let follower = joint_link_manifest(FOLLOWER, implements, "arm", "states", "setpoints");
    let _follower_dir = add_node(&started, &follower).await;
    let _follower_probes = mocks(&started, FOLLOWER, FOLLOWER_ID).await;
    let _follower_admits = follower_answers(
        &started,
        ServiceId::WriteAdmission,
        WriteAdmissionResponse(Ok(())).encode(),
    )
    .await;
    let _follower_turns =
        follower_answers(&started, ServiceId::EndpointUpdate, LinkAck.encode()).await;
    run(&started, FOLLOWER, FOLLOWER_ID, never()).await;

    let depends_on = format!(
        r#"depends_on: {{ contracts: [{{
            name: "joint_link", tag: "v1", link_id: "{LEADER_SLOT}",
            cardinality: "zero_or_more", write_access: "while_linked",
        }}] }}"#
    );
    let leader = joint_link_manifest(LEADER, &depends_on, LEADER_SLOT, "setpoints", "states");
    let _leader_dir = add_node(&started, &leader).await;
    // Each leader answers with no publisher: it publishes nothing.
    let leaders = ScriptedNode::default();
    let device = ProducerRef::new(&started.core_node_name, FOLLOWER_ID)
        .at("arm".parse().expect("an endpoint"));
    let mut mocked = Vec::new();
    for (id, devices) in [
        (FREE_ID, BoundProducers::default()),
        (LINKED_ID, BoundProducers::from(device.clone())),
    ] {
        mocked.push((
            mocks(&started, LEADER, id).await,
            leaders.serve(&started, LEADER, id).await,
        ));
        let plan = NodeInstancePlan {
            slot_bindings: SlotBindings::from([(LEADER_SLOT.to_owned(), devices)]),
            ..default_instance_plan(id)
        };
        run_plan(&started, LEADER, plan, never())
            .await
            .expect("node_run completes")
            .completed();
    }

    // The monitors of the follower and of the two leaders.
    for second in 0..8 {
        wait_for_monitors(&started, 3).await;
        leaders.set(NodeTopicStatsResponse {
            taken_at_ns: second * SECOND_NS,
            publishers: Vec::new(),
            subscriptions: Vec::new(),
            wall_times: None,
        });
        turn(&started, 3).await;
    }

    let free = serialized(&started, FREE_ID);
    assert_eq!(free.flagged_topics, Vec::new());
    assert_eq!(free.health(), Some(InstanceHealth::Healthy));
    let setpoints_to_the_follower = format!(
        "setpoints (contract joint_link:v1) to {FOLLOWER_ID}/arm@{}",
        started.core_node_name
    );
    assert_eq!(
        serialized(&started, LINKED_ID).flagged_topics,
        vec![FlaggedTopic {
            topic: setpoints_to_the_follower,
            declared_hz: hertz(250.0),
            measured_hz: MeasuredHz::ZERO,
        }]
    );

    let topics = poll_core_node(&started, &StackTopicsRequest::new()).await;
    let commands: Vec<(&str, Option<ProducerRef>)> = topics
        .published
        .iter()
        .filter(|topic| topic.name.topic == "setpoints")
        .map(|topic| (topic.instance_id.as_str(), topic.to_device.clone()))
        .collect();
    assert_eq!(
        commands,
        vec![(LINKED_ID, Some(device))],
        "the key of the link, and none for the leader with no device"
    );
}
