//! Suite for `peppylib::testing`, the node-invariant cores behind generated
//! per-node mock/fixtures code. Mock semantics (scripted vs. manual service
//! responses, deterministic action producer-loss, lazy first-publish
//! readiness, the harness barrier and teardown convergence) are proven HERE,
//! once, before any codegen consumes them.

use std::assert_matches;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use config::node::{QoSProfile, TopicRetention};
use peppylib::PeppyError;
use peppylib::messaging::{
    ActionMessenger, DEFAULT_FEEDBACK_BOUND, NonEmptyPayload, PeerInfo, ProducerRef, SenderTarget,
    ServiceMessenger, ServiceTarget, TopicBuffer, TopicMessenger,
};
use peppylib::runtime::{NodeRunner, Processor, StandaloneConfig};
use peppylib::testing::{
    EphemeralRouter, HarnessClock, HarnessCore, MOCK_CLOCK_INSTANCE_ID, MockActionServerCore,
    MockClock, MockServiceCore, PublisherReadiness, STANDALONE_CORE_NODE, ServiceReadiness,
    ServiceReadinessKind, TestTopicPublisher, connect_messenger, subscribe_peer_pinned,
    wait_action_reachable, wait_service_reachable,
};
use peppylib::types::Payload;
use tempfile::TempDir;

const MOCK_CORE: &str = "mock_core";
const MOCK_INSTANCE: &str = "mock_1";
const CALLER_CORE: &str = "caller_core";
const CALLER_INSTANCE: &str = "caller_1";

fn node_target(name: &str) -> SenderTarget {
    SenderTarget::node(name, "v1").expect("test node target")
}

/// Minimal parameterless node manifest for the harness tests.
fn write_peppy_config(dir: &TempDir) -> PathBuf {
    let path = dir.path().join("peppy.json5");
    std::fs::write(
        &path,
        r#"{
            peppy_schema: "node/v1",
            manifest: { name: "test_node", tag: "v1", description: ["A test node."] },
            execution: { language: "rust", run_cmd: ["./target/debug/test_node"] },
        }"#,
    )
    .expect("peppy config should be written");
    path
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[expect(
    clippy::empty_structs_with_brackets,
    reason = "the parameters of a node are a JSON object, which a struct with braces describes"
)]
struct EmptyParameters {}

/// Scripted responses are served automatically in FIFO order; unscripted
/// requests park for `next_request`; every request lands in the capture
/// buffer in arrival order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mock_service_core_scripted_then_manual() {
    let router = EphemeralRouter::start().await.expect("start router");
    let mock_handle = router.connect().await.expect("mock session");
    let caller_handle = router.connect().await.expect("caller session");

    let mock = MockServiceCore::listen(
        &mock_handle,
        MOCK_CORE,
        MOCK_INSTANCE,
        node_target("dep_node"),
        "get_info",
    )
    .await
    .expect("mock service should listen");

    // Scripted path: the response is enqueued before the node calls.
    mock.enqueue_response(Payload::from_static(b"scripted-response"));
    let producer = ProducerRef::new(MOCK_CORE, MOCK_INSTANCE);
    // Cold-start gate: the caller session is fresh, so its first query can
    // race gossip discovery of the mock's queryable.
    wait_service_reachable(
        &caller_handle,
        CALLER_CORE,
        CALLER_INSTANCE,
        node_target("dep_node"),
        "get_info",
        &producer,
        Duration::from_secs(5),
    )
    .await
    .expect("mock service should become reachable");
    let scripted = ServiceMessenger::poll(
        &caller_handle,
        CALLER_CORE,
        CALLER_INSTANCE,
        node_target("dep_node"),
        "get_info",
        ServiceTarget::Producer(&producer),
        Payload::from_static(b"request-1"),
        Duration::from_secs(5),
    )
    .await
    .expect("scripted poll should succeed");
    assert_eq!(scripted.payload().as_ref(), b"scripted-response");

    // Manual path: the caller's poll parks until the test receives the
    // request, asserts on it, and responds.
    let caller_for_task = caller_handle.clone();
    let manual_poll = tokio::spawn(async move {
        let producer = ProducerRef::new(MOCK_CORE, MOCK_INSTANCE);
        ServiceMessenger::poll(
            &caller_for_task,
            CALLER_CORE,
            CALLER_INSTANCE,
            node_target("dep_node"),
            "get_info",
            ServiceTarget::Producer(&producer),
            Payload::from_static(b"request-2"),
            Duration::from_secs(5),
        )
        .await
    });

    let (context, responder) = mock
        .next_request(Duration::from_secs(5))
        .await
        .expect("manual request should arrive");
    assert_eq!(context.message().payload().as_ref(), b"request-2");
    assert_eq!(context.message().core_node(), CALLER_CORE);
    assert_eq!(context.message().instance_id(), CALLER_INSTANCE);
    responder
        .respond(Payload::from_static(b"manual-response"))
        .await
        .expect("manual respond should succeed");

    let manual = manual_poll
        .await
        .expect("poll task should not panic")
        .expect("manual poll should succeed");
    assert_eq!(manual.payload().as_ref(), b"manual-response");

    // Both requests were captured, in order, scripted and manual alike.
    let captured = mock.captured();
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0].message.payload().as_ref(), b"request-1");
    assert_eq!(captured[1].message.payload().as_ref(), b"request-2");
    assert_eq!(captured[0].message.core_node(), CALLER_CORE);

    drop(mock);
    router.shutdown().await.expect("router shutdown");
}

/// The deterministic producer-loss contract: `stop()` on a mock action server
/// with a live, user-held goal context must surface to the consumer as the
/// typed `ActionFeedbackProducerGone`, never as a clean feedback close and
/// never as a hang, because the disarmed context suppresses the drop-time
/// sentinel that would otherwise race the liveliness latch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mock_action_stop_yields_producer_gone_deterministically() {
    let router = EphemeralRouter::start().await.expect("start router");
    let mock_handle = router.connect().await.expect("mock session");
    let client_handle = router.connect().await.expect("client session");

    let mut mock = MockActionServerCore::expose(
        &mock_handle,
        MOCK_CORE,
        MOCK_INSTANCE,
        node_target("arm_node"),
        "move_arm",
        true,
    )
    .await
    .expect("mock action should expose");

    // Cold-start gate: the client session is fresh, so its first goal query
    // can race gossip discovery of the mock's queryable.
    wait_action_reachable(
        &client_handle,
        CALLER_CORE,
        CALLER_INSTANCE,
        node_target("arm_node"),
        "move_arm",
        &ProducerRef::new(MOCK_CORE, MOCK_INSTANCE),
        Duration::from_secs(5),
    )
    .await
    .expect("mock action should become reachable");

    // `send_goal` resolves only once the server answers admission, so it must
    // run concurrently with the mock's `next_goal` → `accept` below: exactly
    // the shape a node's consumed-action call has against a live server.
    let client_for_task = client_handle.clone();
    let goal_task = tokio::spawn(async move {
        ActionMessenger::send_goal(
            &client_for_task,
            CALLER_CORE,
            CALLER_INSTANCE,
            node_target("arm_node"),
            "move_arm",
            Some(&ProducerRef::new(MOCK_CORE, MOCK_INSTANCE)),
            Payload::from_static(b"goal"),
            DEFAULT_FEEDBACK_BOUND,
            Duration::from_secs(5),
        )
        .await
    });

    let pending = mock
        .next_goal(Duration::from_secs(5))
        .await
        .expect("goal should arrive");
    assert_eq!(pending.request_bytes(), b"goal");
    let context = pending
        .accept(Payload::from_static(b"accepted"))
        .await
        .expect("accept should succeed");
    let mut goal = goal_task
        .await
        .expect("send_goal task should not panic")
        .expect("send goal");
    context
        .publish_feedback(
            NonEmptyPayload::try_new(Payload::from_static(b"working"))
                .expect("feedback payload is non-empty"),
        )
        .await
        .expect("feedback should publish");

    let first = tokio::time::timeout(Duration::from_secs(5), goal.on_next_feedback())
        .await
        .expect("live goal must deliver feedback")
        .expect("feedback should arrive before the mock stops");
    assert_eq!(first.payload().as_ref(), b"working");

    // Stop the mock mid-goal with the context still held (as a test's MockGoal
    // handle would be) and tear down its session: the producer-loss shape.
    mock.stop();
    drop(mock_handle);

    let gone = tokio::time::timeout(Duration::from_secs(10), goal.on_next_feedback())
        .await
        .expect("producer loss must unblock the feedback drain, not hang");
    match gone {
        Err(PeppyError::ActionFeedbackProducerGone { action_name, .. }) => {
            assert_eq!(action_name, "move_arm");
        }
        other => panic!("expected ActionFeedbackProducerGone, got {other:?}"),
    }

    // Dropping the disarmed context afterwards is inert: no panic, no late
    // sentinel (the session is gone, so nothing could receive it anyway).
    drop(context);

    router.shutdown().await.expect("router shutdown");
}

/// The lazy first-publish barrier: with the subscriber already up, the very
/// first publish must be delivered (no sleeps anywhere); with no subscriber,
/// the publish fails loudly instead of dropping silently.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_topic_publisher_first_publish_is_delivered() {
    let router = EphemeralRouter::start().await.expect("start router");
    let sub_handle = router.connect().await.expect("subscriber session");
    let pub_handle = router.connect().await.expect("publisher session");

    let producer = ProducerRef::new(MOCK_CORE, MOCK_INSTANCE);
    let mut subscription = TopicMessenger::subscribe(
        &sub_handle,
        CALLER_CORE,
        CALLER_INSTANCE,
        node_target("camera"),
        "video_stream",
        &producer,
        QoSProfile::Reliable,
        TopicRetention::LiveOnly,
        TopicBuffer::Backpressure,
    )
    .await
    .expect("subscribe should succeed");

    let publisher = TestTopicPublisher::declare(
        &pub_handle,
        MOCK_CORE,
        MOCK_INSTANCE,
        node_target("camera"),
        None,
        "video_stream",
        QoSProfile::Reliable,
        TopicRetention::LiveOnly,
    )
    .await
    .expect("declare should succeed");

    publisher
        .publish(Payload::from_static(b"frame-1"))
        .await
        .expect("first publish must route");

    let received = tokio::time::timeout(Duration::from_secs(5), subscription.on_next_message())
        .await
        .expect("first publish must be delivered")
        .expect("subscription should be open");
    assert_eq!(received.payload().as_ref(), b"frame-1");

    // No subscriber: the publish errors after the (shortened) wait instead of
    // vanishing.
    let orphan = TestTopicPublisher::declare(
        &pub_handle,
        MOCK_CORE,
        MOCK_INSTANCE,
        node_target("camera"),
        None,
        "nobody_listens",
        QoSProfile::Reliable,
        TopicRetention::LiveOnly,
    )
    .await
    .expect("declare should succeed")
    .with_readiness_timeout(Duration::from_millis(250));
    let err = orphan
        .publish(Payload::from_static(b"lost"))
        .await
        .expect_err("publishing with no subscriber must fail loudly");
    assert!(
        err.to_string().contains("nobody_listens"),
        "error should name the topic, got: {err}"
    );

    router.shutdown().await.expect("router shutdown");
}

/// A test publisher declares its topic's retention: a subscription opened
/// after its publish reads the retained message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_topic_publisher_on_a_retaining_topic_serves_a_late_subscription() {
    let retains_latest = TopicRetention::latest(1).expect("1 is in range");
    let router = EphemeralRouter::start().await.expect("start router");
    let pub_handle = router.connect().await.expect("publisher session");
    let sub_handle = router.connect().await.expect("subscriber session");
    let producer = ProducerRef::new(MOCK_CORE, MOCK_INSTANCE);
    let subscribe = || {
        TopicMessenger::subscribe(
            &sub_handle,
            CALLER_CORE,
            CALLER_INSTANCE,
            node_target("arm"),
            "robot_mode",
            &producer,
            QoSProfile::Reliable,
            retains_latest,
            TopicBuffer::Backpressure,
        )
    };
    let mut first_subscription = subscribe().await.expect("subscribe should succeed");

    let publisher = TestTopicPublisher::declare(
        &pub_handle,
        MOCK_CORE,
        MOCK_INSTANCE,
        node_target("arm"),
        None,
        "robot_mode",
        QoSProfile::Reliable,
        retains_latest,
    )
    .await
    .expect("declare should succeed");
    publisher
        .publish(Payload::from_static(b"ready"))
        .await
        .expect("publish should succeed");

    let mut late_subscription = subscribe().await.expect("subscribe should succeed");
    for subscription in [&mut first_subscription, &mut late_subscription] {
        let received = tokio::time::timeout(Duration::from_secs(5), subscription.on_next_message())
            .await
            .expect("the message must be delivered")
            .expect("subscription should be open");
        assert_eq!(received.payload().as_ref(), b"ready");
    }

    router.shutdown().await.expect("router shutdown");
}

/// Full harness lifecycle: readiness barrier → setup spawn → the node's very
/// first publish is observed → shutdown convergence runs the registered
/// shutdown hooks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn harness_core_boots_node_observes_first_publish_and_converges() {
    let router = EphemeralRouter::start().await.expect("start router");
    let observer_handle = router.connect().await.expect("observer session");

    let temp_dir = TempDir::new().expect("temp dir");
    let peppy_config_path = write_peppy_config(&temp_dir);
    let instance_id = "harness_test_instance";

    // The harness-side observation subscription exists before the node does;
    // the barrier below is what guarantees the node's session has discovered
    // it before setup's first publish.
    let node_producer = ProducerRef::new(STANDALONE_CORE_NODE, instance_id);
    let mut status_sub = TopicMessenger::subscribe(
        &observer_handle,
        CALLER_CORE,
        CALLER_INSTANCE,
        node_target("test_node"),
        "status",
        &node_producer,
        QoSProfile::Reliable,
        TopicRetention::LiveOnly,
        TopicBuffer::Backpressure,
    )
    .await
    .expect("observation subscribe should succeed");

    let standalone_config = StandaloneConfig::new()
        .with_messaging(router.host(), router.port())
        .with_instance_id(instance_id);
    let readiness = [PublisherReadiness {
        target: node_target("test_node"),
        link_id: None,
        peer: None,
        topic: "status".to_string(),
    }];

    // A mock service declared before the node exists: the reachability half
    // of the barrier must make it visible to the node's session pre-setup.
    let mock_handle = router.connect().await.expect("mock session");
    let mock_service = MockServiceCore::listen(
        &mock_handle,
        "mock-core",
        "mock-1",
        node_target("dep_node"),
        "get_info",
    )
    .await
    .expect("mock service listens");
    let service_readiness = [ServiceReadiness {
        target: node_target("dep_node"),
        name: "get_info".to_string(),
        producer: ProducerRef::new("mock-core", "mock-1"),
        kind: ServiceReadinessKind::Service,
    }];

    let hook_ran = Arc::new(AtomicBool::new(false));
    let hook_flag = Arc::clone(&hook_ran);
    let harness = HarnessCore::start::<EmptyParameters, _, _>(
        peppy_config_path,
        standalone_config,
        &readiness,
        &service_readiness,
        async move |_params, node_runner| {
            let processor = node_runner.processor();
            let publisher = TopicMessenger::declare_publisher(
                node_runner.messenger(),
                processor.bound_core_node(),
                processor.bound_instance_id(),
                SenderTarget::node(processor.node_name(), processor.node_tag())?,
                None,
                "status",
                QoSProfile::Reliable,
                TopicRetention::LiveOnly,
            )
            .await?;
            // First publish, immediately: only the pre-setup barrier makes
            // this deliverable.
            publisher.publish(Payload::from_static(b"alive")).await?;
            node_runner.on_shutdown(async move {
                hook_flag.store(true, Ordering::SeqCst);
            });
            Ok(())
        },
    )
    .await
    .expect("harness should start");

    assert_eq!(harness.instance_id(), instance_id);
    assert_eq!(harness.bound_core_node(), "standalone-core");

    let first = tokio::time::timeout(Duration::from_secs(5), status_sub.on_next_message())
        .await
        .expect("the node's first publish must be observed")
        .expect("subscription should be open");
    assert_eq!(first.payload().as_ref(), b"alive");

    harness.shutdown().await.expect("harness shutdown");
    assert!(
        hook_ran.load(Ordering::SeqCst),
        "shutdown() must run the node's registered shutdown hooks"
    );

    drop(mock_service);
    router.shutdown().await.expect("router shutdown");
}

/// Every session of a harness opens with the harness wait of a message of a
/// QoS profile that drops: the sessions a router opens, by either entry
/// point, and the session of the node the harness boots. A node that runs
/// with no harness keeps the wait of a deployed session.
///
/// `pmi`'s `drop_wait` suite proves that a link holds such a message for the
/// wait of its session, and `pmi`'s config tests prove that the harness wait
/// is 1 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_session_of_a_harness_has_the_harness_drop_wait() {
    let router = EphemeralRouter::start().await.expect("start router");
    let temp_dir = TempDir::new().expect("temp dir");

    let mock_session = router.connect().await.expect("mock session");
    assert_eq!(
        mock_session.drop_wait().await,
        Some(pmi::DropWait::Harness),
        "a session the router opens"
    );
    let (host, port) = router.connection_target();
    let task_session = connect_messenger(&host, port).await.expect("task session");
    assert_eq!(
        task_session.drop_wait().await,
        Some(pmi::DropWait::Harness),
        "a session opened from the router's host and port"
    );

    let harness = HarnessCore::start::<EmptyParameters, _, _>(
        write_peppy_config(&temp_dir),
        StandaloneConfig::new()
            .with_messaging(router.host(), router.port())
            .with_instance_id("harness_node"),
        &[],
        &[],
        async |_params, _node_runner| Ok(()),
    )
    .await
    .expect("harness should start");
    assert_eq!(
        harness.node_runner().messenger().drop_wait().await,
        Some(pmi::DropWait::Harness),
        "the session of the node the harness boots"
    );
    harness.shutdown().await.expect("harness shutdown");

    let standalone =
        standalone_node_runner(&router, &temp_dir, config::runtime::ClockBinding::Wall).await;
    assert_eq!(
        standalone.messenger().drop_wait().await,
        Some(pmi::DropWait::Deployed),
        "the session of a node that no harness boots"
    );

    drop(standalone);
    drop((mock_session, task_session));
    router.shutdown().await.expect("router shutdown");
}

/// The node under the harness reads the setup budget its manifest declares,
/// as it does when it runs standalone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn harness_core_node_reads_the_setup_budget_of_its_manifest() {
    let router = EphemeralRouter::start().await.expect("start router");
    let temp_dir = TempDir::new().expect("temp dir");
    let peppy_config_path = temp_dir.path().join("peppy.json5");
    std::fs::write(
        &peppy_config_path,
        r#"{
            peppy_schema: "node/v1",
            manifest: { name: "test_node", tag: "v1", description: ["A test node."] },
            execution: {
                language: "rust",
                run_cmd: ["./target/debug/test_node"],
                setup_timeout_secs: 180,
            },
        }"#,
    )
    .expect("peppy config should be written");

    let harness = HarnessCore::start::<EmptyParameters, _, _>(
        peppy_config_path,
        StandaloneConfig::new()
            .with_messaging(router.host(), router.port())
            .with_instance_id("setup_budget_instance"),
        &[],
        &[],
        async |_params, _node_runner| Ok(()),
    )
    .await
    .expect("harness should start");
    assert_eq!(
        harness.node_runner().setup_timeout(),
        Duration::from_mins(3)
    );

    harness.shutdown().await.expect("harness shutdown");
    router.shutdown().await.expect("router shutdown");
}

/// A setup error is not swallowed by teardown: `shutdown()` propagates it so
/// the test fails even when its assertions never noticed the node was broken.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn harness_core_shutdown_propagates_setup_error() {
    let router = EphemeralRouter::start().await.expect("start router");
    let temp_dir = TempDir::new().expect("temp dir");
    let peppy_config_path = write_peppy_config(&temp_dir);

    let standalone_config = StandaloneConfig::new()
        .with_messaging(router.host(), router.port())
        .with_instance_id("failing_setup_instance");

    let harness = HarnessCore::start::<EmptyParameters, _, _>(
        peppy_config_path,
        standalone_config,
        &[],
        &[],
        async |_params, _node_runner| Err(PeppyError::Io(std::io::Error::other("setup boom"))),
    )
    .await
    .expect("harness start itself should succeed");

    let err = harness
        .shutdown()
        .await
        .expect_err("shutdown must propagate the setup error");
    assert!(
        err.to_string().contains("setup boom"),
        "expected the setup error, got: {err}"
    );

    router.shutdown().await.expect("router shutdown");
}

/// A setup that panics: what a node whose entry point hits a bug looks like
/// to its harness.
async fn panicking_setup(
    _params: EmptyParameters,
    _node_runner: Arc<NodeRunner>,
) -> peppylib::PeppyResult<()> {
    panic!("setup panics on purpose");
}

/// A setup panic is not swallowed by teardown either: `shutdown()` turns the
/// panicked task into an error naming the panic.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn harness_core_shutdown_reports_a_setup_panic() {
    let router = EphemeralRouter::start().await.expect("start router");
    let temp_dir = TempDir::new().expect("temp dir");
    let peppy_config_path = write_peppy_config(&temp_dir);

    let standalone_config = StandaloneConfig::new()
        .with_messaging(router.host(), router.port())
        .with_instance_id("panicking_setup_instance");

    let harness = HarnessCore::start::<EmptyParameters, _, _>(
        peppy_config_path,
        standalone_config,
        &[],
        &[],
        panicking_setup,
    )
    .await
    .expect("harness start itself should succeed");

    let err = harness
        .shutdown()
        .await
        .expect_err("shutdown must report the setup panic");
    assert!(
        err.to_string().contains("the node's setup task panicked"),
        "expected the setup panic, got: {err}"
    );

    router.shutdown().await.expect("router shutdown");
}

/// The statically pinned peer subscription matches a pairing publisher
/// exactly (producer identity, pairing target, producer-side `link_id`, and
/// the mock's own slot as the recipient), so a mock peer receives what the
/// node emits to it on its pairing slot: the seam generated pairing mocks
/// are built on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_peer_pinned_receives_slot_scoped_publishes() {
    let router = EphemeralRouter::start().await.expect("start router");
    let node_handle = router.connect().await.expect("node session");
    let mock_handle = router.connect().await.expect("mock session");

    let pairing = SenderTarget::pairing("arm_link", "v1").expect("pairing target");
    let mut subscription = subscribe_peer_pinned(
        &mock_handle,
        "mock-core",
        "mock-arm",
        "controller",
        pairing.clone(),
        &ProducerRef::new("standalone-core", "node_1"),
        "arm",
        "joint_commands",
        QoSProfile::Reliable,
    )
    .await
    .expect("pinned subscription");

    // The publisher side is exactly how the node's generated pairing
    // publisher declares: pairing target, its own link_id, and the peer.
    let publisher = TestTopicPublisher::declare_to_peer(
        &node_handle,
        "standalone-core",
        "node_1",
        pairing,
        "arm",
        "joint_commands",
        QoSProfile::Reliable,
        PeerInfo {
            producer: ProducerRef::new("mock-core", "mock-arm"),
            peer_link_id: "controller".to_string(),
        },
    )
    .await
    .expect("declare slot-scoped publisher");
    publisher
        .publish(Payload::from_static(b"cmd"))
        .await
        .expect("publish");

    let message = tokio::time::timeout(Duration::from_secs(5), subscription.on_next_message())
        .await
        .expect("the slot-scoped publish must reach the pinned subscription")
        .expect("subscription should be open");
    assert_eq!(message.payload().as_ref(), b"cmd");

    router.shutdown().await.expect("router shutdown");
}

/// A test can leave a pairing mock's subscription unread. The subscription
/// keeps its newest messages and never holds up the mock's session: the node
/// emits one message more than the unread queue holds, then one message on a
/// second topic of the slot. The second message reaches the mock, and the
/// unread topic holds every message but the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_peer_pinned_keeps_the_newest_messages_and_never_holds_up_its_session() {
    let router = EphemeralRouter::start().await.expect("start router");
    let node_handle = router.connect().await.expect("node session");
    let mock_handle = router.connect().await.expect("mock session");

    let pairing = SenderTarget::pairing("arm_link", "v1").expect("pairing target");
    let node = ProducerRef::new("standalone-core", "node_1");
    let mock_peer = PeerInfo {
        producer: ProducerRef::new("mock-core", "mock-arm"),
        peer_link_id: "controller".to_string(),
    };
    let subscribe = |topic| {
        subscribe_peer_pinned(
            &mock_handle,
            "mock-core",
            "mock-arm",
            "controller",
            pairing.clone(),
            &node,
            "arm",
            topic,
            QoSProfile::Reliable,
        )
    };
    let mut commands = subscribe("joint_commands")
        .await
        .expect("pinned subscription");
    let mut markers = subscribe("marker").await.expect("pinned subscription");

    // Both topics share one QoS, so the link delivers them in publish order.
    let declare = |topic| {
        TestTopicPublisher::declare_to_peer(
            &node_handle,
            "standalone-core",
            "node_1",
            pairing.clone(),
            "arm",
            topic,
            QoSProfile::Reliable,
            mock_peer.clone(),
        )
    };
    let command_publisher = declare("joint_commands").await.expect("declare publisher");
    let marker_publisher = declare("marker").await.expect("declare publisher");

    // A reliable topic's subscription queue has the standard tier's size,
    // and a session opened with `EphemeralRouter::connect` takes the default
    // sizes, `SubscriberBufferSizes::default()`.
    let capacity = pmi::SubscriberBufferSizes::default().standard;
    let published = 1..=capacity + 1;
    for index in published.clone() {
        command_publisher
            .publish(Payload::from(format!("cmd-{index}").into_bytes()))
            .await
            .expect("publish command");
    }
    marker_publisher
        .publish(Payload::from_static(b"marker"))
        .await
        .expect("publish marker");

    let marker = tokio::time::timeout(Duration::from_secs(5), markers.on_next_message())
        .await
        .expect("the unread commands must not hold up the marker")
        .expect("subscription should be open");
    assert_eq!(marker.payload().as_ref(), b"marker");

    // Every command came before the marker, so the queue holds its newest
    // commands now.
    let mut kept = Vec::new();
    for _ in 0..capacity {
        let command = tokio::time::timeout(Duration::from_secs(5), commands.on_next_message())
            .await
            .expect("the queue holds its newest commands")
            .expect("subscription should be open");
        kept.push(String::from_utf8_lossy(command.payload().as_ref()).into_owned());
    }
    let newest: Vec<String> = published
        .skip(1)
        .map(|index| format!("cmd-{index}"))
        .collect();
    assert_eq!(kept, newest, "the queue drops the oldest command only");

    router.shutdown().await.expect("router shutdown");
}

/// A standalone `NodeRunner` against `router`, exactly what a harness-booted
/// node's runtime looks like to `peppylib::clock`.
async fn standalone_node_runner(
    router: &EphemeralRouter,
    temp_dir: &TempDir,
    clock: config::runtime::ClockBinding,
) -> NodeRunner {
    let peppy_config_path = write_peppy_config(temp_dir);
    let standalone_config = StandaloneConfig::new()
        .with_messaging(router.host(), router.port())
        .with_instance_id(CALLER_INSTANCE)
        .with_clock(clock);
    let processor = Processor::new_standalone(&peppy_config_path, &standalone_config)
        .expect("standalone processor");
    NodeRunner::new(processor).await.expect("node runner")
}

/// Gates the node's session on the mock clock's queryable, the exact entry
/// the generated harness feeds its pre-setup barrier.
async fn wait_clock_reachable(node_runner: &NodeRunner, clock: &MockClock) {
    let readiness = clock.readiness().expect("clock readiness entry");
    let processor = node_runner.processor();
    wait_service_reachable(
        node_runner.messenger(),
        processor.bound_core_node(),
        processor.bound_instance_id(),
        readiness.target.clone(),
        &readiness.name,
        &readiness.producer,
        Duration::from_secs(10),
    )
    .await
    .expect("mock clock service should become reachable");
}

/// A wall-mode mock clock is a wall-mode daemon to the node: `synchronize`
/// completes the NTP exchange, the `clock` topic ticks by itself, and a
/// scripted skew shows up in both, so offset-handling code is testable
/// without touching a host clock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mock_clock_wall_serves_synchronize_ticks_and_scripted_skew() {
    let router = EphemeralRouter::start().await.expect("start router");
    let clock_handle = router.connect().await.expect("clock session");
    let temp_dir = TempDir::new().expect("temp dir");

    let clock = MockClock::start(
        &clock_handle,
        STANDALONE_CORE_NODE,
        MOCK_CLOCK_INSTANCE_ID,
        HarnessClock::Wall,
    )
    .await
    .expect("start wall mock clock");
    let binding = clock.binding().expect("the harness binding");
    let node_runner = standalone_node_runner(&router, &temp_dir, binding).await;
    wait_clock_reachable(&node_runner, &clock).await;

    let sync = peppylib::clock::synchronize(&node_runner, Some(Duration::from_secs(5)))
        .await
        .expect("synchronize against the wall mock clock");
    assert!(
        sync.raw.server_recv_time <= sync.raw.server_send_time,
        "t1 must be stamped before t2: {} > {}",
        sync.raw.server_recv_time,
        sync.raw.server_send_time,
    );

    // Script the daemon's clock an hour ahead. The measured offset must land
    // near it: the slack prices a full round trip plus scheduling noise, four
    // orders of magnitude below the skew, so the assertion cannot flake on a
    // slow host.
    const HOUR_NS: i64 = 3_600_000_000_000;
    clock.set_offset_ns(HOUR_NS);
    let skewed = peppylib::clock::synchronize(&node_runner, Some(Duration::from_secs(5)))
        .await
        .expect("synchronize against the skewed clock");
    assert!(
        (skewed.offset_ns - HOUR_NS).abs() < HOUR_NS / 2,
        "expected ~1h offset, got {} ns",
        skewed.offset_ns,
    );

    // The periodic tick publisher carries the same skewed source.
    let mut subscription = peppylib::clock::subscribe(&node_runner, TopicBuffer::KeepLatest)
        .await
        .expect("subscribe to the clock topic");
    let tick = tokio::time::timeout(Duration::from_secs(10), subscription.on_next_tick())
        .await
        .expect("a wall mock clock must tick by itself")
        .expect("tick decodes")
        .expect("subscription open");
    let wall_now = peppylib::clock::wall_now_ns().expect("wall clock");
    assert!(
        tick.time() > wall_now.saturating_add((HOUR_NS / 2) as u64),
        "tick {} should carry the scripted skew (wall {})",
        tick.time(),
        wall_now,
    );

    // Driving a domain at a wall-time node is a test bug surfaced loudly.
    let err = clock
        .tick(42)
        .await
        .expect_err("a wall-time clock ticks itself");
    assert!(
        err.to_string().contains("HarnessClock::Consumer"),
        "unexpected error: {err}"
    );

    drop(node_runner);
    router.shutdown().await.expect("router shutdown");
}

/// A node booted onto the harness's simulated domain reads nothing until the
/// test supplies an instant, then reads exactly what it supplied, by the time
/// `tick` returns. The `clock` service keeps answering from wall time, which
/// is what a daemon serves whatever its instances read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mock_clock_consumer_drives_the_nodes_own_clock() {
    let router = EphemeralRouter::start().await.expect("start router");
    let clock_handle = router.connect().await.expect("clock session");
    let temp_dir = TempDir::new().expect("temp dir");

    let mut clock = MockClock::start(
        &clock_handle,
        STANDALONE_CORE_NODE,
        MOCK_CLOCK_INSTANCE_ID,
        HarnessClock::Consumer,
    )
    .await
    .expect("start a consumer-mode mock clock");
    let binding = clock.binding().expect("the harness binding");
    let node_runner = standalone_node_runner(&router, &temp_dir, binding).await;
    wait_clock_reachable(&node_runner, &clock).await;

    // The daemon's clock service serves wall time in every domain, so this
    // answers before any tick.
    let sync = peppylib::clock::synchronize(&node_runner, Some(Duration::from_secs(5)))
        .await
        .expect("the service answers from wall time in every domain");
    assert!(sync.raw.server_recv_time > 0);

    let err = clock
        .tick(1)
        .await
        .expect_err("a tick waits for the node it was attached to");
    assert!(
        err.to_string().contains("MockClock::attach"),
        "unexpected error: {err}"
    );
    clock.attach(&node_runner).await.expect("attach the node");

    let peppy_clock = peppylib::clock::for_node(&node_runner)
        .await
        .expect("build PeppyClock");
    assert_matches!(
        peppy_clock.now_ns(),
        Err(PeppyError::ClockNotReady),
        "a domain that has not ticked is not ready",
    );

    const SIM_NS: u64 = 42_000_000_000;
    clock.tick(SIM_NS).await.expect("tick");
    assert_eq!(peppy_clock.now_ns().expect("the tick was read"), SIM_NS);
    // A tick equal to the newest one is delivered and read too.
    clock.tick(SIM_NS).await.expect("tick the same instant");

    // `0` is the wire's not-ready sentinel; ticking it stores the clamped 1.
    clock.tick(0).await.expect("tick zero");
    assert_eq!(peppy_clock.now_ns().expect("the tick was read"), 1);

    drop(peppy_clock);
    drop(node_runner);
    router.shutdown().await.expect("router shutdown");
}

/// A tick the node's clock does not read within the delivery bound is a
/// wiring bug, reported with the tick it lost. A reader of the domain routes
/// the publish; the node the clock is attached to runs on wall time, so its
/// clock reads no tick.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mock_clock_tick_fails_loudly_when_the_node_never_reads_it() {
    let router = EphemeralRouter::start().await.expect("start router");
    let clock_handle = router.connect().await.expect("clock session");
    let temp_dir = TempDir::new().expect("temp dir");

    let mut clock = MockClock::start(
        &clock_handle,
        STANDALONE_CORE_NODE,
        MOCK_CLOCK_INSTANCE_ID,
        HarnessClock::Consumer,
    )
    .await
    .expect("start a consumer-mode mock clock")
    .with_delivery_timeout(Duration::from_millis(10));
    let binding = clock.binding().expect("the harness binding");
    let reader = standalone_node_runner(&router, &temp_dir, binding).await;
    let reader_clock = peppylib::clock::for_node(&reader)
        .await
        .expect("the reader's clock subscribes to the domain");
    let wall_node =
        standalone_node_runner(&router, &temp_dir, config::runtime::ClockBinding::Wall).await;
    clock.attach(&wall_node).await.expect("attach the node");

    let err = clock
        .tick(7)
        .await
        .expect_err("the attached node's clock reads no tick");
    assert!(
        err.to_string()
            .contains("the clock of the node under test did not read the tick 7"),
        "unexpected error: {err}"
    );

    drop(reader_clock);
    drop(reader);
    drop(wall_node);
    router.shutdown().await.expect("router shutdown");
}

/// A node booted as its domain's publisher supplies the time itself: the
/// harness publishes nothing, and driving the domain from the test is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mock_clock_publisher_leaves_the_domain_to_the_node() {
    let router = EphemeralRouter::start().await.expect("start router");
    let clock_handle = router.connect().await.expect("clock session");
    let temp_dir = TempDir::new().expect("temp dir");

    let clock = MockClock::start(
        &clock_handle,
        STANDALONE_CORE_NODE,
        MOCK_CLOCK_INSTANCE_ID,
        HarnessClock::Publisher,
    )
    .await
    .expect("start a publisher-mode mock clock");
    let binding = clock.binding().expect("the harness binding");
    let node_runner = standalone_node_runner(&router, &temp_dir, binding).await;
    wait_clock_reachable(&node_runner, &clock).await;

    let publisher = peppylib::clock::ClockPublisher::for_node(&node_runner)
        .await
        .expect("asking is not an error")
        .expect("the harness named this node the publisher");

    const SIM_NS: u64 = 5_000_000_000;
    publisher.publish(SIM_NS).await.expect("publish an instant");

    let peppy_clock = peppylib::clock::for_node(&node_runner)
        .await
        .expect("build PeppyClock");
    assert_eq!(
        peppy_clock
            .now_ns()
            .expect("a source reads what it committed"),
        SIM_NS
    );

    let err = clock
        .tick(1)
        .await
        .expect_err("only the node supplies its own domain");
    assert!(
        err.to_string().contains("HarnessClock::Consumer"),
        "unexpected error: {err}"
    );

    drop(peppy_clock);
    drop(node_runner);
    router.shutdown().await.expect("router shutdown");
}

/// The queue of a clock subscription on a standalone node's session. A clock
/// subscription rides the `sensor_data` tier, and the session takes its sizes
/// from the discovery section of its runtime config, which a standalone node
/// leaves at its defaults.
fn node_clock_queue() -> u64 {
    config::runtime::DiscoveryConfig::default().high_throughput_buffer_size as u64
}

/// What publishes a clock's ticks in the tests below.
trait TickPublisher: Send + 'static {
    async fn publish_tick(&self, time: u64) -> Result<(), PeppyError>;
}

/// A node that supplies its clock domain.
impl TickPublisher for peppylib::clock::ClockPublisher {
    async fn publish_tick(&self, time: u64) -> Result<(), PeppyError> {
        self.publish(time).await
    }
}

/// A publisher of the core node's wall `clock` topic, as the daemon declares
/// it.
impl TickPublisher for peppylib::messaging::TopicPublisher {
    async fn publish_tick(&self, time: u64) -> Result<(), PeppyError> {
        let tick = core_node_api::encoding::ClockTick::new(time);
        self.publish(tick.encode().expect("a tick encodes")).await
    }
}

/// Publishes a tick for each of `times` from a thread of its own, and waits,
/// within the failure bound, for every publish to return. The node's session
/// hands each publish to its own subscriptions inside the publish, so a
/// subscription that waited for room would block the publish itself. On a
/// thread of its own, a blocked publish fails this wait instead of stopping
/// the test's runtime.
async fn publish_ticks_on_own_thread(
    publisher: impl TickPublisher,
    times: std::ops::RangeInclusive<u64>,
) {
    let (burst_done, burst_outcome) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("burst runtime");
        let outcome = runtime.block_on(async {
            for time in times {
                publisher.publish_tick(time).await?;
            }
            Ok::<(), PeppyError>(())
        });
        let _ = burst_done.send(outcome.map_err(|error| error.to_string()));
    });
    tokio::time::timeout(Duration::from_secs(10), burst_outcome)
        .await
        .expect("the unread ticks must not hold up the node's publishes")
        .expect("the burst thread reports")
        .expect("every tick publishes");
}

/// Reads the ticks `ticks` holds and checks they are `times`, in order.
async fn expect_ticks(
    ticks: &mut peppylib::clock::ClockSubscription,
    times: impl Iterator<Item = u64>,
) {
    for time in times {
        let tick = tokio::time::timeout(Duration::from_secs(5), ticks.on_next_tick())
            .await
            .expect("the subscription holds its newest ticks")
            .expect("tick decodes")
            .expect("subscription open");
        assert_eq!(
            tick.time(),
            time,
            "the subscription drops the oldest tick only"
        );
    }
}

/// A test can leave a clock subscription on the node's own session unread.
/// With `TopicBuffer::KeepLatest` it keeps the newest ticks and never holds
/// up the session: the node publishes its domain's ticks, one more than the
/// subscription holds, every publish returns, and the subscription then
/// holds every tick but the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unread_keep_latest_clock_subscription_never_holds_up_the_node() {
    let router = EphemeralRouter::start().await.expect("start router");
    let clock_handle = router.connect().await.expect("clock session");
    let temp_dir = TempDir::new().expect("temp dir");

    let clock = MockClock::start(
        &clock_handle,
        STANDALONE_CORE_NODE,
        MOCK_CLOCK_INSTANCE_ID,
        HarnessClock::Publisher,
    )
    .await
    .expect("start a publisher-mode mock clock");
    let binding = clock.binding().expect("the harness binding");
    let node_runner = standalone_node_runner(&router, &temp_dir, binding).await;
    wait_clock_reachable(&node_runner, &clock).await;

    let publisher = peppylib::clock::ClockPublisher::for_node(&node_runner)
        .await
        .expect("asking is not an error")
        .expect("the harness named this node the publisher");
    let mut ticks = peppylib::clock::subscribe(&node_runner, TopicBuffer::KeepLatest)
        .await
        .expect("subscribe to the node's own domain");

    let published = 1..=node_clock_queue() + 1;
    publish_ticks_on_own_thread(publisher, published.clone()).await;
    // The publishes are done, so the subscription holds its newest ticks now.
    expect_ticks(&mut ticks, published.skip(1)).await;

    drop(ticks);
    drop(node_runner);
    router.shutdown().await.expect("router shutdown");
}

/// The wall-time twin of the test above. A node bound to wall time reads its
/// core node's `clock` topic, so the ticks come from a publisher on that
/// topic, declared on the node's own session as the daemon declares its own:
/// the core node's target and the reserved default `link_id`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unread_keep_latest_wall_clock_subscription_never_holds_up_the_node() {
    let router = EphemeralRouter::start().await.expect("start router");
    let temp_dir = TempDir::new().expect("temp dir");
    let node_runner =
        standalone_node_runner(&router, &temp_dir, config::runtime::ClockBinding::Wall).await;

    let mut ticks = peppylib::clock::subscribe(&node_runner, TopicBuffer::KeepLatest)
        .await
        .expect("subscribe to the core node's clock");
    let core_node = node_runner.processor().bound_core_node().to_string();
    let publisher = TopicMessenger::declare_publisher(
        node_runner.messenger(),
        &core_node,
        "daemon_1",
        SenderTarget::node(&core_node, core_node_api::names::CORE_NODE_TAG)
            .expect("core node target"),
        Some(pmi::DEFAULT_LINK_ID),
        core_node_api::TopicId::Clock.name(),
        QoSProfile::SensorData,
        TopicRetention::LiveOnly,
    )
    .await
    .expect("declare the core node's clock publisher");

    let published = 1..=node_clock_queue() + 1;
    publish_ticks_on_own_thread(publisher, published.clone()).await;
    // The publishes are done, so the subscription holds its newest ticks now.
    expect_ticks(&mut ticks, published.skip(1)).await;

    drop(ticks);
    drop(node_runner);
    router.shutdown().await.expect("router shutdown");
}
