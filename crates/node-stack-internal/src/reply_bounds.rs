//! How long the daemon waits for the answer to each request it sends a node
//! of the stack or a peer daemon about one, before it gives up on it.

use std::time::Duration;

/// The bound on the answer to each kind of request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplyBounds {
    /// A node's answer to its shutdown request.
    pub shutdown: Duration,
    /// A daemon's acknowledgement of a lifecycle notification. Short: the
    /// receiver only records what already happened, and the notification
    /// runs on lifecycle paths that must not stall behind a slow peer.
    pub notify: Duration,
    /// A node's answer to a `binding_update` delivery, after which it is
    /// abandoned.
    pub binding_update: Duration,
}

impl ReplyBounds {
    /// The bounds of a daemon: every released daemon runs with them, and the
    /// bounds the CLI and a launch's coordinator put on a daemon's work
    /// follow from them.
    pub const DEFAULT: Self = Self {
        shutdown: Duration::from_secs(5),
        notify: Duration::from_secs(10),
        binding_update: Duration::from_secs(5),
    };
}

impl Default for ReplyBounds {
    fn default() -> Self {
        Self::DEFAULT
    }
}
