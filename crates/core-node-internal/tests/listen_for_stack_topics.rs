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
    CALLER_INSTANCE_ID, StartedCoreNode, TEST_NODE_TAG, WAIT, core_node_target, mocks, never,
    node_service_mock, peer_daemon_service, poll_core_node, run, send_node_add_then_build,
    stack_log, start_core_node_with_topic_monitor, state_of, wait_for_supervision_end,
    write_peppy_json5,
};
use config::failure_kind::PeppyFailureKind;
use config::rate::{MeasuredHz, RateHz};
use config::runtime::ProducerRef;
use core_node::{ManualTime, TimeSource};
use core_node_api::encoding::{
    ClockRequest, ClockResponse, DeliveryLatency, LatencyStats, NodeInfoRequest, NodeInfoResponse,
    NodePublisherStats, NodeSourceStats, NodeStopRequest, NodeSubscriptionStats,
    NodeTopicStatsRequest, NodeTopicStatsResponse, PublishedTopic, RateCheck, StackTopicsRequest,
    StackTopicsResponse, TopicOwnerKind,
};
use core_node_api::{FlaggedTopic, InstanceHealth, InstanceState, SerializedInstance, ServiceId};
use node_stack::action_log::test_support::lines_without_time;
use peppylib::core_node::transport::poll_node_stop;
use peppylib::messaging::{Failure, SenderTarget, ServiceAnswer, ServiceRequestContext};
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
         72 Hz, below its declared rate of 100 Hz"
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

    // At its rate again: cleared at the first window at 85 % or more.
    publish_for(&started, &arm, 14, 6, 100, &mut joint_states, 0).await;
    let instance = serialized(&started, ARM_ID);
    assert_eq!(instance.flagged_topics, Vec::new());
    assert_eq!(instance.health(), Some(InstanceHealth::Healthy));
    let recovered = format!(
        "Instance '{ARM_ID}' of node '{ARM}:{TEST_NODE_TAG}' publishes topic `joint_state` at \
         86 Hz, at its declared rate of 100 Hz again"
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

/// A viewer that receives the joint state of an arm on another core node:
/// what `stack_topics` reports for it.
async fn reported_from_a_peer_arm(
    started: &StartedCoreNode,
    delivery_ns: Vec<i64>,
) -> DeliveryLatency {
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
    let source = &topics.subscriptions[0].sources[0];
    assert_eq!(source.from, ProducerRef::new(PEER, "arm_9"));
    source.delivery.clone()
}

/// The delivery times of a topic from another core node are corrected with
/// the offset between the clocks of the two daemons, which this daemon
/// measures against the `clock` service of the other one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivery_times_from_another_core_node_are_corrected_with_its_clock() {
    /// How far the clock of the peer leads the clock of this daemon.
    const PEER_LEADS_NS: u64 = 3_600 * SECOND_NS;
    let started = start_core_node_with_topic_monitor(TOPIC_INTERVAL).await;
    // The peer daemon answers each exchange at once, on a clock one hour
    // ahead: the offset this daemon measures is that hour, less at most half
    // the round trip of the exchange.
    let _peer_clock = peer_daemon_service(&started, PEER, ServiceId::Clock, |request| {
        let request = ClockRequest::decode(request.message().payload_bytes().as_ref())
            .expect("a clock request");
        let peer_time = request.client_send_time + PEER_LEADS_NS;
        std::future::ready(
            ClockResponse::new(request.client_send_time, peer_time, peer_time)
                .encode()
                .map_err(|error| Failure::new(PeppyFailureKind::AttemptFailed, error.to_string())),
        )
    })
    .await;

    // The producer stamped each message with a clock one hour ahead, so each
    // raw delivery time is one hour too short. Corrected, each one is about
    // 2 s: far above the error of the offset, whatever the speed of the host.
    let hour_ns = i64::try_from(PEER_LEADS_NS).expect("an hour fits");
    let raw_ns = 2 * i64::try_from(SECOND_NS).expect("a second fits") - hour_ns;
    let delivery = reported_from_a_peer_arm(&started, vec![raw_ns; 3]).await;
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
        stats.p50_ns <= two_seconds && two_seconds - stats.p50_ns <= uncertainty_ns,
        "2 s less the error of the offset, which is at most {uncertainty_ns} ns: {stats:?}"
    );
}

/// With no answer from the clock of the other daemon, the delivery times
/// cannot be corrected: they are flagged, with the reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivery_times_from_a_core_node_with_no_clock_are_flagged() {
    let started = start_core_node_with_topic_monitor(TOPIC_INTERVAL).await;
    let delivery = reported_from_a_peer_arm(&started, vec![1_000, 2_000]).await;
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

    let request = NodeStopRequest::new(ARM_ID);
    let stopped = poll_node_stop(
        &request,
        &started.caller_handle,
        &started.core_node_name,
        CALLER_INSTANCE_ID,
        core_node_target(&started.core_node_name),
        &started.core_node_name,
        core_node::node_stop_bound(started.node_stack.shutdown_grace()) + WAIT,
    );
    // The stop asks the node to shut down, which this node never answers, and
    // then kills it at the end of the grace, which only the test reaches.
    let grace = core_node::force_kill_deadline(started.node_stack.shutdown_grace());
    let advance = async {
        tokio::time::timeout(WAIT, time(&started).sleeping_for(grace))
            .await
            .expect("the stop waits for its force-kill deadline");
        time(&started).advance(grace);
    };
    let (stopped, ()) = tokio::join!(stopped, advance);
    stopped.expect("the instance stops");
    wait_for_supervision_end(&started, ARM_ID).await;

    let topics = poll_core_node(&started, &StackTopicsRequest::new()).await;
    assert_eq!(topics.published, Vec::new());
    assert_eq!(topics.unmeasured, Vec::new());
}
