//! What a node serves at the endpoints of the contracts that it implements.
//! Each of these ends when its endpoint is withdrawn.

use super::NodeRunner;
use crate::error::Result;
use crate::messaging::{
    ConcurrentAction, SenderTarget, ServedTarget, ServiceEndpoint, ServiceMessenger,
    TopicMessenger, TopicPublisher,
};
use crate::write_access::DeviceEndpoint;
use config::node::{QoSProfile, TopicRetention};

/// Declares the publisher of one topic that the node emits at `endpoint`. A
/// publish after the endpoint was withdrawn fails with
/// [`Error::EndpointWithdrawn`](crate::Error::EndpointWithdrawn).
pub async fn declare_endpoint_publisher(
    node_runner: &NodeRunner,
    endpoint: &DeviceEndpoint,
    topic: &str,
    qos: QoSProfile,
    retention: TopicRetention,
) -> Result<TopicPublisher> {
    TopicMessenger::declare_endpoint_publisher(
        node_runner.messenger(),
        &node_runner.producer(),
        contract_of(endpoint)?,
        endpoint.name(),
        topic,
        qos,
        retention,
        endpoint.lifetime(),
    )
    .await
}

/// Serves one service of the contract at `endpoint`. Its stream of requests
/// ends when the endpoint is withdrawn.
pub async fn listen_at_endpoint(
    node_runner: &NodeRunner,
    endpoint: &DeviceEndpoint,
    service: &str,
) -> Result<ServiceEndpoint> {
    let mut served = ServiceMessenger::listen(
        node_runner.messenger(),
        node_runner.processor().bound_core_node(),
        node_runner.processor().bound_instance_id(),
        target_of(endpoint)?,
        service,
    )
    .await?;
    if let Some(lifetime) = endpoint.lifetime() {
        served.end_with(lifetime.clone());
    }
    Ok(served)
}

/// Serves one action of the contract at `endpoint`. When the endpoint is
/// withdrawn, no goal comes any more and each goal that did not end gets its
/// cancel signal.
pub async fn expose_at_endpoint(
    node_runner: &NodeRunner,
    endpoint: &DeviceEndpoint,
    action: &str,
    has_feedback: bool,
) -> Result<ConcurrentAction> {
    let mut served = ConcurrentAction::expose(
        node_runner.messenger(),
        node_runner.processor().bound_core_node(),
        node_runner.processor().bound_instance_id(),
        target_of(endpoint)?,
        action,
        has_feedback,
    )
    .await?;
    if let Some(lifetime) = endpoint.lifetime() {
        served.end_with(lifetime.clone());
    }
    Ok(served)
}

fn contract_of(endpoint: &DeviceEndpoint) -> Result<SenderTarget> {
    let contract = endpoint.contract();
    Ok(SenderTarget::contract(&contract.name, &contract.tag)?)
}

fn target_of(endpoint: &DeviceEndpoint) -> Result<ServedTarget> {
    Ok(contract_of(endpoint)?.at(endpoint.name().clone()))
}
