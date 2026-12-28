pub mod binding_update;
pub mod daemon_watchdog;
pub mod endpoints;
pub mod health;
pub mod observation_update;
pub mod peer_update;
pub mod ready;
pub mod shutdown;
pub mod slot_update;
pub mod topic_stats;
pub mod write_access;

use crate::messaging::{Failure, SenderTarget, ServiceRequestContext};
use crate::runtime::TaskHandle;
use crate::types::Payload;
use crate::{MessengerHandle, PeppyResult, ServiceMessenger};
use config::failure_kind::PeppyFailureKind;
use tracing::{debug, warn};

/// Starts a service that echoes each request's payload back as the response.
///
/// Used by health and ready services which share identical handling logic.
pub(crate) async fn listen_for_echo_service(
    messenger: &MessengerHandle,
    core_node: &str,
    instance_id: &str,
    as_identity: SenderTarget,
    service_name: &'static str,
) -> PeppyResult<TaskHandle<PeppyResult<()>>> {
    let mut endpoint =
        ServiceMessenger::listen(messenger, core_node, instance_id, as_identity, service_name)
            .await?;

    let handle = crate::runtime::spawn(async move {
        endpoint
            .handle_requests(|context| std::future::ready(Ok(echo(&context, service_name))))
            .await
    });
    Ok(handle)
}

/// Refuses a request to `service` that does not come from the core node of
/// this node: only the own daemon of a node changes its state.
pub(crate) fn own_daemon_only(
    context: &ServiceRequestContext,
    daemon_core_node: &str,
    service: &str,
) -> Result<(), Failure> {
    let caller_core_node = context.message().core_node();
    if caller_core_node == daemon_core_node {
        return Ok(());
    }
    warn!(
        service,
        caller_core_node = %caller_core_node,
        caller_instance_id = %context.message().instance_id(),
        "a call from outside this node's daemon; rejecting"
    );
    Err(refusal(format!(
        "{service} is daemon-only: caller core_node '{caller_core_node}' is not this node's daemon \
         '{daemon_core_node}'"
    )))
}

/// The error reply that refuses a request of the daemon.
#[expect(
    clippy::needless_pass_by_value,
    reason = "`map_err` hands the error over by value"
)]
pub(crate) fn refusal(reason: impl ToString) -> Failure {
    Failure::new(PeppyFailureKind::Rejected, reason.to_string())
}

/// The payload of the request, which is the answer of an echo service: the
/// service validates connectivity, not message structure.
fn echo(context: &ServiceRequestContext, service_name: &str) -> Payload {
    let sender_instance_id = context.message().instance_id();
    debug!("Received `{service_name}` request from {sender_instance_id}");
    context.message().payload()
}
