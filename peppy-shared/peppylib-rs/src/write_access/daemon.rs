//! How a writer or a reader reaches the daemon of a device.

use crate::core_node::transport;
use crate::error::Result;
use crate::messaging::{
    CoreNodePresence, CoreNodePresenceMessenger, LivelinessEvent, LivelinessWatch, MessengerHandle,
    SenderTarget, Subscription, TopicBuffer, TopicMessenger,
};
use config::node::QoSProfile;
use config::write_access::{WriteEndpoint, WriteState, WriterRef};
use core_node_api::encoding::{
    WriteAcquireRequest, WriteAcquireResponse, WriteReleaseRequest, WriteStateChange,
    WriteStateRequest,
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
        endpoint: &WriteEndpoint,
        writer: &WriterRef,
        attempt: u64,
    ) -> BoxFuture<'static, Result<WriteAcquireResponse>>;

    fn release(
        &self,
        endpoint: &WriteEndpoint,
        writer: &WriterRef,
        attempt: u64,
    ) -> BoxFuture<'static, Result<()>>;

    fn state(&self, endpoint: &WriteEndpoint) -> BoxFuture<'static, Result<WriteState>>;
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
        endpoint: &WriteEndpoint,
        request: R,
    ) -> BoxFuture<'static, Result<R::Response>>
    where
        R: core_node_api::ServiceRequest + Send + Sync + 'static,
        R::Response: Send,
    {
        let this = self.clone();
        let device_core_node = endpoint.device.core_node.clone();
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
    pub(super) async fn news(&self, endpoint: &WriteEndpoint) -> Result<RemoteNews> {
        let core_node = endpoint.device.core_node.as_str();
        let changes = TopicMessenger::subscribe_target_scoped_with_link_id(
            &self.messenger,
            &self.as_core_node,
            &self.as_instance_id,
            SenderTarget::node(core_node, names::CORE_NODE_TAG)?,
            Some(pmi::DEFAULT_LINK_ID),
            TopicId::WriteTurns.name(),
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
        endpoint: &WriteEndpoint,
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
        endpoint: &WriteEndpoint,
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

    fn state(&self, endpoint: &WriteEndpoint) -> BoxFuture<'static, Result<WriteState>> {
        let state = self.poll(
            endpoint,
            WriteStateRequest {
                endpoint: endpoint.clone(),
            },
        );
        Box::pin(async move { state.await.map(|response| response.0) })
    }
}

/// One thing that a follower of an endpoint hears without asking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum News {
    /// The daemon of the device says that the state changed.
    Changed(WriteState),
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
    endpoint: WriteEndpoint,
    changes: Subscription,
    presence: LivelinessWatch<CoreNodePresence>,
}

impl EndpointNews for RemoteNews {
    async fn next(&mut self) -> Option<News> {
        loop {
            tokio::select! {
                change = self.changes.on_next_message() => {
                    let message = change?;
                    match WriteStateChange::decode(&message.payload_bytes()) {
                        Ok(change) if change.endpoint == self.endpoint => {
                            return Some(News::Changed(change.state));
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
