//! The side of a writer: its turns on one endpoint.

use super::daemon::DeviceDaemon;
use super::follow::WriteFollow;
use crate::error::{Error, Result};
use crate::runtime::CancellationToken;
use config::runtime::ProducerRef;
use config::write_access::{ContractEndpoint, TurnId, WriterRef};
use core_node_api::encoding::WriteAcquireResponse;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::watch;

/// How often an acquire is sent when no answer comes. Each repeat is the same
/// attempt, so the daemon of the device gives one answer to all of them.
const ACQUIRE_TRIES: u32 = 2;

/// The wait after a release that was not confirmed. Each further one doubles
/// it, up to [`MAX_RELEASE_DELAY`].
const FIRST_RELEASE_DELAY: Duration = Duration::from_millis(100);
const MAX_RELEASE_DELAY: Duration = Duration::from_secs(5);

/// The waits between the tries to give something back to a daemon.
#[derive(Debug)]
pub(super) struct ReleaseDelay(Duration);

impl Default for ReleaseDelay {
    fn default() -> Self {
        Self(FIRST_RELEASE_DELAY)
    }
}

impl ReleaseDelay {
    /// Waits before the next try. Answers `false` once the node stops.
    pub(super) async fn wait_unless(&mut self, shutdown: &CancellationToken) -> bool {
        let delay = self.0;
        self.0 = (delay * 2).min(MAX_RELEASE_DELAY);
        tokio::select! {
            () = tokio::time::sleep(delay) => true,
            () = shutdown.cancelled() => false,
        }
    }
}

/// The attempts of one process. They count up over all its endpoints, so the
/// attempts on each one count up too.
#[derive(Debug, Default)]
pub(super) struct AttemptCounter(AtomicU64);

impl AttemptCounter {
    fn next(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed) + 1
    }
}

/// One writer slot of this process, bound to one device.
#[derive(Clone)]
pub struct EndpointWriter {
    writer: WriterRef,
    follow: WriteFollow,
    daemon: Arc<dyn DeviceDaemon>,
    attempts: Arc<AttemptCounter>,
    shutdown: CancellationToken,
}

impl std::fmt::Debug for EndpointWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EndpointWriter")
            .field("writer", &self.writer)
            .field("follow", &self.follow)
            .finish_non_exhaustive()
    }
}

impl EndpointWriter {
    pub(super) fn new(
        writer: WriterRef,
        follow: WriteFollow,
        daemon: Arc<dyn DeviceDaemon>,
        attempts: Arc<AttemptCounter>,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            writer,
            follow,
            daemon,
            attempts,
            shutdown,
        }
    }

    pub fn endpoint(&self) -> &ContractEndpoint {
        self.follow.endpoint()
    }

    /// Asks for the exclusive write access to the device. The answer comes at
    /// once: the access, or a refusal that names the writer that has it. No
    /// request waits for another writer to end.
    ///
    /// Dropping the call lets go of the access, also when it was granted and
    /// the answer is still on its way.
    pub async fn acquire(&self) -> Result<WriteGrant> {
        let claim = Claim {
            endpoint: self.endpoint().clone(),
            writer: self.writer.clone(),
            attempt: self.attempts.next(),
            daemon: Arc::clone(&self.daemon),
            shutdown: self.shutdown.clone(),
            runtime: tokio::runtime::Handle::current(),
            held: AtomicBool::new(true),
        };
        let answer = claim.acquire().await?;
        match answer {
            WriteAcquireResponse::Granted(state) => {
                let turn = state
                    .turn
                    .as_ref()
                    .filter(|turn| turn.writer == self.writer)
                    .map(|turn| turn.id)
                    .ok_or_else(|| Error::WriteAccessRefused {
                        endpoint: self.endpoint().to_string(),
                        reason: "the answer names no turn of this writer".to_owned(),
                    })?;
                if !self.follow.learn(state) {
                    self.follow.refresh(self.daemon.as_ref()).await?;
                }
                Ok(WriteGrant {
                    turn,
                    follow: self.follow.clone(),
                    claim,
                })
            }
            WriteAcquireResponse::Held(holder) => {
                claim.forget();
                Err(Error::WriteAccessHeld {
                    endpoint: self.endpoint().to_string(),
                    holder: Box::new(holder),
                })
            }
            WriteAcquireResponse::Refused(reason) => {
                claim.forget();
                Err(Error::WriteAccessRefused {
                    endpoint: self.endpoint().to_string(),
                    reason,
                })
            }
        }
    }

    /// The turn that came with the link of a `while_linked` writer, or `None`
    /// while it has none.
    pub fn linked_turn(&self) -> Option<TurnId> {
        self.follow
            .turn()
            .borrow()
            .as_ref()
            .filter(|turn| turn.writer == self.writer)
            .map(|turn| turn.id)
    }

    /// Waits until the daemon of the device was asked once, so that
    /// [`linked_turn`](Self::linked_turn) no longer answers `None` for the lack
    /// of an answer.
    pub(crate) async fn wait_asked(&self) {
        self.follow.wait_asked().await;
    }

    /// Waits until the link of a `while_linked` writer has its turn. Answers
    /// `false` when the node stops first.
    pub async fn wait_linked(&self) -> bool {
        self.wait_until_linked_is(true).await
    }

    /// Waits until the link of a `while_linked` writer has no turn: its device
    /// ended, or an operator freed it. Answers `false` when the node stops
    /// first.
    pub async fn wait_unlinked(&self) -> bool {
        self.wait_until_linked_is(false).await
    }

    async fn wait_until_linked_is(&self, linked: bool) -> bool {
        let reached = self
            .follow
            .wait_for_writer(|writer| (writer == Some(&self.writer)) == linked);
        tokio::select! {
            reached = reached => reached,
            () = self.shutdown.cancelled() => false,
        }
    }
}

/// One attempt of a writer. Dropping it lets go of whatever the attempt got,
/// and tells the daemon of the device until it confirms.
struct Claim {
    endpoint: ContractEndpoint,
    writer: WriterRef,
    attempt: u64,
    daemon: Arc<dyn DeviceDaemon>,
    shutdown: CancellationToken,
    /// Lets go of the claim, also when a thread of its own drops it.
    runtime: tokio::runtime::Handle,
    held: AtomicBool,
}

impl std::fmt::Debug for Claim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Claim")
            .field("endpoint", &self.endpoint)
            .field("writer", &self.writer)
            .field("attempt", &self.attempt)
            .finish_non_exhaustive()
    }
}

impl Claim {
    async fn acquire(&self) -> Result<WriteAcquireResponse> {
        let mut tries_left = ACQUIRE_TRIES;
        loop {
            tries_left -= 1;
            let answer = self
                .daemon
                .acquire(&self.endpoint, &self.writer, self.attempt)
                .await;
            match answer {
                Err(error) if tries_left > 0 && error.is_no_reply() => {
                    tracing::debug!("no answer on the access to {}: {error}", self.endpoint);
                }
                answer => return answer,
            }
        }
    }

    /// Ends a claim that got nothing, so there is nothing to let go of.
    fn forget(self) {
        self.held.store(false, Ordering::Relaxed);
    }

    /// Starts to let go. The receiver closes once the daemon of the device
    /// confirmed, or once the node stops: the end of the process ends its
    /// turns too.
    fn let_go(&self) -> watch::Receiver<()> {
        let (confirmed, wait) = watch::channel(());
        if !self.held.swap(false, Ordering::Relaxed) {
            return wait;
        }
        let daemon = Arc::clone(&self.daemon);
        let shutdown = self.shutdown.clone();
        let (endpoint, writer, attempt) =
            (self.endpoint.clone(), self.writer.clone(), self.attempt);
        self.runtime.spawn(async move {
            let _confirmed = confirmed;
            let mut delay = ReleaseDelay::default();
            while let Err(error) = daemon.release(&endpoint, &writer, attempt).await {
                tracing::debug!("the release of {endpoint} is not confirmed: {error}");
                if !delay.wait_unless(&shutdown).await {
                    return;
                }
            }
        });
        wait
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.let_go();
    }
}

/// The exclusive write access of this node to one device, from its acquire to
/// its release. It stays with the node for as long as the grant is kept, also
/// while the node sends nothing. Dropping it releases the access.
#[derive(Debug)]
pub struct WriteGrant {
    turn: TurnId,
    follow: WriteFollow,
    claim: Claim,
}

impl WriteGrant {
    pub fn device(&self) -> &ProducerRef {
        self.claim.endpoint.device()
    }

    pub fn endpoint(&self) -> &ContractEndpoint {
        &self.claim.endpoint
    }

    /// The writer slot that holds the access.
    pub fn link_id(&self) -> &str {
        &self.claim.writer.link_id
    }

    pub fn turn(&self) -> TurnId {
        self.turn
    }

    /// Whether the device still takes the commands of this grant. An operator
    /// can free the device, and a device that stops ends the grant.
    pub fn is_active(&self) -> bool {
        self.claim.held.load(Ordering::Relaxed) && self.follow.is_active(self.turn)
    }

    /// Waits until the grant ended.
    pub async fn ended(&self) {
        let mut turn = self.follow.turn();
        // An error means that the follower ended, which it does with the last
        // handle of it, and `self` holds one.
        let _ = turn
            .wait_for(|turn| turn.as_ref().map(|turn| turn.id) != Some(self.turn))
            .await;
    }

    /// Lets go of the access and waits until the daemon of the device
    /// confirms: no command of this grant can have an effect any more, and
    /// another writer can have the device. The release goes on without the
    /// caller when the call is dropped.
    pub async fn release(self) {
        self.release_shared().await;
    }

    /// [`release`](Self::release) for a grant that more than one holder has:
    /// nothing is published with it any more. Only the first release waits for
    /// the daemon.
    pub async fn release_shared(&self) {
        let mut confirmed = self.claim.let_go();
        // The task that lets go never sends: it closes the channel when it is
        // done.
        let _ = confirmed.changed().await;
    }
}
