mod common;

use common::{
    TEST_CORE_NODE_NAME, TEST_INSTANCE_ID, TEST_NODE_NAME, get_client_server, test_node_target,
};
use config::node::{QoSProfile, TopicRetention};
use core_node_api::ServiceId;
use core_node_api::encoding::{NodeTopicStatsRequest, NodeTopicStatsResponse};
use peppylib::messaging::{
    MessengerHandle, ServiceTarget, Subscription, TopicBuffer, TopicMessenger, TopicPublisher,
};
use peppylib::services::topic_stats::listen_for_node_topic_stats;
use peppylib::types::Payload;
use std::sync::Arc;

const TOPIC: &str = "joint_state";
/// The key expression the test node publishes [`TOPIC`] on.
const PUBLISH_KEY: &str = "*/test_core_node/*/test_instance/topic/node/test_node/v1/_/joint_state";

async fn declare_publisher(node: &MessengerHandle) -> TopicPublisher {
    TopicMessenger::declare_publisher(
        node,
        TEST_CORE_NODE_NAME,
        TEST_INSTANCE_ID,
        test_node_target(TEST_NODE_NAME),
        None,
        TOPIC,
        QoSProfile::Standard,
        TopicRetention::LiveOnly,
    )
    .await
    .expect("declare the publisher")
}

/// A subscription of the test node to its own topic.
async fn subscribe(node: &MessengerHandle) -> Subscription {
    TopicMessenger::subscribe(
        node,
        TEST_CORE_NODE_NAME,
        TEST_INSTANCE_ID,
        test_node_target(TEST_NODE_NAME),
        TOPIC,
        &peppylib::messaging::ProducerRef::new(TEST_CORE_NODE_NAME, TEST_INSTANCE_ID),
        QoSProfile::Standard,
        TopicRetention::LiveOnly,
        TopicBuffer::KeepLatest,
    )
    .await
    .expect("subscribe")
}

async fn publish(publisher: &TopicPublisher, count: usize) {
    for index in 0..count {
        publisher
            .publish(Payload::from(bytes::Bytes::from(index.to_string())))
            .await
            .expect("publish");
    }
}

async fn poll_topic_stats(
    client: &common::CoreNodeClient,
    delivery_samples: bool,
) -> NodeTopicStatsResponse {
    let request = NodeTopicStatsRequest { delivery_samples }
        .encode()
        .expect("encode the request");
    let response = client
        .poll_test_node(
            ServiceId::NodeTopicStats.name(),
            ServiceTarget::Producer(&client.producer()),
            request,
        )
        .await
        .expect("the node should answer");
    NodeTopicStatsResponse::decode(&response.payload()).expect("the answer should decode")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_answers_with_what_it_measured_of_its_topics() {
    let (client, shared_messenger) = get_client_server().await;
    let node = MessengerHandle::from_shared(Arc::clone(&shared_messenger));
    let _service = listen_for_node_topic_stats(
        &node,
        TEST_CORE_NODE_NAME,
        TEST_INSTANCE_ID,
        test_node_target(TEST_NODE_NAME),
    )
    .await
    .expect("failed to start the topic stats service");

    let publisher = declare_publisher(&node).await;
    let _subscription = subscribe(&node).await;
    publish(&publisher, 3).await;

    let with_samples = poll_topic_stats(&client, true).await;
    assert_eq!(with_samples.publishers.len(), 1);
    assert_eq!(with_samples.publishers[0].keyexpr, PUBLISH_KEY);
    assert_eq!(with_samples.publishers[0].published, 3);
    assert_eq!(with_samples.subscriptions.len(), 1);
    let subscription = &with_samples.subscriptions[0];
    assert_eq!(subscription.queue_dropped, 0);
    assert_eq!(subscription.sources.len(), 1);
    let source = &subscription.sources[0];
    assert_eq!(source.keyexpr, PUBLISH_KEY);
    assert_eq!(source.stream_id, with_samples.publishers[0].stream_id);
    assert_eq!((source.received, source.transport_lost), (3, 0));
    assert_eq!(source.delivery_ns.len(), 3, "one delivery time a message");

    publish(&publisher, 2).await;
    let without_samples = poll_topic_stats(&client, false).await;
    assert_eq!(without_samples.publishers[0].published, 5);
    let source = &without_samples.subscriptions[0].sources[0];
    assert_eq!((source.received, source.transport_lost), (5, 0));
    assert_eq!(source.delivery_ns, Vec::<i64>::new());
    assert!(
        without_samples.taken_at_ns >= with_samples.taken_at_ns,
        "the time of an answer never goes back"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_with_no_topic_answers_with_an_empty_snapshot() {
    let (client, shared_messenger) = get_client_server().await;
    let node = MessengerHandle::from_shared(Arc::clone(&shared_messenger));
    let _service = listen_for_node_topic_stats(
        &node,
        TEST_CORE_NODE_NAME,
        TEST_INSTANCE_ID,
        test_node_target(TEST_NODE_NAME),
    )
    .await
    .expect("failed to start the topic stats service");

    let answer = poll_topic_stats(&client, true).await;
    assert_eq!(answer.publishers, Vec::new());
    assert_eq!(answer.subscriptions, Vec::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_that_does_not_decode_is_refused() {
    let (client, shared_messenger) = get_client_server().await;
    let node = MessengerHandle::from_shared(Arc::clone(&shared_messenger));
    let _service = listen_for_node_topic_stats(
        &node,
        TEST_CORE_NODE_NAME,
        TEST_INSTANCE_ID,
        test_node_target(TEST_NODE_NAME),
    )
    .await
    .expect("failed to start the topic stats service");

    let refusal = client
        .poll_test_node(
            ServiceId::NodeTopicStats.name(),
            ServiceTarget::Producer(&client.producer()),
            Payload::from(bytes::Bytes::from_static(b"not capnp")),
        )
        .await
        .expect_err("a request that is no request is refused");
    assert!(
        refusal
            .to_string()
            .contains("invalid node_topic_stats request"),
        "{refusal}"
    );
}
