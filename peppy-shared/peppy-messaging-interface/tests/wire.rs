//! End-to-end roundtrip tests for the typed `MessengerBackend` API against a
//! real honez router. Validates that every (sender × receiver) combination of
//! the wire protocol actually exchanges messages over the bus.
//!
//! Gated on `build_honez` because each test spawns a honezd process. Serialized
//! via [`common::HONEZ_SERIAL`] to avoid parallel-startup handshake flakiness.
//! Each test runs the sender and the receiver on the router's session, which
//! reaches its own subscribers and queryables with no discovery.

#![cfg(feature = "build_honez")]

mod common;
use common::{HONEZ_SERIAL, RECV_TIMEOUT, next_message, next_request, test_node_target};

use bytes::Bytes;
use config::node::TopicRetention;
use config::write_access::TurnId;
use pmi::{
    ActionWireReceiver, ActionWireSender, FeedbackBound, FeedbackBuffer, HonezAdapter,
    MessengerBackend, Payload, ProducerRef, PublisherQoS, ReplyStream, SenderTarget, ServiceKind,
    ServiceQueryKind, ServiceWireReceiver, ServiceWireSender, SubscriberQoS, TopicBuffer,
    TopicMessage, TopicWireReceiver, TopicWireSender,
};

/// Waits for the next reply on a service `ReplyStream` and returns its
/// underlying [`TopicMessage`] (caller-visible payload + responder identity).
/// Panics on timeout. Tests in this file send a single `Response`-kind
/// reply per request, so callers don't need to inspect the reply kind.
async fn recv_reply(stream: &mut ReplyStream, label: &str) -> TopicMessage {
    tokio::time::timeout(RECV_TIMEOUT, stream.rx.recv())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for reply on {label}"))
        .unwrap_or_else(|| panic!("reply stream closed before message on {label}"))
        .into_message()
}

// ─── Topics ───────────────────────────────────────────────────────────────

/// Publishes `body` from `sender` through a fresh ephemeral router and returns
/// the message that a live subscription of `receiver` reads.
async fn run_topic_roundtrip(
    sender: &TopicWireSender,
    receiver: &TopicWireReceiver,
    body: Bytes,
    label: &str,
) -> TopicMessage {
    let mut instance =
        HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .expect("Failed to start honezd process");
    instance.messenger().start_session().await.unwrap();

    let sub = instance
        .messenger()
        .subscribe_topic(
            receiver,
            SubscriberQoS::Standard,
            TopicRetention::LiveOnly,
            TopicBuffer::Backpressure,
        )
        .await
        .unwrap();

    instance
        .messenger()
        .publish_topic(
            sender,
            Payload::from_bytes(body),
            PublisherQoS::Standard,
            true,
        )
        .await
        .unwrap();

    next_message(&sub, label).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn topic_native_roundtrip() {
    let _lock = HONEZ_SERIAL.lock().await;
    let sender = TopicWireSender::new(
        "core_pub",
        "publisher_inst",
        test_node_target("uvc_camera"),
        None,
        "video_stream",
    )
    .expect("valid wire fields");
    let receiver = TopicWireReceiver::new(
        "core_sub",
        "subscriber_inst",
        Some("core_pub"),
        Some("publisher_inst"),
        Some(test_node_target("uvc_camera")),
        None,
        "video_stream",
    )
    .expect("valid wire fields");

    let body = Bytes::from_static(b"native_frame");
    let received = run_topic_roundtrip(
        &sender,
        &receiver,
        body.clone(),
        "topic_native_roundtrip sub",
    )
    .await;
    assert_eq!(received.payload(), &body);
    assert_eq!(received.core_node(), "core_pub");
    assert_eq!(received.instance_id(), "publisher_inst");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn topic_contract_roundtrip() {
    let _lock = HONEZ_SERIAL.lock().await;
    let target = SenderTarget::contract("manipulator", "v1-rc2").expect("valid target");
    let sender = TopicWireSender::new("core_pub", "pub_inst", target.clone(), None, "joint_states")
        .expect("valid wire fields");
    let receiver = TopicWireReceiver::new(
        "core_sub",
        "sub_inst",
        Some("core_pub"),
        Some("pub_inst"),
        Some(target),
        None,
        "joint_states",
    )
    .expect("valid wire fields");

    let body = Bytes::from_static(b"q=[0.1,0.2,0.3]");
    let received = run_topic_roundtrip(
        &sender,
        &receiver,
        body.clone(),
        "topic_contract_roundtrip sub",
    )
    .await;
    assert_eq!(received.payload(), &body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_to_a_device_arrives_with_its_turn() {
    let _lock = HONEZ_SERIAL.lock().await;
    let contract = SenderTarget::contract("drive_link", "v1").expect("valid target");
    let device = ProducerRef::new("core_robot", "backbone_inst");
    let mut instance =
        HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .expect("Failed to start honezd process");
    instance.messenger().start_session().await.unwrap();
    let commands = instance
        .messenger()
        .subscribe_topic(
            &TopicWireReceiver::written_to(
                "core_sub",
                "reader_inst",
                contract.clone(),
                &device,
                "drive_commands",
            )
            .expect("valid wire fields"),
            SubscriberQoS::Standard,
            TopicRetention::LiveOnly,
            TopicBuffer::Backpressure,
        )
        .await
        .unwrap();
    let turn = TurnId::new(1_766_880_000_123);
    instance
        .messenger()
        .declare_topic_publisher(
            &TopicWireSender::to_device(
                "core_pub",
                "commander_inst",
                contract,
                "drive_commands",
                &device,
            )
            .expect("valid wire fields"),
            PublisherQoS::Standard,
            TopicRetention::LiveOnly,
        )
        .unwrap()
        .publish_in_turn(Bytes::from_static(b"forward"), turn)
        .await
        .unwrap();

    let command = next_message(&commands, "a command to the device").await;
    assert_eq!(command.payload(), &Bytes::from_static(b"forward"));
    assert_eq!(command.turn(), turn);
    assert_eq!(command.instance_id(), "commander_inst");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn topic_wildcard_subscriber() {
    let _lock = HONEZ_SERIAL.lock().await;
    let sender = TopicWireSender::new(
        "any_publisher_core",
        "any_publisher_inst",
        test_node_target("uvc_camera"),
        None,
        "frames",
    )
    .expect("valid wire fields");
    // Receiver is fully untargeted: both `from_core_node` and `from_instance_id` None.
    let receiver = TopicWireReceiver::new(
        "subscriber_core",
        "subscriber_inst",
        None,
        None,
        Some(test_node_target("uvc_camera")),
        None,
        "frames",
    )
    .expect("valid wire fields");

    let body = Bytes::from_static(b"frame_42");
    let received = run_topic_roundtrip(
        &sender,
        &receiver,
        body.clone(),
        "topic_wildcard_subscriber sub",
    )
    .await;
    assert_eq!(received.payload(), &body);
}

// ─── Services ─────────────────────────────────────────────────────────────

fn service_receiver() -> ServiceWireReceiver {
    ServiceWireReceiver::new(
        "server_core",
        "server_inst",
        test_node_target("robot_arm"),
        "ping",
        ServiceKind::Service,
    )
    .expect("valid wire fields")
}

fn service_sender(target: Option<&ProducerRef>) -> ServiceWireSender {
    ServiceWireSender::new(
        "client_core",
        "client_inst",
        target,
        test_node_target("robot_arm"),
        "ping",
        ServiceKind::Service,
    )
    .expect("valid wire fields")
}

async fn run_service_roundtrip(sender: ServiceWireSender) {
    let mut instance =
        HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .unwrap();
    instance.messenger().start_session().await.unwrap();

    let receiver = service_receiver();
    let queryable = instance
        .messenger()
        .listen_service(&receiver)
        .await
        .unwrap();

    let request_payload = Payload::from_bytes(Bytes::from_static(b"ping?"));
    let mut reply_stream = instance
        .messenger()
        .call_service(
            &sender,
            request_payload,
            ServiceQueryKind::UserRequest,
            Some(RECV_TIMEOUT),
        )
        .await
        .unwrap();

    // Server: wait for the request and verify the producer-bound link_id.
    let incoming = next_request(&queryable, "the service request").await;
    assert_eq!(incoming.link_id, pmi::DEFAULT_LINK_ID);
    assert_eq!(incoming.kind, ServiceQueryKind::UserRequest);

    // Server: respond via the token.
    let response_body = Bytes::from_static(b"pong");
    incoming
        .token
        .respond_response(Payload::from_bytes(response_body.clone()))
        .await
        .unwrap();

    // Client: read the user payload. (Honez delivers every reply with
    // `ConsolidationMode::None`; this test sends one reply and the adapter
    // adds no ACK.)
    let response = recv_reply(&mut reply_stream, "service reply_stream").await;
    assert_eq!(response.payload(), &response_body);
}

// Two target shapes exist on the wire: a full `(core_node,
// instance_id)` pin and a full wildcard (the discovery probe shape).
// Half-pinned selectors are unrepresentable at the constructor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_specific_request_response() {
    let _lock = HONEZ_SERIAL.lock().await;
    run_service_roundtrip(service_sender(Some(&ProducerRef::new(
        "server_core",
        "server_inst",
    ))))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_full_broadcast() {
    let _lock = HONEZ_SERIAL.lock().await;
    run_service_roundtrip(service_sender(None)).await;
}

// ─── Actions ──────────────────────────────────────────────────────────────

fn action_receiver() -> ActionWireReceiver {
    ActionWireReceiver::new(
        "server_core",
        "server_inst",
        test_node_target("robot_arm"),
        "pick_place",
    )
    .expect("valid wire fields")
}

fn action_sender() -> ActionWireSender {
    ActionWireSender::new(
        "client_core",
        "client_inst",
        Some(&ProducerRef::new("server_core", "server_inst")),
        test_node_target("robot_arm"),
        "pick_place",
    )
    .expect("valid wire fields")
}

fn feedback_buffer() -> FeedbackBuffer {
    FeedbackBuffer::new(FeedbackBound::new(
        std::num::NonZeroUsize::new(128).expect("a bound above zero"),
    ))
}

/// A feedback subscription takes its own bound of unread messages: the
/// session's buffer size for a QoS tier never sizes it, so the channel the
/// reader drains has no capacity of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_feedback_subscription_is_not_sized_by_a_qos_tier() {
    let _lock = HONEZ_SERIAL.lock().await;
    let mut instance =
        HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .unwrap();
    instance.messenger().start_session().await.unwrap();
    let client = action_sender();

    let subscription = instance
        .messenger()
        .subscribe_action_feedback(&client, "goal_bounded", feedback_buffer())
        .await
        .unwrap();
    assert_eq!(subscription.rx.capacity(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn action_goal_feedback_result() {
    let _lock = HONEZ_SERIAL.lock().await;
    let mut instance =
        HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .unwrap();
    instance.messenger().start_session().await.unwrap();

    let server = action_receiver();
    let client = action_sender();
    let goal_id = "goal_xyz";

    let goal_queryable = instance
        .messenger()
        .listen_service(&server.goal_service())
        .await
        .unwrap();
    let result_queryable = instance
        .messenger()
        .listen_service(&server.result_service())
        .await
        .unwrap();

    // Client subscribes to feedback BEFORE sending the goal: otherwise early
    // feedback can be lost in tight in-process tests.
    let feedback_sub = instance
        .messenger()
        .subscribe_action_feedback(&client, goal_id, feedback_buffer())
        .await
        .unwrap();

    // Client sends the goal; the reply stream stays alive until we've
    // received the goal response.
    let goal_payload = Payload::from_bytes(Bytes::from_static(b"goal_data"));
    let mut goal_replies = instance
        .messenger()
        .call_service(
            &client.goal_service(),
            goal_payload,
            ServiceQueryKind::UserRequest,
            Some(RECV_TIMEOUT),
        )
        .await
        .unwrap();

    // Server: receive goal request, respond.
    let goal_request = next_request(&goal_queryable, "the goal request").await;
    assert_eq!(goal_request.link_id, pmi::DEFAULT_LINK_ID);
    goal_request
        .token
        .respond_response(Payload::from_bytes(Bytes::from_static(b"goal_accepted")))
        .await
        .unwrap();

    // Client receives goal response.
    let goal_response = recv_reply(&mut goal_replies, "goal_replies").await;
    assert_eq!(
        goal_response.payload(),
        &Bytes::from_static(b"goal_accepted")
    );

    // Server publishes feedback for the goal.
    let feedback_pub = instance
        .messenger()
        .declare_action_feedback_publisher(
            &server,
            pmi::DEFAULT_LINK_ID,
            goal_id,
            PublisherQoS::Important,
        )
        .unwrap();
    feedback_pub
        .publish(Bytes::from_static(b"progress=0.5"))
        .await
        .unwrap();

    // Client receives feedback.
    let feedback = next_message(&feedback_sub, "feedback_sub").await;
    assert_eq!(feedback.payload(), &Bytes::from_static(b"progress=0.5"));

    // Client polls result service.
    let result_payload = Payload::from_bytes(Bytes::from_static(b"result_query"));
    let mut result_replies = instance
        .messenger()
        .call_service(
            &client.result_service(),
            result_payload,
            ServiceQueryKind::UserRequest,
            Some(RECV_TIMEOUT),
        )
        .await
        .unwrap();
    let result_request = next_request(&result_queryable, "the result request").await;
    result_request
        .token
        .respond_response(Payload::from_bytes(Bytes::from_static(b"result=done")))
        .await
        .unwrap();
    let result_response = recv_reply(&mut result_replies, "result_replies").await;
    assert_eq!(
        result_response.payload(),
        &Bytes::from_static(b"result=done")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn action_cancel_roundtrip() {
    let _lock = HONEZ_SERIAL.lock().await;
    let mut instance =
        HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .unwrap();
    instance.messenger().start_session().await.unwrap();

    let server = action_receiver();
    let client = action_sender();

    let cancel_queryable = instance
        .messenger()
        .listen_service(&server.cancel_service())
        .await
        .unwrap();

    let cancel_payload = Payload::from_bytes(Bytes::from_static(b"cancel_goal_xyz"));
    let mut cancel_replies = instance
        .messenger()
        .call_service(
            &client.cancel_service(),
            cancel_payload,
            ServiceQueryKind::UserRequest,
            Some(RECV_TIMEOUT),
        )
        .await
        .unwrap();

    let cancel_request = next_request(&cancel_queryable, "the cancel request").await;
    cancel_request
        .token
        .respond_response(Payload::from_bytes(Bytes::from_static(b"cancel_accepted")))
        .await
        .unwrap();

    let response = recv_reply(&mut cancel_replies, "cancel_replies").await;
    assert_eq!(response.payload(), &Bytes::from_static(b"cancel_accepted"));
}
