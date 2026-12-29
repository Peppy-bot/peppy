#![allow(dead_code, reason = "each test binary uses a part of this module")]

use config::node::{QoSProfile, TopicRetention};
use peppylib::messaging::{
    MessengerHandle, ProducerRef, SenderTarget, ServiceMessenger, ServiceTarget, TopicMessenger,
};
use peppylib::types::Payload;
use peppylib::{Message, PeppyResult};
use pmi::{Messenger, MessengerAdapter, MessengerBackend, MockAdapter};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// Deterministically wait until `publisher`'s session sees a subscriber for the
/// topic it is about to publish on. Peer-mode discovery is not instantaneous,
/// so a publish sent before routing completes can be dropped. The arguments
/// mirror the subsequent publish. Panics if no subscriber routes within 2s.
pub(crate) async fn wait_for_topic_subscriber(
    publisher: &MessengerHandle,
    core_node: &str,
    instance_id: &str,
    target: SenderTarget,
    topic_name: &str,
) {
    let matched = TopicMessenger::wait_for_subscriber(
        publisher,
        core_node,
        instance_id,
        target,
        topic_name,
        Duration::from_secs(2),
    )
    .await
    .expect("wait_for_subscriber should not error");
    assert!(
        matched,
        "no subscriber for topic `{topic_name}` routed within 2s"
    );
}

/// Inverse of [`wait_for_topic_subscriber`]: waits until `publisher`'s session
/// no longer sees a subscriber for the topic, the sync point for a consumer
/// dropping its wire subscription. Panics if one still routes after 2s.
pub(crate) async fn wait_for_topic_subscriber_gone(
    publisher: &MessengerHandle,
    core_node: &str,
    instance_id: &str,
    target: SenderTarget,
    topic_name: &str,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while TopicMessenger::wait_for_subscriber(
        publisher,
        core_node,
        instance_id,
        target.clone(),
        topic_name,
        Duration::from_millis(25),
    )
    .await
    .expect("wait_for_subscriber should not error")
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the subscriber for topic `{topic_name}` from `{instance_id}` did not go within 2s"
        );
    }
}

pub(crate) const CALLER_INSTANCE_ID: &str = "caller_instance";

pub(crate) const TEST_CORE_NODE_NAME: &str = "test_core_node";
pub(crate) const TEST_NODE_NAME: &str = "test_node";
pub(crate) const TEST_INSTANCE_ID: &str = "test_instance";
pub(crate) const TEST_NODE_TAG: &str = "v1";

/// Builds a node-shaped [`SenderTarget`] with the standard test tag. Panics on
/// invalid names: tests use known-good values only.
pub(crate) fn test_node_target(name: &str) -> SenderTarget {
    SenderTarget::node(name, TEST_NODE_TAG).expect("test node target")
}

/// Declares a publisher and publishes a single payload. The publisher is the
/// only topic-publish path, so a test that publishes once just declares then
/// publishes; the arguments mirror the publisher declaration, then the payload.
pub(crate) async fn publish_once(
    messenger: &MessengerHandle,
    core_node: &str,
    instance_id: &str,
    target: SenderTarget,
    topic_name: &str,
    qos: QoSProfile,
    payload: Payload,
) -> Result<(), peppylib::PeppyError> {
    let publisher = TopicMessenger::declare_publisher(
        messenger,
        core_node,
        instance_id,
        target,
        None,
        topic_name,
        qos,
        TopicRetention::LiveOnly,
    )
    .await?;
    publisher.publish(payload).await
}

/// Client for sending requests to a test node.
pub(crate) struct CoreNodeClient {
    pub caller_handle: MessengerHandle,
    pub core_node_name: String,
    pub instance_id: String,
}

impl CoreNodeClient {
    /// The test node's instance, as the producer a pinned call addresses.
    pub(crate) fn producer(&self) -> ProducerRef {
        ProducerRef::new(self.core_node_name.as_str(), self.instance_id.as_str())
    }

    /// Calls `service` of the test node as `CALLER_INSTANCE_ID`, addressed
    /// through `target`, with a 2 s budget.
    pub(crate) async fn poll_test_node(
        &self,
        service: &str,
        target: ServiceTarget<'_>,
        request: Payload,
    ) -> PeppyResult<Message> {
        ServiceMessenger::poll(
            &self.caller_handle,
            &self.core_node_name,
            CALLER_INSTANCE_ID,
            test_node_target(TEST_NODE_NAME),
            service,
            target,
            request,
            Duration::from_secs(2),
        )
        .await
    }
}

/// Creates a shared mock messenger and returns a client with a `MessengerHandle`.
pub(crate) async fn get_client_server() -> (CoreNodeClient, Arc<Mutex<Messenger>>) {
    let shared_messenger = create_mock_messenger().await;

    let caller_handle = MessengerHandle::from_shared(Arc::clone(&shared_messenger));

    let client = CoreNodeClient {
        caller_handle,
        core_node_name: TEST_CORE_NODE_NAME.to_string(),
        instance_id: TEST_INSTANCE_ID.to_string(),
    };

    (client, shared_messenger)
}

async fn create_mock_messenger() -> Arc<Mutex<Messenger>> {
    let adapter = MockAdapter::default();
    let mut messenger = Messenger::new(MessengerAdapter::Mock(adapter));
    messenger
        .start_session()
        .await
        .expect("failed to start mock session");
    Arc::new(Mutex::new(messenger))
}
