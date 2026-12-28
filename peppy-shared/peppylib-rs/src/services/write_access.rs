//! The framework services of a node that implements a contract. Both are
//! registered before setup, and only the daemon of this node calls them.
//!
//! - `write_admission` asks the node whether it takes a writer, which user code
//!   answers ([`DeviceEndpoint::admit_writers`]).
//! - `endpoint_update` installs the state of an endpoint: whether it is linked,
//!   and the turn of its writer. It answers once no command of an earlier turn
//!   can have an effect any more.
//!
//! [`DeviceEndpoint::admit_writers`]: crate::write_access::DeviceEndpoint::admit_writers

use super::{own_daemon_only, refusal};
use crate::messaging::{SenderTarget, ServiceAnswer, ServiceRequestContext};
use crate::runtime::TaskHandle;
use crate::write_access::{DeviceEndpoint, DeviceEndpoints};
use crate::{MessengerHandle, PeppyError, PeppyResult, ServiceMessenger};
use config::runtime::EndpointRef;
use core_node_api::ServiceId;
use core_node_api::encoding::{
    EndpointUpdateRequest, LinkAck, WriteAdmissionRequest, WriteAdmissionResponse,
};
use pmi::Failure;

pub(crate) async fn listen_for_write_admission(
    messenger: &MessengerHandle,
    core_node: &str,
    instance_id: &str,
    as_identity: SenderTarget,
    endpoints: DeviceEndpoints,
) -> PeppyResult<TaskHandle<PeppyResult<()>>> {
    listen(
        messenger,
        core_node,
        instance_id,
        as_identity,
        ServiceId::WriteAdmission,
        endpoints,
        admission,
    )
    .await
}

pub(crate) async fn listen_for_endpoint_update(
    messenger: &MessengerHandle,
    core_node: &str,
    instance_id: &str,
    as_identity: SenderTarget,
    endpoints: DeviceEndpoints,
) -> PeppyResult<TaskHandle<PeppyResult<()>>> {
    listen(
        messenger,
        core_node,
        instance_id,
        as_identity,
        ServiceId::EndpointUpdate,
        endpoints,
        update,
    )
    .await
}

/// Answers each request of `service` on a task of its own: a request about one
/// endpoint never waits for one about another endpoint, or for an earlier one
/// about the same endpoint that it replaces.
async fn listen<F, Fut>(
    messenger: &MessengerHandle,
    core_node: &str,
    instance_id: &str,
    as_identity: SenderTarget,
    service: ServiceId,
    endpoints: DeviceEndpoints,
    handle: F,
) -> PeppyResult<TaskHandle<PeppyResult<()>>>
where
    F: Fn(ServiceRequestContext, DeviceEndpoints) -> Fut + Copy + Send + Sync + 'static,
    Fut: Future<Output = ServiceAnswer> + Send + 'static,
{
    let mut requests = ServiceMessenger::listen(
        messenger,
        core_node,
        instance_id,
        as_identity,
        service.name(),
    )
    .await?;
    let daemon_core_node = core_node.to_owned();
    Ok(crate::runtime::spawn(async move {
        loop {
            let endpoints = endpoints.clone();
            let daemon_core_node = daemon_core_node.clone();
            let answering = requests
                .spawn_next_request_handler(async move |context| {
                    own_daemon_only(&context, &daemon_core_node, service.name())?;
                    handle(context, endpoints).await
                })
                .await?;
            if answering.is_none() {
                return Ok(());
            }
        }
    }))
}

async fn admission(context: ServiceRequestContext, endpoints: DeviceEndpoints) -> ServiceAnswer {
    let request =
        WriteAdmissionRequest::decode(&context.message().payload_bytes()).map_err(refusal)?;
    let admitted = offered(&endpoints, &request.endpoint)?.admits(&request.writer, request.access);
    WriteAdmissionResponse(admitted)
        .encode()
        .map_err(PeppyError::from)
        .map_err(refusal)
}

async fn update(context: ServiceRequestContext, endpoints: DeviceEndpoints) -> ServiceAnswer {
    let request =
        EndpointUpdateRequest::decode(&context.message().payload_bytes()).map_err(refusal)?;
    let endpoint = offered(&endpoints, &request.endpoint)?;
    if !endpoint.gate().install(request.state).await {
        return Err(refusal(format!(
            "a newer state of `{}` replaced this one",
            request.endpoint
        )));
    }
    LinkAck.encode().map_err(PeppyError::from).map_err(refusal)
}

fn offered(endpoints: &DeviceEndpoints, name: &EndpointRef) -> Result<DeviceEndpoint, Failure> {
    endpoints
        .find(name)
        .ok_or_else(|| refusal(format!("this node offers no endpoint `{name}`")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messaging::ProducerRef;
    use crate::write_access::DeviceCalls;
    use config::node::{NodeConfigParser, WriteAccess};
    use config::write_access::{
        ContractEndpoint, ContractKey, EndpointState, ProcessId, Standing, TurnId, WriteTurn,
        WriterRef,
    };
    use pmi::{Messenger, MessengerAdapter, MessengerBackend, MockAdapter};
    use std::sync::Arc;

    const CORE: &str = "cn-robot";
    const INSTANCE: &str = "backbone";

    fn endpoints() -> DeviceEndpoints {
        let node = NodeConfigParser::from_content(
            r#"{
                peppy_schema: "node/v1",
                manifest: {
                    name: "backbone", tag: "v1", description: ["A base."],
                    implements: [{ name: "drive_link", tag: "v1", link_id: "drive" }],
                },
                interfaces: { topics: { consumes: [
                    { link_id: "drive", name: "drive_setpoints" },
                ] } },
                execution: { language: "rust", run_cmd: ["backbone"] },
            }"#,
        )
        .expect("the manifest parses");
        let device = ProducerRef::new(CORE, INSTANCE);
        DeviceEndpoints::of(&node.manifest.implements, device, None)
    }

    fn endpoint(slot: &str) -> ContractEndpoint {
        ContractEndpoint::new(
            ProducerRef::new(CORE, INSTANCE),
            slot.parse().expect("an endpoint"),
            ContractKey::new("drive_link", "v1"),
        )
    }

    fn writer(instance: &str) -> WriterRef {
        WriterRef {
            instance: ProducerRef::new(CORE, instance),
            link_id: "base".to_owned(),
            process: ProcessId::default(),
        }
    }

    #[tokio::test]
    async fn only_the_daemon_of_a_device_asks_it_and_gives_it_turns() {
        let mut messenger = Messenger::new(MessengerAdapter::Mock(MockAdapter::default()));
        messenger.start_session().await.expect("a session");
        let messenger = MessengerHandle::from_shared(Arc::new(tokio::sync::Mutex::new(messenger)));
        let node = SenderTarget::node("backbone", "v1").expect("a node");
        let endpoints = endpoints();
        let device = endpoints.at_slot("drive").expect("a slot");
        device.admit_writers(|writer, _| match writer.instance.instance_id.as_str() {
            "headset" => Ok(()),
            other => Err(format!("no `{other}` here")),
        });
        let _admission =
            listen_for_write_admission(&messenger, CORE, INSTANCE, node.clone(), endpoints.clone())
                .await
                .expect("listens");
        let _states =
            listen_for_endpoint_update(&messenger, CORE, INSTANCE, node.clone(), endpoints)
                .await
                .expect("listens");
        let daemon = |core_node: &str| {
            DeviceCalls::new(messenger.clone(), ProducerRef::new(core_node, "daemon"))
        };
        let own = daemon(CORE);
        let link = endpoint("drive");
        let admit = async |calls: &DeviceCalls, endpoint: &ContractEndpoint, instance: &str| {
            let writer = writer(instance);
            calls
                .admit(node.clone(), endpoint, &writer, WriteAccess::OnDemand)
                .await
        };
        let state = |sequence: u64| EndpointState {
            epoch: 1,
            sequence,
            group: 0,
            standing: Standing::Offered,
            linked: true,
            turn: TurnId::new(sequence).map(|id| WriteTurn {
                id,
                writer: writer("headset"),
                access: WriteAccess::OnDemand,
            }),
        };

        assert_eq!(admit(&own, &link, "headset").await, Ok(()));
        assert_eq!(
            admit(&own, &link, "console").await,
            Err("no `console` here".to_owned())
        );
        let unknown = admit(&own, &endpoint("arm"), "headset").await;
        let unknown = unknown.expect_err("no such slot");
        assert!(unknown.contains("offers no endpoint `arm`"), "{unknown}");
        let foreign = admit(&daemon("cn-other"), &link, "headset").await;
        let foreign = foreign.expect_err("another daemon");
        assert!(foreign.contains("cn-other"), "{foreign}");

        daemon("cn-other")
            .install(node.clone(), &link, &state(3))
            .await
            .expect_err("another daemon");
        assert_eq!(device.writer(), None);
        own.install(node.clone(), &link, &state(3))
            .await
            .expect("installed");
        assert_eq!(device.writer(), Some(writer("headset")));
        own.install(node.clone(), &link, &state(2))
            .await
            .expect_err("a state that a newer one replaced");
    }
}
