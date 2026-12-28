//! The write access of this process to the devices around it: one follower per
//! endpoint, shared by everything in the process that needs one.

use super::daemon::RemoteDaemon;
use super::follow::{WeakFollow, WriteFollow};
use super::writer::{AttemptCounter, EndpointWriter};
use crate::error::Result;
use crate::messaging::MessengerHandle;
use crate::runtime::CancellationToken;
use config::runtime::ProducerRef;
use config::write_access::{ContractEndpoint, ProcessId, WriterRef};
use std::collections::HashMap;
use std::sync::Arc;

/// Clones share one hub.
#[derive(Debug, Clone)]
pub(crate) struct WriteHub {
    shared: Arc<Shared>,
}

#[derive(Debug)]
struct Shared {
    daemon: RemoteDaemon,
    instance: ProducerRef,
    process: ProcessId,
    shutdown: CancellationToken,
    attempts: Arc<AttemptCounter>,
    follows: tokio::sync::Mutex<HashMap<ContractEndpoint, WeakFollow>>,
}

impl WriteHub {
    pub(crate) fn new(
        messenger: MessengerHandle,
        instance: ProducerRef,
        process: ProcessId,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                daemon: RemoteDaemon::new(messenger, &instance.core_node, &instance.instance_id),
                instance,
                process,
                shutdown,
                attempts: Arc::default(),
                follows: tokio::sync::Mutex::default(),
            }),
        }
    }

    /// The follower of `endpoint`, started when nothing in the process follows
    /// it yet.
    pub(crate) async fn follow(&self, endpoint: &ContractEndpoint) -> Result<WriteFollow> {
        let mut follows = self.shared.follows.lock().await;
        if let Some(follow) = follows.get(endpoint).and_then(WeakFollow::upgrade) {
            return Ok(follow);
        }
        follows.retain(|_, follow| follow.upgrade().is_some());
        let daemon = &self.shared.daemon;
        let news = daemon.news(endpoint).await?;
        let follow = WriteFollow::start(endpoint.clone(), Arc::new(daemon.clone()), news);
        follows.insert(endpoint.clone(), follow.downgrade());
        Ok(follow)
    }

    /// The writer slot `link_id` of this process, on `endpoint`.
    pub(crate) async fn writer(
        &self,
        link_id: &str,
        endpoint: &ContractEndpoint,
    ) -> Result<EndpointWriter> {
        Ok(EndpointWriter::new(
            WriterRef {
                instance: self.shared.instance.clone(),
                link_id: link_id.to_owned(),
                process: self.shared.process,
            },
            self.follow(endpoint).await?,
            Arc::new(self.shared.daemon.clone()),
            Arc::clone(&self.shared.attempts),
            self.shared.shutdown.clone(),
        ))
    }
}
