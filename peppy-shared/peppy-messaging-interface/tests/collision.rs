//! End-to-end collision safety tests for the wire format. Validates that a
//! publisher emitting as `SenderTarget::Node(name, tag)` is never matched by a
//! subscriber pinned on `SenderTarget::Contract(name, tag)` (or vice-versa),
//! even when both share the same name and tag. The `contract` / `node`
//! discriminator embedded in the wire format is the protocol-level guarantee
//! that makes the two identifier namespaces disjoint.
//!
//! Mirrors the unit-level checks in `wire/honez_format/tests.rs` but exercises
//! the full transport stack (honezd routing + adapter) instead of just the
//! keyexpr string. Gated on `build_honez` because each test spawns a honezd
//! process; serialized via [`common::HONEZ_SERIAL`] to avoid handshake
//! flakiness.
//!
//! Each test runs every end on the router's session. The session calls its
//! own subscribers and queryables inside the put or the query, in the order of
//! the calls, so a test needs no discovery wait, and proves that a message did
//! not come with a sentinel: a message that the same session sends after it
//! to the same end. An end that reads its sentinel next received nothing in
//! between.

#![cfg(feature = "build_honez")]

mod common;
use common::{HONEZ_SERIAL, RECV_TIMEOUT, next_message, next_request, test_node_target};

use bytes::Bytes;
use config::node::TopicRetention;
use pmi::{
    HonezAdapter, HonezdInstance, MessengerBackend, Payload, PublisherQoS, SenderTarget,
    ServiceKind, ServiceQueryKind, ServiceQueryable, ServiceWireReceiver, ServiceWireSender,
    SubscriberQoS, Subscription, TopicBuffer, TopicWireReceiver, TopicWireSender,
};

/// Asserts the subscriber reads exactly `expected`, in order: a payload that
/// another sender's publish leaked in between takes the place of one of them.
async fn expect_payloads(sub: &Subscription, expected: &[&Bytes], label: &str) {
    for expected in expected {
        let msg = next_message(sub, label).await;
        assert_eq!(
            msg.payload(),
            *expected,
            "{label}: subscriber received the wrong payload (collision)"
        );
    }
}

/// Publishes `payload` from `sender` on the router's session.
async fn publish(instance: &mut HonezdInstance, sender: &TopicWireSender, payload: &Bytes) {
    instance
        .messenger()
        .publish_topic(
            sender,
            Payload::from_bytes(payload.clone()),
            PublisherQoS::Standard,
            true,
        )
        .await
        .unwrap();
}

/// Two publishers (one Node, one Contract) emit on the same topic with the
/// same name+tag. Two subscribers pin on each form. Each subscriber must
/// receive ONLY its matching publisher's payload.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn topic_node_vs_contract_no_collision() {
    let _lock = HONEZ_SERIAL.lock().await;
    let mut instance =
        HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .expect("Failed to start honezd");
    instance.messenger().start_session().await.unwrap();

    let node_sender = TopicWireSender::new(
        "core_pub",
        "pub_inst_node",
        test_node_target("widget"),
        None,
        "frames",
    )
    .unwrap();
    let contract_sender = TopicWireSender::new(
        "core_pub",
        "pub_inst_contract",
        SenderTarget::contract("widget", "v1").expect("valid contract target"),
        Some("widget"),
        "frames",
    )
    .unwrap();

    let node_receiver = TopicWireReceiver::new(
        "core_sub",
        "sub_inst_node",
        Some("core_pub"),
        None,
        Some(test_node_target("widget")),
        None,
        "frames",
    )
    .unwrap();
    let contract_receiver = TopicWireReceiver::new(
        "core_sub",
        "sub_inst_contract",
        Some("core_pub"),
        None,
        Some(SenderTarget::contract("widget", "v1").expect("valid contract target")),
        None,
        "frames",
    )
    .unwrap();

    let node_sub = instance
        .messenger()
        .subscribe_topic(
            &node_receiver,
            SubscriberQoS::Standard,
            TopicRetention::LiveOnly,
            TopicBuffer::Backpressure,
        )
        .await
        .unwrap();
    let contract_sub = instance
        .messenger()
        .subscribe_topic(
            &contract_receiver,
            SubscriberQoS::Standard,
            TopicRetention::LiveOnly,
            TopicBuffer::Backpressure,
        )
        .await
        .unwrap();

    let node_payload = Bytes::from_static(b"from_node_emission");
    let contract_payload = Bytes::from_static(b"from_contract_emission");
    let node_sentinel = Bytes::from_static(b"node_sentinel");
    let contract_sentinel = Bytes::from_static(b"contract_sentinel");

    // Each sentinel follows both payloads, so each subscriber reads any
    // payload of the other form before its sentinel.
    publish(&mut instance, &node_sender, &node_payload).await;
    publish(&mut instance, &contract_sender, &contract_payload).await;
    publish(&mut instance, &node_sender, &node_sentinel).await;
    publish(&mut instance, &contract_sender, &contract_sentinel).await;

    expect_payloads(
        &node_sub,
        &[&node_payload, &node_sentinel],
        "node-pinned subscriber",
    )
    .await;
    expect_payloads(
        &contract_sub,
        &[&contract_payload, &contract_sentinel],
        "contract-pinned subscriber",
    )
    .await;
}

/// An untargeted subscriber (`from_target: None`) matches BOTH a node-shaped
/// and an contract-shaped publisher with the same name+tag. This locks in
/// the wildcard semantic for the discriminator segment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn topic_untargeted_subscriber_matches_both_node_and_contract() {
    let _lock = HONEZ_SERIAL.lock().await;
    let mut instance =
        HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .expect("Failed to start honezd");
    instance.messenger().start_session().await.unwrap();

    let node_sender = TopicWireSender::new(
        "core_pub",
        "pub_inst_node",
        test_node_target("widget"),
        None,
        "frames",
    )
    .unwrap();
    let contract_sender = TopicWireSender::new(
        "core_pub",
        "pub_inst_contract",
        SenderTarget::contract("widget", "v1").unwrap(),
        Some("widget"),
        "frames",
    )
    .unwrap();

    let receiver = TopicWireReceiver::new(
        "core_sub",
        "sub_inst",
        Some("core_pub"),
        None,
        None,
        None,
        "frames",
    )
    .unwrap();

    let sub = instance
        .messenger()
        .subscribe_topic(
            &receiver,
            SubscriberQoS::Standard,
            TopicRetention::LiveOnly,
            TopicBuffer::Backpressure,
        )
        .await
        .unwrap();

    let node_payload = Bytes::from_static(b"untargeted_sees_node");
    let contract_payload = Bytes::from_static(b"untargeted_sees_contract");

    publish(&mut instance, &node_sender, &node_payload).await;
    publish(&mut instance, &contract_sender, &contract_payload).await;

    expect_payloads(
        &sub,
        &[&node_payload, &contract_payload],
        "both publishers on the untargeted subscriber",
    )
    .await;
}

/// Two service servers bind to the same name+tag, one as Node, one as
/// Contract. A caller targeting Node must reach only the node server, and a
/// caller targeting Contract must reach only the contract server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_node_vs_contract_no_collision() {
    let _lock = HONEZ_SERIAL.lock().await;
    let mut instance =
        HonezAdapter::start_router_ephemeral("127.0.0.1", None, pmi::DropWait::Deployed)
            .await
            .expect("Failed to start honezd");
    instance.messenger().start_session().await.unwrap();

    let node_server_receiver = ServiceWireReceiver::new(
        "server_core",
        "server_inst_node",
        test_node_target("widget"),
        "ping",
        ServiceKind::Service,
    )
    .unwrap();
    let contract_server_receiver = ServiceWireReceiver::new(
        "server_core",
        "server_inst_contract",
        SenderTarget::contract("widget", "v1")
            .unwrap()
            .at("widget".parse().expect("a valid endpoint")),
        "ping",
        ServiceKind::Service,
    )
    .unwrap();

    let node_server_queryable = instance
        .messenger()
        .listen_service(&node_server_receiver)
        .await
        .unwrap();
    let contract_server_queryable = instance
        .messenger()
        .listen_service(&contract_server_receiver)
        .await
        .unwrap();

    // Full-wildcard targets: the SenderTarget kind (node vs contract) must
    // be the only thing routing each call to its matching server, which is
    // exactly the collision this test guards against.
    let node_caller_sender = ServiceWireSender::new(
        "caller_core",
        "caller_inst",
        None,
        test_node_target("widget"),
        "ping",
        ServiceKind::Service,
    )
    .unwrap();
    let contract_caller_sender = ServiceWireSender::new(
        "caller_core",
        "caller_inst",
        None,
        SenderTarget::contract("widget", "v1").unwrap(),
        "ping",
        ServiceKind::Service,
    )
    .unwrap();

    // One call through each target, then a sentinel call through each, so
    // each server receives any call of the other form before its sentinel.
    // The reply streams are held to the end of the test so that no query is
    // cancelled before its server observes it.
    let node_request_payload = Bytes::from_static(b"to_node_server");
    let contract_request_payload = Bytes::from_static(b"to_contract_server");
    let node_sentinel = Bytes::from_static(b"node_sentinel");
    let contract_sentinel = Bytes::from_static(b"contract_sentinel");
    let mut replies = Vec::new();
    for (sender, payload) in [
        (&node_caller_sender, &node_request_payload),
        (&contract_caller_sender, &contract_request_payload),
        (&node_caller_sender, &node_sentinel),
        (&contract_caller_sender, &contract_sentinel),
    ] {
        replies.push(
            instance
                .messenger()
                .call_service(
                    sender,
                    Payload::from_bytes(payload.clone()),
                    ServiceQueryKind::UserRequest,
                    Some(RECV_TIMEOUT),
                )
                .await
                .unwrap(),
        );
    }

    // The node server must receive ONLY the node-shaped queries.
    expect_requests(
        &node_server_queryable,
        &[&node_request_payload, &node_sentinel],
        "node server",
    )
    .await;
    // The contract server must receive ONLY the contract-shaped queries.
    expect_requests(
        &contract_server_queryable,
        &[&contract_request_payload, &contract_sentinel],
        "contract server",
    )
    .await;
}

/// Asserts the queryable receives exactly `expected`, in order: a call of
/// the opposite target that leaked in between takes the place of one of them.
async fn expect_requests(queryable: &ServiceQueryable, expected: &[&Bytes], label: &str) {
    for expected in expected {
        let request = next_request(queryable, label).await;
        assert_eq!(
            request.payload.to_bytes(),
            **expected,
            "{label} received the wrong payload (collision)"
        );
    }
}
