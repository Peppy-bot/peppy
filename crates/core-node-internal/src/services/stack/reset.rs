use crate::Result;
use crate::services::node::{RelationshipCoordinators, teardown_all_instances};
use crate::services::raw_calls::RawCallGate;
use crate::services::response::into_service_answer;
use core_node_api::ServiceId;
use core_node_api::encoding::{StackResetRequest, StackResetResponse};
use core_node_api::names;
use node_stack::NodeStack;
use peppylib::messaging::SenderTarget;
use peppylib::messaging::ServiceAnswer;
use peppylib::messaging::ServiceRequestContext;
use peppylib::types::Payload;
use peppylib::{MessengerHandle, ServiceMessenger};
use std::sync::Arc;
use tokio::task::JoinHandle;
use tracing::debug;

/// Empties this daemon's stack slice: stops every running instance, drops them,
/// and clears every cross-instance registry.
///
/// Shared by the three paths that replace a slice (`stack reset`, the launch's
/// own teardown, and a federated `participant_slice_begin`) because they must
/// agree exactly. `node_stack.reset()` drops the pairing registry, but the
/// observation registry and the links of the writers are separate authorities:
/// a path that forgot them would let a re-run of the same instance ids inherit
/// the previous stack's observer records and writers.
///
/// Deliberately says nothing about launch ownership. Emptying a slice and
/// deciding which launch the next one belongs to are different questions, and
/// the three callers answer the second one differently.
pub(crate) async fn clear_stack_slice(
    messenger: &MessengerHandle,
    core_node_name: &str,
    instance_id: &str,
    node_stack: &Arc<NodeStack>,
    relationships: &RelationshipCoordinators,
) {
    // Stop the running instances (cooperative shutdown, then force-kill the
    // process group of any straggler) before dropping them from the stack, so a
    // reset never orphans the previous stack's processes. The mass teardown
    // mark_stopping's every instance, so their exit watchers bail before the
    // per-instance teardown seam runs; clearing below is the seam for the
    // whole-stack case.
    teardown_all_instances(messenger, core_node_name, instance_id, node_stack).await;
    node_stack.reset();
    relationships.clear().await;
}

/// Reset drains admitted work, then tears down every instance in one batch.
pub fn stack_reset_timeout(shutdown_grace_secs: u64) -> std::time::Duration {
    let grace = std::time::Duration::from_secs(shutdown_grace_secs);
    crate::services::node::gate::reset_drain_budget(grace)
        + crate::services::node::teardown_timeout(grace)
}

#[expect(
    clippy::too_many_arguments,
    reason = "a listener takes the identity of the daemon and the handles that the listeners share"
)]
pub(crate) async fn listen_for_stack_reset(
    messenger: &MessengerHandle,
    core_node_node: &str,
    instance_id: &str,
    node_name: &str,
    node_stack: Arc<NodeStack>,
    relationships: RelationshipCoordinators,
    ownership: Arc<crate::services::federation::SliceOwnership>,
    raw_calls: RawCallGate,
) -> Result<JoinHandle<Result<()>>> {
    let mut endpoint = ServiceMessenger::listen(
        messenger,
        core_node_node,
        instance_id,
        SenderTarget::node(node_name, names::CORE_NODE_TAG)?,
        ServiceId::StackReset.name(),
    )
    .await?;

    // Owned copies moved into the spawned task so the reset handler can stop the
    // running instances before clearing them. The reset request itself carries
    // no routing identity, so the daemon's own (messenger, core node, instance)
    // are what the teardown sends cooperative shutdowns from.
    let messenger = messenger.clone();
    let core_node_node = core_node_node.to_owned();
    let instance_id = instance_id.to_owned();

    let handle = tokio::spawn(async move {
        endpoint
            .handle_requests(raw_calls.guard(ServiceId::StackReset.name(), |context| {
                handle_stack_reset_request(
                    context,
                    messenger.clone(),
                    core_node_node.clone(),
                    instance_id.clone(),
                    Arc::clone(&node_stack),
                    relationships.clone(),
                    Arc::clone(&ownership),
                )
            }))
            .await
            .map_err(Into::into)
    });

    Ok(handle)
}

async fn handle_stack_reset_request(
    context: ServiceRequestContext,
    messenger: MessengerHandle,
    core_node_node: String,
    instance_id: String,
    node_stack: Arc<NodeStack>,
    relationships: RelationshipCoordinators,
    ownership: Arc<crate::services::federation::SliceOwnership>,
) -> ServiceAnswer {
    into_service_answer(
        handle_stack_reset_request_inner(
            &context,
            &messenger,
            &core_node_node,
            &instance_id,
            node_stack,
            &relationships,
            &ownership,
        )
        .await,
    )
}

async fn handle_stack_reset_request_inner(
    context: &ServiceRequestContext,
    messenger: &MessengerHandle,
    core_node_node: &str,
    instance_id: &str,
    node_stack: Arc<NodeStack>,
    relationships: &RelationshipCoordinators,
    ownership: &crate::services::federation::SliceOwnership,
) -> Result<Payload> {
    let sender_instance_id = context.message().instance_id();
    let payload = context.message().payload_bytes();

    let _request = StackResetRequest::decode(payload.as_ref())?;

    debug!("Received `stack_reset` request from {sender_instance_id}");
    let _mutation = ownership.stack.begin_reset().await;
    clear_stack_slice(
        messenger,
        core_node_node,
        instance_id,
        &node_stack,
        relationships,
    )
    .await;
    // An emptied stack belongs to no launch, and holds no lease. Clearing
    // this also releases any reservation held over this machine, so a reset
    // is a complete escape hatch rather than one that leaves the daemon
    // refusing future launches.
    crate::services::stack::state::drop_active_launch(ownership, "the stack was reset");
    ownership.clear();
    StackResetResponse::new().encode().map_err(Into::into)
}
