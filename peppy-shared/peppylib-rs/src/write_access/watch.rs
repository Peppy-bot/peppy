//! What changes of an endpoint while a node runs: who writes to it, for the
//! code of a device or of a reader, and whether anything is linked to it, for
//! the code of the device.

use super::follow::WriteFollow;
use config::write_access::{WriteTurn, WriterRef};
use tokio::sync::watch;

/// The writer of one endpoint and every change of it, the end of the last
/// writer included. A caller that was busy during several changes gets the
/// latest one.
#[derive(Debug, Clone)]
pub struct WriterWatch {
    turn: watch::Receiver<Option<WriteTurn>>,
    /// Keeps the follower of a remote endpoint running.
    _follow: Option<WriteFollow>,
}

impl WriterWatch {
    pub(super) fn new(
        turn: watch::Receiver<Option<WriteTurn>>,
        follow: Option<WriteFollow>,
    ) -> Self {
        Self {
            turn,
            _follow: follow,
        }
    }

    /// The writer that has the endpoint now, or `None`.
    pub fn writer(&self) -> Option<WriterRef> {
        self.turn.borrow().as_ref().map(|turn| turn.writer.clone())
    }

    /// Waits for the next change of the turn, and answers the writer that has
    /// the endpoint after it. One writer that ends its turn and begins another
    /// one is a change too. Waits forever once the node stops.
    pub async fn changed(&mut self) -> Option<WriterRef> {
        if self.turn.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
        self.turn
            .borrow_and_update()
            .as_ref()
            .map(|turn| turn.writer.clone())
    }
}

/// Whether a consumer is linked to one endpoint of this node, and every change
/// of it. A caller that was busy during several changes gets the latest one.
#[derive(Debug, Clone)]
pub struct LinkWatch(watch::Receiver<bool>);

impl LinkWatch {
    pub(super) fn new(linked: watch::Receiver<bool>) -> Self {
        Self(linked)
    }

    /// Whether a consumer is linked to the endpoint now.
    pub fn is_linked(&self) -> bool {
        *self.0.borrow()
    }

    /// Waits until the first consumer is linked or the last one is gone, and
    /// answers whether one is linked. Waits forever once the endpoint is gone.
    pub async fn changed(&mut self) -> bool {
        if self.0.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
        *self.0.borrow_and_update()
    }
}
