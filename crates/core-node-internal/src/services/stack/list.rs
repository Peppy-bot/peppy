use crate::Result;
use crate::services::current_host_name;
use crate::services::node::ContractLinkCoordinator;
use crate::services::response::into_service_answer;
use core_node_api::ServiceId;
use core_node_api::encoding::{StackListRequest, StackListResponse};
use core_node_api::names;
use futures::future::join_all;
use node_stack::NodeStack;
use peppylib::messaging::SenderTarget;
use peppylib::messaging::ServiceAnswer;
use peppylib::messaging::ServiceRequestContext;
use peppylib::types::Payload;
use peppylib::{MessengerHandle, ServiceMessenger};
use std::sync::Arc;
use tokio::task::JoinHandle;
use tracing::debug;

pub(crate) async fn listen_for_stack_list(
    messenger: &MessengerHandle,
    core_node_node: &str,
    instance_id: &str,
    node_name: &str,
    node_stack: Arc<NodeStack>,
    contract_links: Arc<ContractLinkCoordinator>,
    ownership: Arc<crate::services::federation::SliceOwnership>,
) -> Result<JoinHandle<Result<()>>> {
    let mut endpoint = ServiceMessenger::listen(
        messenger,
        core_node_node,
        instance_id,
        SenderTarget::node(node_name, names::CORE_NODE_TAG)?,
        ServiceId::StackList.name(),
    )
    .await?;

    // The response self-reports the presence identity this endpoint listens
    // as, so aggregating callers can attribute each stack to a live daemon
    // generation without joining on request targeting.
    let core_node = core_node_node.to_string();
    let instance_id = instance_id.to_string();
    let handle = tokio::spawn(async move {
        endpoint
            .handle_requests(|context| {
                handle_stack_list_request(
                    context,
                    Arc::clone(&node_stack),
                    Arc::clone(&contract_links),
                    core_node.clone(),
                    instance_id.clone(),
                    Arc::clone(&ownership),
                )
            })
            .await
            .map_err(Into::into)
    });

    Ok(handle)
}

async fn handle_stack_list_request(
    context: ServiceRequestContext,
    node_stack: Arc<NodeStack>,
    contract_links: Arc<ContractLinkCoordinator>,
    core_node: String,
    instance_id: String,
    ownership: Arc<crate::services::federation::SliceOwnership>,
) -> ServiceAnswer {
    let answer = handle_stack_list_request_inner(
        &context,
        &node_stack,
        &contract_links,
        core_node,
        instance_id,
        &ownership,
    );
    into_service_answer(answer.await)
}

async fn handle_stack_list_request_inner(
    context: &ServiceRequestContext,
    node_stack: &Arc<NodeStack>,
    contract_links: &ContractLinkCoordinator,
    core_node: String,
    instance_id: String,
    ownership: &crate::services::federation::SliceOwnership,
) -> Result<Payload> {
    let sender_instance_id = context.message().instance_id();
    let payload = context.message().payload_bytes();

    let _request = StackListRequest::decode(payload.as_ref())?;

    debug!("Received `stack_list` request from {sender_instance_id}");

    // `to_serialized_graph` carries each instance's last health-monitor result,
    // so `stack list` reports health without a separate `node_health` round-trip.
    let mut serialized_graph = node_stack.to_serialized_graph();
    let instances = serialized_graph
        .nodes
        .iter_mut()
        .flat_map(|node| &mut node.instances);
    join_all(instances.map(async |instance| {
        instance.unready_links = contract_links.unready_links(&instance.instance_id).await;
    }))
    .await;
    let graph_json = serde_json::to_string(&serialized_graph).unwrap_or_else(|_| "{}".to_string());
    // The slice names the launch it belongs to. That is what makes it
    // self-describing, and therefore what lets a coordinator rediscover its
    // participants with this very fan-out instead of remembering them in RAM.
    // The reservation names the launch holding this machine RIGHT NOW, which
    // is what makes a held machine visible to `stack list` and discoverable
    // by `stack reset --federated` even when its launch never populated a
    // slice.
    let mut response =
        StackListResponse::new(graph_json, core_node, instance_id, current_host_name());
    response.shutdown_grace_secs = node_stack.shutdown_grace().as_secs();
    if let Some(active) = ownership.active.lock().as_ref() {
        response.copies = active.copies();
        response.launch_copies = active.launch_copies();
    }
    if let Some(launch) = ownership.slice() {
        response = response.with_launch(launch);
    }
    if let Some((launch_id, coordinator_core_node)) = ownership.held_reservation() {
        response = response.with_reservation(core_node_api::encoding::LaunchIdentity::new(
            launch_id,
            coordinator_core_node,
        ));
    }
    if let Some(change) = ownership.stack.copy_change() {
        response = response.with_copy_change(change);
    }
    response.encode().map_err(Into::into)
}
