//! The state of one endpoint, as a process that does not run the device knows
//! it.

use super::book::WriteEpoch;
use super::daemon::{DeviceDaemon, EndpointNews, News};
use super::watch::WriterWatch;
use crate::error::{Error, Result};
use crate::runtime::{TaskHandle, spawn};
use config::write_access::{ContractEndpoint, EndpointState, TurnId, WriteTurn, WriterRef};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::watch;

/// How long a follower waits for news before it asks the daemon of the device.
/// A notice that was lost is made up for after this time at the latest.
const ASK_PERIOD: Duration = Duration::from_secs(5);

/// Follows who writes to one endpoint. The daemon of the device tells each
/// change, and the follower asks it when it starts, when it meets a turn that
/// it does not know and when that daemon comes back. Clones share one
/// follower, which ends with the last of them.
#[derive(Debug, Clone)]
pub struct WriteFollow {
    follower: Arc<Follower>,
}

#[derive(Debug)]
struct Follower {
    shared: Arc<Shared>,
    task: TaskHandle<()>,
}

/// A follower that ends when nothing else holds it.
#[derive(Debug)]
pub(super) struct WeakFollow(Weak<Follower>);

impl WeakFollow {
    pub(super) fn upgrade(&self) -> Option<WriteFollow> {
        self.0.upgrade().map(|follower| WriteFollow { follower })
    }
}

impl Drop for Follower {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug)]
struct Shared {
    endpoint: ContractEndpoint,
    known: watch::Sender<Known>,
    /// How often the daemon was to be asked.
    asked: watch::Sender<u64>,
    /// The turn of the known state, for those that wait for a change of it.
    turn: watch::Sender<Option<WriteTurn>>,
}

/// What the follower knows.
#[derive(Debug, Default)]
struct Known {
    state: Option<EndpointState>,
    /// The latest turn that the follower has an answer about: every turn up
    /// to it that is not the one of `state` ended.
    latest: Option<TurnId>,
    /// Repeated commands from another range share one answer without
    /// advancing the last turn of the live daemon.
    refused_other_epoch: Option<TurnId>,
    /// The request of [`Shared::asked`] that the last call to the daemon
    /// covers.
    covered: u64,
    /// Whether the last call to the daemon got an answer.
    answered: bool,
}

/// What a follower knows about the turn of one command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    Active,
    Ended,
    /// The daemon of the device has to say.
    Unknown,
}

impl Known {
    fn standing(&self, turn: TurnId) -> Standing {
        if self.state.as_ref().and_then(EndpointState::turn_id) == Some(turn) {
            return Standing::Active;
        }
        if self.latest >= Some(turn) || self.refused_other_epoch == Some(turn) {
            Standing::Ended
        } else {
            Standing::Unknown
        }
    }

    /// Takes a state that the daemon told unasked. Answers whether the daemon
    /// has to be asked to confirm a change of daemon.
    fn hear(&mut self, state: EndpointState) -> bool {
        let Some(held) = &self.state else {
            return true;
        };
        if held.epoch != state.epoch {
            return true;
        }
        if held.sequence < state.sequence {
            self.replace(state);
        }
        false
    }

    fn version(&self) -> Option<(u64, u64)> {
        self.state.as_ref().map(|held| (held.epoch, held.sequence))
    }

    /// A fresh query can confirm a reset of the device's data directory.
    /// A response overtaken by a grant cannot move the follower back.
    fn confirm(&mut self, at_request: Option<(u64, u64)>, state: EndpointState) {
        if self.version() == at_request || self.version() < Some((state.epoch, state.sequence)) {
            self.replace(state);
        }
    }

    fn replace(&mut self, state: EndpointState) {
        if self
            .state
            .as_ref()
            .is_some_and(|held| held.epoch != state.epoch || held.sequence > state.sequence)
        {
            self.refused_other_epoch = None;
            self.latest = state.turn_id();
        } else {
            self.latest = self.latest.max(state.turn_id());
        }
        self.state = Some(state);
    }
}

impl Shared {
    /// The turn changes under the lock of `known`: whoever sees a new `known`
    /// finds its turn, and of two updates at once the later one gives it.
    fn update(&self, change: impl FnOnce(&mut Known)) {
        self.known.send_modify(|known| {
            change(known);
            let turn = known.state.as_ref().and_then(|state| state.turn.clone());
            self.turn.send_if_modified(|held| {
                let changed = *held != turn;
                *held = turn;
                changed
            });
        });
    }

    fn ask(&self) -> u64 {
        let mut request = 0;
        self.asked.send_modify(|asked| {
            *asked += 1;
            request = *asked;
        });
        request
    }
}

impl WriteFollow {
    pub(super) fn start(
        endpoint: ContractEndpoint,
        daemon: Arc<dyn DeviceDaemon>,
        news: impl EndpointNews,
    ) -> Self {
        let shared = Arc::new(Shared {
            endpoint,
            known: watch::Sender::default(),
            asked: watch::Sender::new(1),
            turn: watch::Sender::new(None),
        });
        let task = spawn(follow(Arc::clone(&shared), daemon, news));
        Self {
            follower: Arc::new(Follower { shared, task }),
        }
    }

    pub(super) fn downgrade(&self) -> WeakFollow {
        WeakFollow(Arc::downgrade(&self.follower))
    }

    /// Who writes to the endpoint and every change of it. Waits until the
    /// daemon of the device was asked once; the error is that it did not
    /// answer.
    pub(crate) async fn watch_writer(&self) -> Result<WriterWatch> {
        if !self.wait_asked().await {
            return Err(Error::WriterUnknown {
                endpoint: self.endpoint().to_string(),
                core_node: self.endpoint().device().core_node.clone(),
            });
        }
        Ok(WriterWatch::new(self.turn(), Some(self.clone())))
    }

    pub fn endpoint(&self) -> &ContractEndpoint {
        &self.follower.shared.endpoint
    }

    /// The turn that holds the endpoint and every change of it.
    pub(super) fn turn(&self) -> watch::Receiver<Option<WriteTurn>> {
        self.follower.shared.turn.subscribe()
    }

    /// Waits until the daemon of the device was asked once. Answers whether
    /// the state is known.
    pub(super) async fn wait_asked(&self) -> bool {
        let mut known = self.follower.shared.known.subscribe();
        match known
            .wait_for(|known| known.state.is_some() || known.covered > 0)
            .await
        {
            Ok(known) => known.state.is_some(),
            Err(_) => false,
        }
    }

    /// Waits until the writer of the endpoint is known and `wanted`. Answers
    /// `false` when the follower ends first.
    pub(super) async fn wait_for_writer(
        &self,
        wanted: impl Fn(Option<&WriterRef>) -> bool,
    ) -> bool {
        let writer = |state: &EndpointState| wanted(state.turn.as_ref().map(|turn| &turn.writer));
        let mut known = self.follower.shared.known.subscribe();
        known
            .wait_for(|known| known.state.as_ref().is_some_and(writer))
            .await
            .is_ok()
    }

    /// Whether `turn` holds the endpoint, for all that is known here.
    pub(super) fn is_active(&self, turn: TurnId) -> bool {
        self.follower.shared.known.borrow().standing(turn) == Standing::Active
    }

    /// Whether a command that came with `turn` is one that the device takes.
    /// Asks the daemon of the device about a turn that is not known here. A
    /// command stays out while that daemon does not answer.
    pub async fn takes(&self, turn: TurnId) -> bool {
        let shared = &self.follower.shared;
        {
            let known = shared.known.borrow();
            match known.standing(turn) {
                Standing::Active => return true,
                Standing::Ended => return false,
                Standing::Unknown if known.covered > 0 && !known.answered => return false,
                Standing::Unknown => {}
            }
        }
        let request = shared.ask();
        let mut known = shared.known.subscribe();
        let Ok(known) = known
            .wait_for(|known| known.standing(turn) != Standing::Unknown || known.covered >= request)
            .await
        else {
            return false;
        };
        let active = known.standing(turn) == Standing::Active;
        let ended = known.answered && known.standing(turn) == Standing::Unknown;
        let version = known.version();
        drop(known);
        if ended {
            shared.update(|known| {
                if known.version() != version {
                    return;
                }
                if known
                    .state
                    .as_ref()
                    .is_some_and(|state| WriteEpoch::contains(state.epoch, turn))
                {
                    known.latest = known.latest.max(Some(turn));
                } else {
                    known.refused_other_epoch = Some(turn);
                }
            });
        }
        active
    }

    /// A grant can arrive after a later turn. Only a fresh query can confirm
    /// that the device has restarted with a smaller range.
    pub(super) fn learn(&self, state: EndpointState) -> bool {
        let mut learned = false;
        self.follower.shared.update(|known| {
            if known.version() <= Some((state.epoch, state.sequence)) {
                known.replace(state);
                learned = true;
            }
        });
        learned
    }

    pub(super) async fn refresh(&self, daemon: &dyn DeviceDaemon) -> Result<()> {
        let shared = &self.follower.shared;
        let at_request = shared.known.borrow().version();
        let state = daemon.state(&shared.endpoint).await?;
        shared.update(|known| known.confirm(at_request, state));
        Ok(())
    }
}

/// Keeps what is known converged with the daemon of the device, until the last
/// handle of the follower is gone.
async fn follow(shared: Arc<Shared>, daemon: Arc<dyn DeviceDaemon>, mut news: impl EndpointNews) {
    let mut asked = shared.asked.subscribe();
    loop {
        let request = *asked.borrow_and_update();
        let at_request = shared.known.borrow().version();
        let answer = daemon.state(&shared.endpoint).await;
        if let Err(error) = &answer {
            tracing::debug!("who writes to {} is not known: {error}", shared.endpoint);
        }
        shared.update(|known| {
            known.covered = request;
            known.answered = answer.is_ok();
            if let Ok(state) = answer {
                known.confirm(at_request, state);
            }
        });
        loop {
            tokio::select! {
                heard = news.next() => match heard {
                    Some(News::Changed(state)) => {
                        let mut ask = false;
                        shared.update(|known| ask = known.hear(*state));
                        if ask {
                            break;
                        }
                    }
                    Some(News::DaemonPresent) => break,
                    None => return,
                },
                changed = asked.changed() => match changed {
                    Ok(()) => break,
                    Err(_) => return,
                },
                () = tokio::time::sleep(ASK_PERIOD) => break,
            }
        }
    }
}
