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

    /// The writer that has the endpoint now, or `None`. It counts as seen:
    /// [`Self::changed`] waits for what comes after it.
    pub fn writer(&mut self) -> Option<WriterRef> {
        self.turn
            .borrow_and_update()
            .as_ref()
            .map(|turn| turn.writer.clone())
    }

    /// Waits for the next change of the turn, and answers the writer that has
    /// the endpoint after it. One writer that ends its turn and begins another
    /// one is a change too. Waits forever once the node stops.
    pub async fn changed(&mut self) -> Option<WriterRef> {
        if self.turn.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
        self.writer()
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

    /// Whether a consumer is linked to the endpoint now. The answer counts as
    /// seen: [`Self::changed`] waits for what comes after it.
    pub fn is_linked(&mut self) -> bool {
        *self.0.borrow_and_update()
    }

    /// Waits until the first consumer is linked or the last one is gone, and
    /// answers whether one is linked. Waits forever once the endpoint is gone.
    pub async fn changed(&mut self) -> bool {
        if self.0.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
        self.is_linked()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::node::WriteAccess;
    use config::runtime::ProducerRef;
    use config::write_access::{ProcessId, TurnId};
    use futures::FutureExt;

    fn turn_of(name: &str, id: u64) -> WriteTurn {
        WriteTurn {
            id: TurnId::new(id).expect("a turn"),
            writer: WriterRef {
                instance: ProducerRef::new("cn-robot", name),
                link_id: "base".to_owned(),
                process: ProcessId(1),
            },
            access: WriteAccess::OnDemand,
        }
    }

    fn name_of(writer: Option<WriterRef>) -> Option<String> {
        writer.map(|writer| writer.instance.instance_id)
    }

    #[test]
    fn a_writer_that_was_read_is_no_change() {
        let (turns, turn) = watch::channel(None);
        let mut watch = WriterWatch::new(turn, None);
        turns.send_replace(Some(turn_of("headset", 1)));
        assert_eq!(name_of(watch.writer()).as_deref(), Some("headset"));
        assert_eq!(watch.changed().now_or_never(), None);

        turns.send_replace(Some(turn_of("headset", 2)));
        let next = watch.changed().now_or_never().expect("the next turn");
        assert_eq!(name_of(next).as_deref(), Some("headset"));
        turns.send_replace(None);
        assert_eq!(watch.changed().now_or_never(), Some(None));
        assert_eq!(watch.changed().now_or_never(), None);
    }

    #[test]
    fn a_link_that_was_read_is_no_change() {
        let (links, linked) = watch::channel(false);
        let mut watch = LinkWatch::new(linked);
        links.send_replace(true);
        assert!(watch.is_linked());
        assert_eq!(watch.changed().now_or_never(), None);
        links.send_replace(false);
        assert_eq!(watch.changed().now_or_never(), Some(false));
    }
}
