//! How a writer or a reader reaches the daemon of a device, and how a device
//! reaches its own.

use crate::core_node::transport;
use crate::error::Result;
use crate::messaging::{
    CoreNodePresence, CoreNodePresenceMessenger, LivelinessEvent, LivelinessWatch, MessengerHandle,
    SenderTarget, Subscription, TopicBuffer, TopicMessenger,
};
use crate::runtime::CancellationToken;
use config::node::QoSProfile;
use config::runtime::ProducerRef;
use config::write_access::{ContractEndpoint, EndpointState, WriterRef};
use core_node_api::encoding::{
    EndpointOfferRequest, EndpointStateChange, EndpointStateRequest, EndpointWithdrawRequest,
    LinkAck, WriteAcquireRequest, WriteAcquireResponse, WriteReleaseRequest,
};
use core_node_api::{TopicId, names};
use futures::future::BoxFuture;
use std::time::Duration;

/// How long one call waits for the daemon of a device. The daemon itself waits
/// for the device and, at most, for the daemon of another writer.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// The daemon of a device, as the authority on who writes to it.
pub(super) trait DeviceDaemon: Send + Sync + 'static {
    fn acquire(
        &self,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
        attempt: u64,
    ) -> BoxFuture<'static, Result<WriteAcquireResponse>>;

    fn release(
        &self,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
        attempt: u64,
    ) -> BoxFuture<'static, Result<()>>;

    fn state(&self, endpoint: &ContractEndpoint) -> BoxFuture<'static, Result<EndpointState>>;
}

/// The daemon of a device over the messenger of this process.
#[derive(Debug, Clone)]
pub(super) struct RemoteDaemon {
    messenger: MessengerHandle,
    as_core_node: String,
    as_instance_id: String,
}

impl RemoteDaemon {
    pub(super) fn new(messenger: MessengerHandle, core_node: &str, instance_id: &str) -> Self {
        Self {
            messenger,
            as_core_node: core_node.to_owned(),
            as_instance_id: instance_id.to_owned(),
        }
    }

    fn poll<R>(
        &self,
        endpoint: &ContractEndpoint,
        request: R,
    ) -> BoxFuture<'static, Result<R::Response>>
    where
        R: core_node_api::ServiceRequest + Send + Sync + 'static,
        R::Response: Send,
    {
        let this = self.clone();
        let device_core_node = endpoint.device().core_node.clone();
        Box::pin(async move {
            transport::poll(
                &request,
                &this.messenger,
                &this.as_core_node,
                &this.as_instance_id,
                &device_core_node,
                CALL_TIMEOUT,
            )
            .await
        })
    }

    /// The news about `endpoint` from now on.
    pub(super) async fn news(&self, endpoint: &ContractEndpoint) -> Result<RemoteNews> {
        let core_node = endpoint.device().core_node.as_str();
        let changes = TopicMessenger::subscribe_target_scoped_with_link_id(
            &self.messenger,
            &self.as_core_node,
            &self.as_instance_id,
            SenderTarget::node(core_node, names::CORE_NODE_TAG)?,
            Some(pmi::DEFAULT_LINK_ID),
            TopicId::EndpointStates.name(),
            QoSProfile::Reliable,
            TopicBuffer::Backpressure,
        )
        .await?;
        let presence = CoreNodePresenceMessenger::watch(&self.messenger, core_node).await?;
        Ok(RemoteNews {
            endpoint: endpoint.clone(),
            changes,
            presence,
        })
    }
}

impl DeviceDaemon for RemoteDaemon {
    fn acquire(
        &self,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
        attempt: u64,
    ) -> BoxFuture<'static, Result<WriteAcquireResponse>> {
        self.poll(
            endpoint,
            WriteAcquireRequest {
                endpoint: endpoint.clone(),
                writer: writer.clone(),
                attempt,
            },
        )
    }

    fn release(
        &self,
        endpoint: &ContractEndpoint,
        writer: &WriterRef,
        attempt: u64,
    ) -> BoxFuture<'static, Result<()>> {
        let released = self.poll(
            endpoint,
            WriteReleaseRequest {
                endpoint: endpoint.clone(),
                writer: writer.clone(),
                attempt,
            },
        );
        Box::pin(async move { released.await.map(|_| ()) })
    }

    fn state(&self, endpoint: &ContractEndpoint) -> BoxFuture<'static, Result<EndpointState>> {
        let state = self.poll(
            endpoint,
            EndpointStateRequest {
                endpoint: endpoint.clone(),
            },
        );
        Box::pin(async move { state.await.map(|response| response.0) })
    }
}

/// How long a device waits for its daemon to confirm an offer, which the daemon
/// does once each writer that waited for it has its answer.
const OFFER_TIMEOUT: Duration = Duration::from_secs(15);

/// The daemon that runs this node, as the one it offers its endpoints to.
#[derive(Debug, Clone)]
pub(crate) struct OwnDaemon {
    messenger: MessengerHandle,
    node: ProducerRef,
    shutdown: CancellationToken,
}

impl OwnDaemon {
    /// The daemon of `node`, which `shutdown` stops.
    pub(crate) fn of(
        messenger: MessengerHandle,
        node: ProducerRef,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            messenger,
            node,
            shutdown,
        }
    }

    pub(super) async fn offer(&self, offer: &EndpointOfferRequest) -> Result<()> {
        self.poll(offer, OFFER_TIMEOUT).await
    }

    pub(super) async fn withdraw(&self, withdrawal: &EndpointWithdrawRequest) -> Result<()> {
        self.poll(withdrawal, CALL_TIMEOUT).await
    }

    pub(super) fn shutdown(&self) -> &CancellationToken {
        &self.shutdown
    }

    async fn poll<R>(&self, request: &R, timeout: Duration) -> Result<()>
    where
        R: core_node_api::ServiceRequest<Response = LinkAck> + Sync,
    {
        let ProducerRef {
            core_node,
            instance_id,
            ..
        } = &self.node;
        transport::poll(
            request,
            &self.messenger,
            core_node,
            instance_id,
            core_node,
            timeout,
        )
        .await
        .map(|LinkAck| ())
    }
}

/// One thing that a follower of an endpoint hears without asking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum News {
    /// The daemon of the device says that the state changed.
    Changed(Box<EndpointState>),
    /// A daemon of the core node of the device is reachable, maybe again.
    DaemonPresent,
}

/// The news about one endpoint.
pub(super) trait EndpointNews: Send + 'static {
    /// The next one, or `None` when no more can come.
    fn next(&mut self) -> impl Future<Output = Option<News>> + Send;
}

/// The news of the daemon of a device over the messenger of this process.
pub(super) struct RemoteNews {
    endpoint: ContractEndpoint,
    changes: Subscription,
    presence: LivelinessWatch<CoreNodePresence>,
}

impl EndpointNews for RemoteNews {
    async fn next(&mut self) -> Option<News> {
        loop {
            tokio::select! {
                change = self.changes.on_next_message() => {
                    let message = change?;
                    match EndpointStateChange::decode(&message.payload_bytes()) {
                        Ok(change) if change.endpoint == self.endpoint => {
                            return Some(News::Changed(Box::new(change.state)));
                        }
                        Ok(_) => {}
                        Err(error) => tracing::warn!(
                            core_node = message.core_node(),
                            "ignored a write access change that does not decode: {error}"
                        ),
                    }
                }
                presence = self.presence.rx.recv_async() => {
                    if let LivelinessEvent::Alive(_) = presence.ok()? {
                        return Some(News::DaemonPresent);
                    }
                }
            }
        }
    }
}
