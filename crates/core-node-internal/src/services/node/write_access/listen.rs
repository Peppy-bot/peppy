//! The write access services of the daemon. Each request is answered on a task
//! of its own: one that waits for a device or for another daemon holds up no
//! other endpoint.

use super::WriteAccessCoordinator;
use crate::Result;
use crate::services::raw_calls::{RawCallGate, verified};
use crate::services::response::failure;
use config::failure_kind::PeppyFailureKind;
use config::write_access::{ContractEndpoint, WriterRef};
use core_node_api::encoding::{
    FreedWriter, LinkAck, WriteAcquireRequest, WriteFreeRequest, WriteFreeResponse,
    ContractLinkRequest, WriteReleaseRequest, EndpointStateRequest, EndpointStateResponse,
    ContractUnlinkRequest, ConsumerLinkedRequest, ConsumerLinkedResponse,
};
use core_node_api::{ServiceId, names};
use peppylib::messaging::{
    CallerKind, Failure, SenderTarget, ServiceAnswer, ServiceRequestContext, VerifiedCaller,
};
use peppylib::types::Payload;
use peppylib::{MessengerHandle, ServiceMessenger};
use std::sync::Arc;
use tokio::task::JoinHandle;

/// Binds one write access service of the daemon to its answer.
pub(crate) struct WriteAccessListener<'a> {
    pub(crate) messenger: &'a MessengerHandle,
    pub(crate) core_node: &'a str,
    pub(crate) instance_id: &'a str,
    pub(crate) coordinator: &'a Arc<WriteAccessCoordinator>,
}

impl WriteAccessListener<'_> {
    pub(crate) async fn listen<F, Fut>(
        self,
        service: ServiceId,
        answer: F,
    ) -> Result<JoinHandle<Result<()>>>
    where
        F: Fn(ServiceRequestContext, Arc<WriteAccessCoordinator>) -> Fut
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

/// The daemon of a writer links it to a device of this daemon.
pub(crate) async fn answer_link(
    context: ServiceRequestContext,
    access: Arc<WriteAccessCoordinator>,
) -> ServiceAnswer {
    let request = ContractLinkRequest::decode(&context.message().payload_bytes()).map_err(refused)?;
    from_daemon_of(&context, &request.writer)?;
    access.owned(&request.endpoint)?;
    access.watch_writers_of(&request.writer.instance.core_node);
    access
        .authority()
        .link(&request.endpoint, &request.writer, request.access)
        .await
        .map_err(refused)?;
    encoded(LinkAck.encode())
}

/// The daemon of a writer removes the link of it.
pub(crate) async fn answer_unlink(
    context: ServiceRequestContext,
    access: Arc<WriteAccessCoordinator>,
) -> ServiceAnswer {
    let request =
        ContractUnlinkRequest::decode(&context.message().payload_bytes()).map_err(refused)?;
    from_daemon_of(&context, &request.writer)?;
    access.owned(&request.endpoint)?;
    access
        .authority()
        .unlink(&request.endpoint, &request.writer)
        .await
        .map_err(attempt_failed)?;
    encoded(LinkAck.encode())
}

pub(crate) async fn answer_acquire(
    context: ServiceRequestContext,
    access: Arc<WriteAccessCoordinator>,
) -> ServiceAnswer {
    let request =
        WriteAcquireRequest::decode(&context.message().payload_bytes()).map_err(refused)?;
    from_writer(&context, &request.writer)?;
    access.owned(&request.endpoint)?;
    access.watch_writers_of(&request.writer.instance.core_node);
    let answer = access
        .authority()
        .acquire(&request.endpoint, &request.writer, request.attempt)
        .await;
    encoded(answer.encode())
}

pub(crate) async fn answer_release(
    context: ServiceRequestContext,
    access: Arc<WriteAccessCoordinator>,
) -> ServiceAnswer {
    let request =
        WriteReleaseRequest::decode(&context.message().payload_bytes()).map_err(refused)?;
    from_writer(&context, &request.writer)?;
    access.owned(&request.endpoint)?;
    access
        .authority()
        .release(&request.endpoint, &request.writer, request.attempt)
        .await
        .map_err(attempt_failed)?;
    encoded(LinkAck.encode())
}

/// Any client may ask who writes to a device of this daemon.
pub(crate) async fn answer_state(
    context: ServiceRequestContext,
    access: Arc<WriteAccessCoordinator>,
) -> ServiceAnswer {
    let request = EndpointStateRequest::decode(&context.message().payload_bytes()).map_err(refused)?;
    access.owned(&request.endpoint)?;
    let state = access.authority().state(&request.endpoint).await;
    encoded(EndpointStateResponse(state).encode())
}

pub(crate) async fn answer_free(
    context: ServiceRequestContext,
    access: Arc<WriteAccessCoordinator>,
) -> ServiceAnswer {
    refuse_instances(&context, ServiceId::WriteFree)?;
    let request = WriteFreeRequest::decode(&context.message().payload_bytes()).map_err(refused)?;
    let freed = access
        .free(&request.instance_id, request.link_id.as_deref())
        .await
        .map_err(refused)?
        .into_iter()
        .map(|freed| FreedWriter {
            contract: freed.endpoint.contract,
            writer: freed.writer,
            held: freed.held,
        })
        .collect();
    encoded(WriteFreeResponse { freed }.encode())
}

/// The daemon of a device asks whether a writer of this daemon still runs and
/// is linked to it.
pub(crate) async fn answer_writer_linked(
    context: ServiceRequestContext,
    access: Arc<WriteAccessCoordinator>,
) -> ServiceAnswer {
    refuse_instances(&context, ServiceId::ConsumerLinked)?;
    let request =
        ConsumerLinkedRequest::decode(&context.message().payload_bytes()).map_err(refused)?;
    let linked = access.is_linked(&request.writer, &request.endpoint);
    encoded(ConsumerLinkedResponse { linked }.encode())
}

impl WriteAccessCoordinator {
    fn owned(&self, endpoint: &ContractEndpoint) -> std::result::Result<(), Failure> {
        if self.runs_here(&endpoint.device) {
            return Ok(());
        }
        Err(refused(format!(
            "{endpoint} runs on core node `{}`, and this is the daemon of `{}`",
            endpoint.device.core_node, self.daemon.core_node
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

/// Refuses each caller but the daemon that runs `writer`.
fn from_daemon_of(
    context: &ServiceRequestContext,
    writer: &WriterRef,
) -> std::result::Result<(), Failure> {
    let caller = verified(context.verified_caller())?;
    let is_its_daemon = caller.kind() == CallerKind::Daemon
        && caller.core_node() == writer.instance.core_node.as_str();
    if is_its_daemon {
        return Ok(());
    }
    Err(refused(format!(
        "only the daemon of {writer} links it, and {caller} is not that daemon"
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
