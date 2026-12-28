//! The turn that a device holds for one contract it implements.

use config::write_access::{TurnId, WriteState, WriteTurn, WriterRef};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::watch;

/// Decides which commands of one implemented contract take effect. The daemon
/// of the device installs each turn and each end of a turn; clones share one
/// gate.
#[derive(Debug, Clone)]
pub struct WriteGate {
    shared: Arc<Shared>,
}

#[derive(Debug)]
struct Shared {
    state: Mutex<GateState>,
    /// The turn whose commands the gate takes, for those that wait for a
    /// change of it.
    active: watch::Sender<Option<WriteTurn>>,
    /// Bumped each time the last permit of a turn is dropped.
    drained: watch::Sender<u64>,
}

#[derive(Debug, Default)]
struct GateState {
    /// The state the daemon installed last.
    installed: Option<WriteState>,
    active: Option<TurnId>,
    /// The commands that the device code applies now, by turn.
    applying: HashMap<TurnId, usize>,
}

impl GateState {
    fn applies_other_than(&self, turn: Option<TurnId>) -> bool {
        self.applying.keys().any(|applying| Some(*applying) != turn)
    }
}

impl Default for WriteGate {
    fn default() -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::default(),
                active: watch::Sender::new(None),
                drained: watch::Sender::new(0),
            }),
        }
    }
}

impl WriteGate {
    /// Replaces the turn of the endpoint with the one of `state`. The turn
    /// before it ends at once; the call returns when the last command of it
    /// that the device code was applying is done, and the commands of the new
    /// turn are taken from then on. Answers `false` for a state that a newer
    /// one has replaced.
    pub async fn install(&self, state: WriteState) -> bool {
        let mut drained = self.shared.drained.subscribe();
        let turn = state.turn_id();
        {
            let mut held = self.lock();
            if held.installed.as_ref().is_some_and(|installed| {
                (installed.epoch, installed.sequence) > (state.epoch, state.sequence)
            }) {
                return false;
            }
            held.installed = Some(state.clone());
            if held.active != turn {
                held.active = None;
                self.shared
                    .active
                    .send_if_modified(|active| active.take().is_some());
            }
        }
        loop {
            drained.borrow_and_update();
            {
                let mut held = self.lock();
                if held.installed.as_ref() != Some(&state) {
                    return false;
                }
                if !held.applies_other_than(turn) {
                    held.active = turn;
                    self.shared.active.send_if_modified(|active| {
                        let changed = *active != state.turn;
                        active.clone_from(&state.turn);
                        changed
                    });
                    return true;
                }
            }
            if drained.changed().await.is_err() {
                return false;
            }
        }
    }

    /// The turn that a command came with, or `None` when it is not the active
    /// one, so that the command is dropped.
    pub fn take(&self, turn: Option<TurnId>) -> Option<Turn> {
        let id = turn?;
        let active = self.shared.active.borrow();
        let turn = active.as_ref().filter(|active| active.id == id)?.clone();
        Some(Turn {
            gate: self.clone(),
            turn,
        })
    }

    /// The writer whose commands the device takes, or `None` when no writer
    /// has a turn.
    pub fn writer(&self) -> Option<WriterRef> {
        self.shared
            .active
            .borrow()
            .as_ref()
            .map(|turn| turn.writer.clone())
    }

    /// The active turn and every change of it.
    pub fn watch(&self) -> watch::Receiver<Option<WriteTurn>> {
        self.shared.active.subscribe()
    }

    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// The turn that a command came with. The device code keeps it with the
/// command for as long as the command can still have an effect.
#[derive(Debug, Clone)]
pub struct Turn {
    gate: WriteGate,
    turn: WriteTurn,
}

impl Turn {
    pub fn id(&self) -> TurnId {
        self.turn.id
    }

    pub fn writer(&self) -> &WriterRef {
        &self.turn.writer
    }

    /// Whether the commands of the turn still take effect. A turn that ended
    /// never becomes active again.
    pub fn is_active(&self) -> bool {
        self.gate.lock().active == Some(self.turn.id)
    }

    /// Starts to apply a command of the turn, or answers `None` when the turn
    /// ended and the command must have no effect. The end of the turn waits
    /// for the permit to be dropped, so keep it for the change itself and no
    /// longer.
    #[must_use = "the command may be applied only while the permit is held"]
    pub fn try_apply(&self) -> Option<TurnPermit> {
        let mut held = self.gate.lock();
        if held.active != Some(self.turn.id) {
            return None;
        }
        *held.applying.entry(self.turn.id).or_default() += 1;
        Some(TurnPermit {
            gate: self.gate.clone(),
            turn: self.turn.id,
        })
    }
}

impl PartialEq for Turn {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.gate.shared, &other.gate.shared) && self.turn.id == other.turn.id
    }
}

impl Eq for Turn {}

/// The right to apply one command, for as long as it is held.
#[derive(Debug)]
pub struct TurnPermit {
    gate: WriteGate,
    turn: TurnId,
}

impl Drop for TurnPermit {
    fn drop(&mut self) {
        let mut held = self.gate.lock();
        let Some(open) = held.applying.get_mut(&self.turn) else {
            return;
        };
        *open -= 1;
        if *open == 0 {
            held.applying.remove(&self.turn);
            self.gate
                .shared
                .drained
                .send_modify(|drained| *drained = drained.wrapping_add(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::node::WriteAccess;
    use config::runtime::ProducerRef;
    use config::write_access::ProcessId;
    use futures::FutureExt;

    fn turn(id: u64) -> TurnId {
        TurnId::new(id).expect("a turn")
    }

    fn state(sequence: u64, holder: Option<u64>) -> WriteState {
        WriteState {
            epoch: 1,
            sequence,
            turn: holder.map(|id| WriteTurn {
                id: turn(id),
                writer: WriterRef {
                    instance: ProducerRef::new("cn", format!("writer_{id}")),
                    link_id: "base".to_owned(),
                    process: ProcessId(id),
                },
                access: WriteAccess::OnDemand,
            }),
        }
    }

    #[tokio::test]
    async fn only_the_active_turn_is_taken() {
        let gate = WriteGate::default();
        assert_eq!(gate.take(Some(turn(5))), None);
        assert_eq!(gate.take(None), None);

        assert!(gate.install(state(1, Some(5))).await);
        assert_eq!(gate.take(Some(turn(5))).expect("active").id(), turn(5));
        assert_eq!(gate.take(Some(turn(4))), None);
        assert_eq!(gate.take(Some(turn(6))), None);
        assert_eq!(gate.take(None), None);
        assert_eq!(
            gate.writer().expect("a writer").instance.instance_id,
            "writer_5"
        );
    }

    #[tokio::test]
    async fn a_command_that_waits_when_its_turn_ends_is_never_applied() {
        let gate = WriteGate::default();
        gate.install(state(1, Some(5))).await;
        let waiting = gate.take(Some(turn(5))).expect("active");
        assert!(waiting.is_active());

        gate.install(state(2, None)).await;
        assert!(!waiting.is_active());
        assert!(waiting.try_apply().is_none());

        gate.install(state(3, Some(6))).await;
        assert!(!waiting.is_active());
        assert!(waiting.try_apply().is_none());
    }

    #[tokio::test]
    async fn the_end_of_a_turn_waits_for_the_commands_that_are_being_applied() {
        let gate = WriteGate::default();
        gate.install(state(1, Some(5))).await;
        let old = gate.take(Some(turn(5))).expect("active");
        let first = old.try_apply().expect("active");
        let second = old.try_apply().expect("active");

        let mut next = Box::pin(gate.install(state(2, Some(6))));
        assert_eq!(next.as_mut().now_or_never(), None);
        assert!(!old.is_active());
        assert!(old.try_apply().is_none());
        assert_eq!(
            gate.take(Some(turn(6))),
            None,
            "not before the old turn ended"
        );
        assert_eq!(gate.writer(), None);

        drop(first);
        assert_eq!(next.as_mut().now_or_never(), None);
        drop(second);
        assert!(next.await);
        assert!(gate.take(Some(turn(6))).is_some());
    }

    #[tokio::test]
    async fn an_older_state_changes_nothing() {
        let gate = WriteGate::default();
        gate.install(state(4, Some(6))).await;
        assert!(!gate.install(state(3, Some(5))).await);
        assert!(gate.take(Some(turn(6))).is_some());
        assert!(
            gate.install(state(4, Some(6))).await,
            "a repeat is confirmed again"
        );
        assert!(gate.take(Some(turn(6))).is_some());
    }

    #[tokio::test]
    async fn an_install_that_a_newer_one_overtakes_is_not_confirmed() {
        let gate = WriteGate::default();
        gate.install(state(1, Some(5))).await;
        let permit = gate
            .take(Some(turn(5)))
            .and_then(|old| old.try_apply())
            .expect("active");
        let mut overtaken = Box::pin(gate.install(state(2, Some(6))));
        assert_eq!(overtaken.as_mut().now_or_never(), None);
        let mut newest = Box::pin(gate.install(state(3, None)));
        assert_eq!(newest.as_mut().now_or_never(), None);
        drop(permit);
        assert!(!overtaken.await);
        assert!(newest.await);
        assert_eq!(gate.writer(), None);
    }

    #[tokio::test]
    async fn followers_of_the_gate_see_each_change_of_the_writer() {
        let gate = WriteGate::default();
        let mut watch = gate.watch();
        gate.install(state(1, Some(5))).await;
        assert!(watch.has_changed().unwrap());
        assert_eq!(
            watch.borrow_and_update().as_ref().map(|t| t.id),
            Some(turn(5))
        );
        gate.install(state(2, None)).await;
        assert!(watch.has_changed().unwrap());
        assert_eq!(*watch.borrow_and_update(), None);
        gate.install(state(3, None)).await;
        assert!(!watch.has_changed().unwrap());
    }
}
