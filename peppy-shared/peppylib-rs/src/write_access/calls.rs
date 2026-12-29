//! The calls and the news of the daemon of a device, which the daemon and the
//! test harness of a node both send.

use crate::ServiceMessenger;
use crate::error::{Error, Result};
use crate::messaging::{
    MessengerHandle, SenderTarget, ServiceTarget, TopicMessenger, TopicPublisher,
};
use crate::types::Payload;
use config::node::{QoSProfile, TopicRetention, WriteAccess};
use config::runtime::ProducerRef;
use config::write_access::{ContractEndpoint, EndpointState, WriterRef};
use core_node_api::encoding::{
    EndpointStateChange, EndpointUpdateRequest, LinkAck, WriteAdmissionRequest,
    WriteAdmissionResponse,
};
use core_node_api::{ServiceId, TopicId, names};
use std::time::Duration;

/// How long a device may take to end the commands of a turn, or to say whether
/// it takes a writer.
const DEVICE_TIMEOUT: Duration = Duration::from_secs(2);

/// Reaches the devices that one daemon runs, as that daemon.
#[derive(Debug, Clone)]
pub struct DeviceCalls {
    messenger: MessengerHandle,
    daemon: ProducerRef,
}

impl DeviceCalls {
    pub fn new(messenger: MessengerHandle, daemon: ProducerRef) -> Self {
        Self { messenger, daemon }
    }

    /// Installs `state` at the device, which runs as `node`.
    pub async fn install(
        &self,
        node: SenderTarget,
        endpoint: &ContractEndpoint,
        state: &EndpointState,
    ) -> Result<()> {
        let request = EndpointUpdateRequest {
            endpoint: endpoint.name().clone(),
            state: state.clone(),
        };
        let answer = self
            .call(node, endpoint, ServiceId::EndpointUpdate, request.encode()?)
            .await?;
        LinkAck::decode(&answer)?;
        Ok(())
    }

    /// Asks the device, which runs as `node`, whether it takes `writer`. The
    /// error is the reason of the device, or that it did not answer.
    pub async fn admit(
        &self,
        node: SenderTarget,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
        access: WriteAccess,
    ) -> std::result::Result<(), String> {
        let asked = async {
            let request = WriteAdmissionRequest {
                endpoint: endpoint.name().clone(),
                writer: writer.clone(),
                access,
            };
            let answer = self
                .call(node, endpoint, ServiceId::WriteAdmission, request.encode()?)
                .await?;
            Ok::<_, Error>(WriteAdmissionResponse::decode(&answer)?.0)
        };
        asked.await.unwrap_or_else(|error| {
            Err(format!(
                "`{}` does not say whether it takes {writer}: {error}",
                endpoint.device().instance_id
            ))
        })
    }

    async fn call(
        &self,
        node: SenderTarget,
        endpoint: &ContractEndpoint,
        service: ServiceId,
        request: Payload,
    ) -> Result<Vec<u8>> {
        let answer = ServiceMessenger::poll(
            &self.messenger,
            &self.daemon.core_node,
            &self.daemon.instance_id,
            node,
            service.name(),
            ServiceTarget::Producer(&endpoint.device().instance()),
            request,
            DEVICE_TIMEOUT,
        )
        .await?;
        Ok(answer.payload_bytes().into_owned())
    }
}

/// Tells every follower the changes of the endpoints of one daemon.
#[derive(Debug, Clone)]
pub struct StateNews {
    publisher: TopicPublisher,
}

impl StateNews {
    pub async fn declare(messenger: &MessengerHandle, daemon: &ProducerRef) -> Result<Self> {
        let publisher = TopicMessenger::declare_publisher(
            messenger,
            &daemon.core_node,
            &daemon.instance_id,
            SenderTarget::node(&daemon.core_node, names::CORE_NODE_TAG)?,
            None,
            TopicId::EndpointStates.name(),
            QoSProfile::Reliable,
            TopicRetention::LiveOnly,
        )
        .await?;
        Ok(Self { publisher })
    }

    pub async fn tell(&self, endpoint: &ContractEndpoint, state: &EndpointState) -> Result<()> {
        let change = EndpointStateChange {
            endpoint: endpoint.clone(),
            state: state.clone(),
        };
        self.publisher.publish(change.encode()?).await
    }
}
