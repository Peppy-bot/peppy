//! Who writes to an endpoint, for the code of a device or of a reader.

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
