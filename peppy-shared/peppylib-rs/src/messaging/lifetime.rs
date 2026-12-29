//! How long an instance serves one endpoint of a slot that offers several.

use super::MessengerHandle;
use crate::error::{Error, Result};
use crate::runtime::CancellationToken;
use crate::types::Payload;
use pmi::{MessengerPublisher, TopicWireSender};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use tokio::sync::RwLock;

/// Everything that is served at the endpoint ends with it: its services and
/// actions take no request any more, its publishers refuse to publish, and no
/// message that they retained is left. Clones share one lifetime.
#[derive(Debug, Clone)]
pub(crate) struct Lifetime {
    shared: Arc<Shared>,
}

#[derive(Debug)]
struct Shared {
    /// The endpoint as an operator reads it.
    endpoint: String,
    ended: CancellationToken,
    /// Held to read by each publish, so that the end waits for it.
    publishing: RwLock<()>,
    publishers: Mutex<Vec<Declared>>,
}

#[derive(Debug)]
struct Declared {
    messenger: MessengerHandle,
    topic: TopicWireSender,
    /// The one strong handle, which a [`LimitedPublisher`] borrows.
    _publisher: Arc<MessengerPublisher>,
}

impl Lifetime {
    pub(crate) fn of(endpoint: String) -> Self {
        Self {
            shared: Arc::new(Shared {
                endpoint,
                ended: CancellationToken::new(),
                publishing: RwLock::default(),
                publishers: Mutex::default(),
            }),
        }
    }

    /// Ends the lifetime. Nothing is published at the endpoint once the call
    /// returns, and no message that it retained is left.
    pub(crate) async fn end(&self) {
        self.shared.ended.cancel();
        let _none_is_publishing = self.shared.publishing.write().await;
        let declared = std::mem::take(&mut *self.publishers());
        for Declared {
            messenger, topic, ..
        } in &declared
        {
            messenger.forget_topic(topic).await;
        }
    }

    pub(crate) fn has_ended(&self) -> bool {
        self.shared.ended.is_cancelled()
    }

    pub(crate) async fn ended(&self) {
        self.shared.ended.cancelled().await;
    }

    /// Fails once the endpoint is withdrawn.
    pub(crate) fn check(&self) -> Result<()> {
        if self.has_ended() {
            return Err(Error::EndpointWithdrawn {
                endpoint: self.shared.endpoint.clone(),
            });
        }
        Ok(())
    }

    /// Owns `publisher`, which publishes on `topic` in the session of
    /// `messenger`, for as long as the endpoint is served.
    pub(super) fn own(
        &self,
        messenger: &MessengerHandle,
        topic: TopicWireSender,
        publisher: MessengerPublisher,
    ) -> LimitedPublisher {
        let publisher = Arc::new(publisher);
        let limited = LimitedPublisher {
            lifetime: self.clone(),
            publisher: Arc::downgrade(&publisher),
        };
        self.publishers().push(Declared {
            messenger: messenger.clone(),
            topic,
            _publisher: publisher,
        });
        limited
    }

    fn publishers(&self) -> std::sync::MutexGuard<'_, Vec<Declared>> {
        self.shared
            .publishers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// A publisher of an endpoint, which publishes for as long as the endpoint is
/// served.
#[derive(Debug, Clone)]
pub(super) struct LimitedPublisher {
    lifetime: Lifetime,
    publisher: Weak<MessengerPublisher>,
}

impl LimitedPublisher {
    pub(super) async fn publish(&self, payload: Payload) -> Result<()> {
        let _publishing = self.lifetime.shared.publishing.read().await;
        self.lifetime.check()?;
        let Some(publisher) = self.publisher.upgrade() else {
            return self.lifetime.check();
        };
        publisher
            .publish(payload.into_inner())
            .await
            .map_err(Error::PeppyMessagingInterface)
    }
}
