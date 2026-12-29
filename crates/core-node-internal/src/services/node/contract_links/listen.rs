//! The contract link services of the daemon. Each request is answered on a task
//! of its own: one that waits for a device or for another daemon holds up no
//! other endpoint.

use super::{ContractLink, ContractLinkCoordinator};
use crate::Result;
use crate::services::raw_calls::{RawCallGate, verified};
use crate::services::response::failure;
use config::failure_kind::PeppyFailureKind;
use config::write_access::{ConsumerRef, ContractEndpoint, WriterRef};
use core_node_api::encoding::{
    ConsumerLinkedRequest, ConsumerLinkedResponse, ContractLinkRequest, ContractUnlinkRequest,
    EndpointOfferRequest, EndpointStateRequest, EndpointStateResponse, EndpointWithdrawRequest,
    FreedWriter, LinkAck, WriteAcquireRequest, WriteFreeRequest, WriteFreeResponse,
    WriteReleaseRequest,
};
use core_node_api::{ServiceId, names};
use peppylib::messaging::{
    CallerKind, Failure, SenderTarget, ServiceAnswer, ServiceRequestContext, VerifiedCaller,
};
use peppylib::types::Payload;
use peppylib::{MessengerHandle, ServiceMessenger};
use std::sync::Arc;
use tokio::task::JoinHandle;

/// Binds one contract link service of the daemon to its answer.
pub(crate) struct ContractLinkListener<'a> {
    pub(crate) messenger: &'a MessengerHandle,
    pub(crate) core_node: &'a str,
    pub(crate) instance_id: &'a str,
    pub(crate) coordinator: &'a Arc<ContractLinkCoordinator>,
}

impl ContractLinkListener<'_> {
    pub(crate) async fn listen<F, Fut>(
        self,
        service: ServiceId,
        answer: F,
    ) -> Result<JoinHandle<Result<()>>>
    where
        F: Fn(ServiceRequestContext, Arc<ContractLinkCoordinator>) -> Fut
            + Copy
            + Send
            + Sync
            + 'static,
        Fut: Future<Output = ServiceAnswer> + Send + 'static,
    {
        let mut requests = ServiceMessenger::listen(
            self.messenger,
            self.core_node,
            self.instance_id,
            SenderTarget::node(self.core_node, names::CORE_NODE_TAG)?,
            service.name(),
        )
        .await?;
        let coordinator = Arc::clone(self.coordinator);
        Ok(tokio::spawn(async move {
            loop {
                let coordinator = Arc::clone(&coordinator);
                let answering = requests
                    .spawn_next_request_handler(async move |context| {
                        answer(context, coordinator).await
                    })
                    .await?;
                if answering.is_none() {
                    return Ok(());
                }
            }
        }))
    }
}

/// The daemon of a consumer links it to an endpoint of this daemon.
pub(crate) async fn answer_link(
    context: ServiceRequestContext,
    links: Arc<ContractLinkCoordinator>,
) -> ServiceAnswer {
    let request =
        ContractLinkRequest::decode(&context.message().payload_bytes()).map_err(refused)?;
    from_daemon_of(&context, &request.consumer)?;
    links.owned(&request.endpoint)?;
    links.watch_consumers_of(&request.consumer.instance.core_node);
    links
        .authority()
        .link(&request.endpoint, &request.consumer, request.access)
        .await
        .map_err(refused)?;
    encoded(LinkAck.encode())
}

/// The daemon of a consumer removes the link of it.
pub(crate) async fn answer_unlink(
    context: ServiceRequestContext,
    links: Arc<ContractLinkCoordinator>,
) -> ServiceAnswer {
    let request =
        ContractUnlinkRequest::decode(&context.message().payload_bytes()).map_err(refused)?;
    from_daemon_of(&context, &request.consumer)?;
    links.owned(&request.endpoint)?;
    links
        .authority()
        .unlink(&request.endpoint, &request.consumer)
        .await
        .map_err(attempt_failed)?;
    encoded(LinkAck.encode())
}

/// An instance of this daemon offers a group of endpoints.
pub(crate) async fn answer_offer(
    context: ServiceRequestContext,
    links: Arc<ContractLinkCoordinator>,
) -> ServiceAnswer {
    let request =
        EndpointOfferRequest::decode(&context.message().payload_bytes()).map_err(refused)?;
    let instance_id = links.device_of(&context)?;
    links
        .offer(&instance_id, request.into())
        .await
        .map_err(refused)?;
    encoded(LinkAck.encode())
}

/// An instance of this daemon withdraws a group of endpoints.
pub(crate) async fn answer_withdraw(
    context: ServiceRequestContext,
    links: Arc<ContractLinkCoordinator>,
) -> ServiceAnswer {
    let request =
        EndpointWithdrawRequest::decode(&context.message().payload_bytes()).map_err(refused)?;
    let instance_id = links.device_of(&context)?;
    links
        .authority()
        .withdraw(&instance_id, request.copy.as_ref(), request.group)
        .await;
    encoded(LinkAck.encode())
}

pub(crate) async fn answer_acquire(
    context: ServiceRequestContext,
    links: Arc<ContractLinkCoordinator>,
) -> ServiceAnswer {
    let request =
        WriteAcquireRequest::decode(&context.message().payload_bytes()).map_err(refused)?;
    from_writer(&context, &request.writer)?;
    links.owned(&request.endpoint)?;
    links.watch_consumers_of(&request.writer.instance.core_node);
    let answer = links
        .authority()
        .acquire(&request.endpoint, &request.writer, request.attempt)
        .await;
    encoded(answer.encode())
}

pub(crate) async fn answer_release(
    context: ServiceRequestContext,
    links: Arc<ContractLinkCoordinator>,
) -> ServiceAnswer {
    let request =
        WriteReleaseRequest::decode(&context.message().payload_bytes()).map_err(refused)?;
    from_writer(&context, &request.writer)?;
    links.owned(&request.endpoint)?;
    links
        .authority()
        .release(&request.endpoint, &request.writer, request.attempt)
        .await
        .map_err(attempt_failed)?;
    encoded(LinkAck.encode())
}

/// Any client may ask who writes to a device of this daemon.
pub(crate) async fn answer_state(
    context: ServiceRequestContext,
    links: Arc<ContractLinkCoordinator>,
) -> ServiceAnswer {
    let request =
        EndpointStateRequest::decode(&context.message().payload_bytes()).map_err(refused)?;
    links.owned(&request.endpoint)?;
    let state = links.authority().state(&request.endpoint).await;
    encoded(EndpointStateResponse(state).encode())
}

pub(crate) async fn answer_free(
    context: ServiceRequestContext,
    links: Arc<ContractLinkCoordinator>,
) -> ServiceAnswer {
    refuse_instances(&context, ServiceId::WriteFree)?;
    let request = WriteFreeRequest::decode(&context.message().payload_bytes()).map_err(refused)?;
    let freed = links
        .free(&request.instance_id, request.endpoint.as_ref())
        .await
        .map_err(refused)?
        .into_iter()
        .map(|freed| FreedWriter {
            endpoint: freed.endpoint.name().clone(),
            writer: freed.writer,
            held: freed.held,
        })
        .collect();
    encoded(WriteFreeResponse { freed }.encode())
}

/// The daemon of a device asks whether a consumer of this daemon still runs and
/// is linked to it.
pub(crate) async fn answer_consumer_linked(
    context: ServiceRequestContext,
    links: Arc<ContractLinkCoordinator>,
) -> ServiceAnswer {
    refuse_instances(&context, ServiceId::ConsumerLinked)?;
    let ConsumerLinkedRequest { endpoint, consumer } =
        ConsumerLinkedRequest::decode(&context.message().payload_bytes()).map_err(refused)?;
    let linked = links.is_linked(&ContractLink { endpoint, consumer });
    encoded(ConsumerLinkedResponse { linked }.encode())
}

impl ContractLinkCoordinator {
    fn owned(&self, endpoint: &ContractEndpoint) -> std::result::Result<(), Failure> {
        if self.runs_here(endpoint.device()) {
            return Ok(());
        }
        Err(refused(format!(
            "{endpoint} runs on core node `{}`, and this is the daemon of `{}`",
            endpoint.device().core_node,
            self.daemon.core_node
        )))
    }

    /// The instance of this daemon that sent the request.
    fn device_of(&self, context: &ServiceRequestContext) -> std::result::Result<String, Failure> {
        let caller = verified(context.verified_caller())?;
        let runs_here = caller.kind() == CallerKind::Instance
            && caller.core_node() == self.daemon.core_node.as_str();
        if runs_here {
            return Ok(caller.instance_id().to_owned());
        }
        Err(refused(format!(
            "{caller} is no instance of core node `{}`, which offers the endpoints of its own \
             instances alone",
            self.daemon.core_node
        )))
    }
}

fn refuse_instances(
    context: &ServiceRequestContext,
    service: ServiceId,
) -> std::result::Result<(), Failure> {
    match RawCallGate::new().refusal(service.name(), context.verified_caller()) {
        Some(refusal) => Err(refusal),
        None => Ok(()),
    }
}

/// Refuses each caller but the daemon that runs `consumer`.
fn from_daemon_of(
    context: &ServiceRequestContext,
    consumer: &ConsumerRef,
) -> std::result::Result<(), Failure> {
    let caller = verified(context.verified_caller())?;
    let is_its_daemon = caller.kind() == CallerKind::Daemon
        && caller.core_node() == consumer.instance.core_node.as_str();
    if is_its_daemon {
        return Ok(());
    }
    Err(refused(format!(
        "only the daemon of {consumer} links it, and {caller} is not that daemon"
    )))
}

/// Refuses each caller but the instance of `writer`.
fn from_writer(
    context: &ServiceRequestContext,
    writer: &WriterRef,
) -> std::result::Result<(), Failure> {
    let caller = verified(context.verified_caller())?;
    if is_writer(caller, writer) {
        return Ok(());
    }
    Err(refused(format!(
        "{caller} cannot acquire or release for {writer}"
    )))
}

fn is_writer(caller: &VerifiedCaller, writer: &WriterRef) -> bool {
    caller.kind() == CallerKind::Instance
        && caller.core_node() == writer.instance.core_node.as_str()
        && caller.instance_id() == writer.instance.instance_id.as_str()
}

fn refused(reason: impl ToString) -> Failure {
    failure(PeppyFailureKind::Rejected, reason)
}

fn attempt_failed(reason: String) -> Failure {
    failure(PeppyFailureKind::AttemptFailed, reason)
}

fn encoded(answer: core_node_api::Result<Payload>) -> ServiceAnswer {
    answer.map_err(|error| failure(PeppyFailureKind::AttemptFailed, error))
}
