//! Goal-admission concurrency gate shared by the built-in single-goal actions
//! (`node_add`, `node_build`, `node_run`, the stack actions, `repo_refresh`),
//! the read/write gate the whole stack is changed under, and how a refusal
//! that waits for a start names an instance whose restart is starting.
//!
//! Each of those actions allows only one in-flight task at a time and rejects
//! concurrent goals with `"action already in progress (times out in Xs)"`.
//! `node_add`, `node_build`, `node_run` and the stack changes give that
//! refusal the failure kind `busy`, as the refusals of the read/write gate
//! ([`StackBusy`]) are: their goals hold the stack.
//! `node_add` and `node_build` additionally support `--force`, which cancels
//! the in-flight task before admitting the new one. On force, `try_admit`
//! signals the old task's cancel token and hands its `JoinHandle` back to the
//! caller (see [`Admission::Admitted::superseded`]); the caller decides whether
//! to `abort()` it (`node_add`, which overwrites the entity) or `await` its
//! cooperative teardown (`node_build`, which reuses the staged working dir).
//! Actions without force simply never pass `force = true`.
//!
//! All gate state lives behind a single `parking_lot::Mutex`, so admission
//! decisions never await. The gate does not retain the completed goal's
//! context: the work task calls [`peppylib::messaging::GoalContext::complete`]
//! and drops the context, and the SDK keeps the result fetchable for its
//! retention grace, which comfortably covers the client's immediate single
//! fetch.
//!
//! ## Concurrency model
//!
//! Admission ([`try_admit`](ConcurrencyGate::try_admit)), the pre-spawn release
//! ([`clear_running`](ConcurrencyGate::clear_running)), and task registration
//! ([`set_task`](ConcurrencyGate::set_task)) all run on the action's single
//! accept loop (`run_action_loop`), which handles one goal to completion before
//! pulling the next, so they never race one another; the slot they touch can
//! only be the goal currently being handled. The one gate access that *is*
//! concurrent is the in-flight work task freeing its slot when it finishes.
//!
//! A `--force` goal supersedes that task and admits a replacement while the
//! superseded task is still winding down (whether it is later `abort()`ed or
//! awaited to cooperative completion), so a naive release could clear the
//! *replacement's* slot and break the single-goal invariant. Each admission
//! therefore carries a monotonic `generation`: the work task holds a
//! [`GoalSlotGuard`] for its generation, and the guard's drop frees the slot
//! only while that generation is still current. A superseded task's release is
//! thus a safe no-op.

#![cfg_attr(
    not(any(test, feature = "test-support")),
    expect(
        unreachable_pub,
        reason = "the `test-support` feature exports items of this module"
    )
)]

use crate::services::action_loop::GoalEnding;
use crate::services::response::failure;
use config::runtime::Name;
use core_node_api::DaemonFailureKind;
use core_node_api::encoding::CopyChange;
use parking_lot::Mutex;
use peppylib::messaging::{Failure, GoalContext};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Bounded wait for a gate-cancelled task's cooperative teardown after its
/// `CancellationToken` has been signaled, for a task that stops no instance:
///
/// - `services/node/builder.rs` on a `--force` `node_build`: after `try_admit`
///   signals the displaced build's token, it awaits the superseded handle for
///   up to this long so the old build SIGKILLs + reaps its child and rolls the
///   entity back to `Added` before the new build starts.
/// - `services/node/builder.rs` on a `stack reset`: [`finish_on_reset`] gives
///   the cancelled build this long, since its cleanup kills its own build
///   command at once.
/// - [`reset_drain_budget`] on a `stack reset`: the reset cancels every
///   admitted goal and gives each at least this long to finish its own cleanup.
///
/// A start gives up its instance within `start_give_up_budget` instead, and
/// the run phase of a launch (`services/stack/launch/phases.rs`) waits that
/// long on an idle or max timeout.
///
/// On expiry each of them drops the future it awaits and reports a transient
/// or timeout failure rather than wedging.
pub(crate) const COOPERATIVE_TEARDOWN_BUDGET: Duration = Duration::from_secs(30);

/// How long a stack reset gives each admitted goal to finish its own cleanup
/// after it cancels the goal: [`COOPERATIVE_TEARDOWN_BUDGET`], or the time a
/// start takes to give up its instance when that is longer. A start that the
/// reset cancels after the instance answered ready stops it through its
/// shutdown request and the grace, so the instance's shutdown hooks run before
/// the reset tears the stack down.
pub(crate) fn reset_drain_budget(shutdown_grace: Duration) -> Duration {
    COOPERATIVE_TEARDOWN_BUDGET.max(super::run::start_give_up_budget(shutdown_grace))
}

/// Outcome of [`ConcurrencyGate::try_admit`].
pub(crate) enum Admission {
    /// The new goal was admitted; the gate clock has been started. The
    /// `generation` identifies this admission; the work task hands it to its
    /// [`GoalSlotGuard`] so the slot is freed only while this admission is still
    /// the current one (a later `--force` goal bumps the generation).
    Admitted {
        generation: u64,
        /// The task this admission force-displaced, if any. Its cancel token has
        /// already been signaled inside `try_admit`; the caller awaits this
        /// handle (bounded) so the old task's cooperative teardown (SIGKILL +
        /// reap the build child, roll the entity back to `Added`, re-attach the
        /// working dir) finishes before the new build starts. `None` on a cold
        /// admission (nothing was running).
        superseded: Option<JoinHandle<()>>,
    },
    /// A goal is already in flight and force was not requested.
    AlreadyRunning { remaining_secs: u64 },
}

/// Timing for the in-flight goal, used to report `remaining_secs` on rejection.
struct RunningInfo {
    started_at: Instant,
    timeout_secs: u64,
}

#[derive(Default)]
struct GateState {
    /// `Some` while a goal is in flight (drives admission decisions).
    running: Option<RunningInfo>,
    /// Handle to the in-flight task and its cancellation token. Only populated
    /// by handlers that support `--force`; others leave them `None`.
    running_task: Option<JoinHandle<()>>,
    cancel_token: Option<CancellationToken>,
    /// Bumped on every admission. The in-flight work task captures the
    /// generation it was admitted under; its [`GoalSlotGuard`] clears the slot
    /// only while the generation still matches, so a task that was
    /// force-superseded can never clobber the slot the `--force` goal installed.
    generation: u64,
}

impl GateState {
    /// Clears the running slot and any stored task handle/token.
    fn clear(&mut self) {
        self.running = None;
        self.running_task = None;
        self.cancel_token = None;
    }
}

/// Single-task admission gate. Cheap to clone (`Arc` inside).
#[derive(Clone, Default)]
pub(crate) struct ConcurrencyGate {
    state: Arc<Mutex<GateState>>,
}

impl ConcurrencyGate {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Admits a new goal, starting the gate clock and returning the admission's
    /// generation. When a goal is already in flight and `force` is true, the
    /// previous task's cancel token is signaled and its `JoinHandle` is *handed
    /// back* in [`Admission::Admitted::superseded`]; it is deliberately NOT
    /// aborted, because `JoinHandle::abort` drops the task future and skips the
    /// cooperative teardown (kill+reap the build child, roll the entity back to
    /// `Added`). The caller awaits the returned handle (bounded) so that
    /// teardown completes before the new build starts. Otherwise the in-flight
    /// goal's `remaining_secs` is returned and the gate is left unchanged so the
    /// caller can encode a rejection.
    pub(crate) fn try_admit(&self, timeout_secs: u64, force: bool) -> Admission {
        let mut state = self.state.lock();
        let mut superseded = None;
        if let Some(running) = &state.running {
            if !force {
                let remaining = Duration::from_secs(running.timeout_secs)
                    .saturating_sub(running.started_at.elapsed())
                    .as_secs();
                return Admission::AlreadyRunning {
                    remaining_secs: remaining,
                };
            }
            // Force: signal cancellation so the spawned task runs its cooperative
            // teardown, then hand its handle back to the caller to await. Do NOT
            // abort; that would drop the future and skip the teardown. Bumping
            // the generation below makes the old task's `GoalSlotGuard` drop a
            // no-op, so its eventual release cannot clobber this admission.
            if let Some(token) = state.cancel_token.take() {
                token.cancel();
            }
            superseded = state.running_task.take();
        }
        state.running = Some(RunningInfo {
            started_at: Instant::now(),
            timeout_secs,
        });
        state.running_task = None;
        state.cancel_token = None;
        state.generation = state.generation.wrapping_add(1);
        Admission::Admitted {
            generation: state.generation,
            superseded,
        }
    }

    /// Clears the running slot. Used on the rare failure path where a goal was
    /// admitted but couldn't be started (e.g. log-file creation failed), so a
    /// retry isn't wrongly rejected.
    ///
    /// Unconditional by design: this runs on the sequential accept loop together
    /// with [`try_admit`](Self::try_admit), so no other admission can interleave
    /// between this goal's admission and its `clear_running`; the slot is
    /// necessarily this goal's own. Only the post-spawn release runs
    /// concurrently and needs the generation check; that is [`GoalSlotGuard`].
    pub(crate) fn clear_running(&self) {
        self.state.lock().clear();
    }

    /// Stores the spawned task handle and its cancellation token so a future
    /// `--force` call can cancel and abort it. Like [`clear_running`], this runs
    /// on the sequential accept loop, so the admission cannot have changed since
    /// `try_admit` and the slot is unconditionally this goal's.
    ///
    /// [`clear_running`]: Self::clear_running
    pub(crate) fn set_task(&self, task: JoinHandle<()>, cancel_token: CancellationToken) {
        let mut state = self.state.lock();
        state.running_task = Some(task);
        state.cancel_token = Some(cancel_token);
    }

    /// Builds the running-slot guard for a spawned work task, consuming a gate
    /// clone (the task needs no other gate handle once it holds the guard). The
    /// `generation` must be the one returned by the [`try_admit`](Self::try_admit)
    /// that admitted this task.
    pub(crate) fn into_slot_guard(self, generation: u64) -> GoalSlotGuard {
        GoalSlotGuard {
            gate: self,
            generation,
        }
    }

    /// Frees the running slot, but only while `generation` is still the current
    /// admission. Called solely by [`GoalSlotGuard`] on drop; a stale generation
    /// (a later `--force` goal took over) makes it a no-op so the new owner's
    /// slot is preserved.
    fn release(&self, generation: u64) {
        let mut state = self.state.lock();
        if state.generation == generation {
            state.clear();
        }
    }
}

/// RAII release for a spawned work task: dropping it frees the gate's running
/// slot so the next goal can be admitted, but only while the gate is still on
/// the guard's generation.
///
/// On the normal path the work task releases it explicitly just before
/// ending the goal, via [`release_then_end`](Self::release_then_end): the end
/// is what lets the client observe the goal as done, so the slot must already
/// be free by then. As an RAII guard it also fires on every *other* exit
/// path (an early return, a panic unwinding the task, or a `--force`
/// `JoinHandle::abort` dropping the future), so the gate is never left stuck
/// "in progress" (the failure mode every future goal would then hit with
/// "action already in progress" until the daemon restarts). When a later
/// `--force` goal has already taken over, bumping the generation, the drop is a
/// safe no-op and cannot clobber the new owner's slot: the single-goal
/// invariant the generation protects.
///
/// The work task completes and drops its `GoalContext` separately; the SDK
/// retains the result for its grace window so the client's fetch still resolves.
#[must_use = "the guard frees the gate when dropped; release it via release_then_end or hold it for the task's lifetime"]
pub(crate) struct GoalSlotGuard {
    gate: ConcurrencyGate,
    generation: u64,
}

impl GoalSlotGuard {
    /// Releases this slot, then ends the goal with `ending` (completed,
    /// failed or cancelled), in that order, which is the whole point of
    /// bundling them. Ending the goal closes its feedback stream and publishes
    /// its fetchable ending, so a client draining feedback learns the goal is
    /// done and can fire its next single-goal action the instant the end
    /// returns. Were the slot still held then, that next action would be
    /// refused with `"action already in progress"` for the window until this
    /// task unwound to the guard's end-of-scope drop, a race the client can
    /// win because the end notifies it (in-process) before the task winds
    /// down. Releasing first closes the window.
    ///
    /// The release is generation-checked like any guard drop, so it stays a safe
    /// no-op when a later `--force` goal has already taken over.
    pub(crate) async fn release_then_end(self, goal_ctx: &GoalContext, ending: GoalEnding) {
        // Explicit drop: without it `self` would live until the end of this
        // function (i.e. until after the end), which is exactly the ordering
        // this method exists to avoid.
        drop(self);
        ending.end(goal_ctx).await;
    }
}

impl Drop for GoalSlotGuard {
    fn drop(&mut self) {
        self.gate.release(self.generation);
    }
}

/// The refusal a stack change or a node goal meets while other work holds
/// the stack, by what holds it. The daemon gives it with the failure kind
/// `busy`: the same request can succeed once that work ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackBusy {
    /// A stack change holds it: a launch, build, join, removal or reset, or
    /// a coordinator's change to this daemon's slice.
    Change,
    /// Node goals hold it: a node add, build, run, stop or removal, or a
    /// restart, from its start through the pairs its new process asks for
    /// again.
    NodeGoals,
}

impl std::fmt::Display for StackBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Change => {
                "a stack launch, build, join, removal or reset, or a coordinator's change to this \
                 daemon's slice, is in progress on this daemon; run this again once it ends"
            }
            Self::NodeGoals => {
                "a node add, build, run, stop or removal, or a restart, is in progress on this \
                 daemon; run this again once it ends"
            }
        })
    }
}

impl StackBusy {
    /// The refusal, of the kind `busy`, that the daemon answers with this
    /// text alone.
    pub(crate) fn failure(self) -> Failure {
        failure(DaemonFailureKind::Busy, self)
    }

    /// The refusal, of the kind `busy`, that the daemon `core_node` answers,
    /// naming each restart `admitted_restarts` holds the stack for and the
    /// stop that ends it.
    pub(crate) fn refusal(self, admitted_restarts: &[Name], core_node: &str) -> Failure {
        let Self::NodeGoals = self else {
            return self.failure();
        };
        let text = admitted_restarts
            .iter()
            .fold(self.to_string(), |refusal, instance_id| {
                format!(
                    "{refusal}; the restart of `{instance_id}` holds this daemon, and {}",
                    stop_ends_restart(instance_id, core_node)
                )
            });
        failure(DaemonFailureKind::Busy, text)
    }
}

/// How an instance in its start on the daemon `core_node` is named in a
/// refusal that waits for starts to end: a restart's start with the stop
/// that ends it.
pub(crate) fn starting_instance(instance_id: &Name, restart: bool, core_node: &str) -> String {
    if !restart {
        return format!("`{instance_id}` is starting");
    }
    format!(
        "`{instance_id}` is starting again under its restart policy, and {}",
        stop_ends_restart(instance_id, core_node)
    )
}

/// The stop, aimed at the daemon `core_node`, that ends the restart of
/// `instance_id` and clears the instance.
fn stop_ends_restart(instance_id: &Name, core_node: &str) -> String {
    format!(
        "{} ends it and clears the instance",
        core_node_api::stop_command(instance_id.as_str(), core_node)
    )
}

/// Which work the stack admits at once: one change, or any number of node
/// goals beside each other.
#[derive(Debug, Default)]
pub struct StackState {
    /// Stack changes (a launch, build, join, removal or reset, or a
    /// coordinator's change to this daemon's slice) hold the write guard; node
    /// goals hold read guards to completion.
    mutation: Arc<tokio::sync::RwLock<()>>,
    cancellation: Mutex<CancellationToken>,
    change: Arc<Mutex<StackChange>>,
}

#[derive(Debug, Default)]
struct StackChange {
    generation: u64,
    active: bool,
    copy: Option<CopyChange>,
}

/// One stack change's hold on the stack. Dropping it frees the stack, after
/// it clears the copy change it reported, so `stack list` never reports the
/// change of a hold that ended.
#[must_use = "the stack is free again once the hold is dropped"]
#[derive(Debug)]
pub struct StackHold {
    change: Arc<Mutex<StackChange>>,
    _write: tokio::sync::OwnedRwLockWriteGuard<()>,
}

impl StackHold {
    /// Reports `change` in `stack list` for as long as this hold lasts.
    pub(crate) fn report(&self, change: CopyChange) {
        self.change.lock().copy = Some(change);
    }
}

impl Drop for StackHold {
    fn drop(&mut self) {
        // The fields drop after this body, so the record clears while the
        // write guard still keeps every other change out.
        let mut change = self.change.lock();
        change.copy = None;
        change.active = false;
    }
}

impl StackState {
    pub(crate) fn cancellation(&self) -> CancellationToken {
        self.cancellation.lock().child_token()
    }

    /// Takes the stack for one change, refusing while a change or a node
    /// goal holds it.
    pub fn try_begin_change(&self) -> Result<StackHold, StackBusy> {
        let write = Arc::clone(&self.mutation).try_write_owned().map_err(|_| {
            // Node goals share the stack, so a read admitted now says they
            // hold it; another change holds it alone.
            if self.mutation.try_read().is_ok() {
                StackBusy::NodeGoals
            } else {
                StackBusy::Change
            }
        })?;
        Ok(self.hold(write))
    }

    fn hold(&self, write: tokio::sync::OwnedRwLockWriteGuard<()>) -> StackHold {
        let mut change = self.change.lock();
        change.generation = change.generation.wrapping_add(1);
        change.active = true;
        StackHold {
            change: Arc::clone(&self.change),
            _write: write,
        }
    }

    /// A read spanning several registries must see one stack generation.
    /// The reader yields to a concurrent change without holding up admission.
    pub(crate) fn read_unchanged<T>(&self, read: impl FnOnce() -> T) -> Result<T, StackBusy> {
        let generation = {
            let change = self.change.lock();
            if change.active {
                return Err(StackBusy::Change);
            }
            change.generation
        };
        let value = read();
        if self.change.lock().generation != generation {
            return Err(StackBusy::Change);
        }
        Ok(value)
    }

    /// The join or the removal of a copy that holds the stack now. `None`
    /// while no change holds it, and while a change that is neither holds it.
    pub(crate) fn copy_change(&self) -> Option<CopyChange> {
        self.change.lock().copy.clone()
    }

    /// Admits one node goal beside the others, refusing while a change
    /// holds the stack.
    pub(crate) fn try_admit_node_goal(
        &self,
    ) -> Result<tokio::sync::OwnedRwLockReadGuard<()>, StackBusy> {
        Arc::clone(&self.mutation)
            .try_read_owned()
            .map_err(|_| StackBusy::Change)
    }

    /// Admits one node goal once the change holding the stack ends.
    pub(crate) async fn admit_node_goal_waiting(&self) -> tokio::sync::OwnedRwLockReadGuard<()> {
        Arc::clone(&self.mutation).read_owned().await
    }

    /// Cancels admitted work and drains its guards before the stack is cleared.
    pub(crate) async fn begin_reset(&self) -> StackHold {
        self.cancellation.lock().cancel();
        let guard = Arc::clone(&self.mutation).write_owned().await;
        *self.cancellation.lock() = CancellationToken::new();
        self.hold(guard)
    }
}

/// Runs `work` until a reset cancels it, then gives it `budget`
/// ([`reset_drain_budget`]) to finish its own cleanup before its future is
/// dropped and `failure` is reported. Whatever the work holds releases with
/// the drop.
pub(crate) async fn finish_on_reset<F, T>(
    work: F,
    cancellation: &CancellationToken,
    budget: Duration,
    failure: impl FnOnce() -> T,
) -> T
where
    F: Future<Output = T>,
{
    let mut work = std::pin::pin!(work);
    tokio::select! {
        biased;
        () = cancellation.cancelled() => {
            let _ = tokio::time::timeout(budget, work.as_mut()).await;
            failure()
        }
        result = work.as_mut() => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_node_api::encoding::CopyAction;

    fn is_running(gate: &ConcurrencyGate) -> bool {
        gate.state.lock().running.is_some()
    }

    fn current_generation(gate: &ConcurrencyGate) -> u64 {
        gate.state.lock().generation
    }

    fn admit(gate: &ConcurrencyGate, force: bool) -> u64 {
        match gate.try_admit(60, force) {
            Admission::Admitted { generation, .. } => generation,
            Admission::AlreadyRunning { .. } => panic!("expected admission"),
        }
    }

    #[test]
    fn first_admit_starts_generation_at_one() {
        let gate = ConcurrencyGate::new();
        assert_eq!(admit(&gate, false), 1);
        assert!(is_running(&gate));
    }

    #[test]
    fn rejects_concurrent_goal_without_force() {
        let gate = ConcurrencyGate::new();
        admit(&gate, false);
        match gate.try_admit(60, false) {
            Admission::AlreadyRunning { remaining_secs } => assert!(remaining_secs <= 60),
            Admission::Admitted { .. } => panic!("expected rejection while running"),
        }
    }

    #[test]
    fn force_readmits_and_bumps_generation() {
        let gate = ConcurrencyGate::new();
        let g1 = admit(&gate, false);
        let g2 = admit(&gate, true);
        assert_eq!(g2, g1 + 1);
        assert!(is_running(&gate));
    }

    #[test]
    fn guard_with_current_generation_frees_slot() {
        let gate = ConcurrencyGate::new();
        let generation = admit(&gate, false);
        let guard = gate.clone().into_slot_guard(generation);
        assert!(is_running(&gate));
        drop(guard);
        assert!(!is_running(&gate));
    }

    #[test]
    fn stale_guard_drop_does_not_clobber_newer_admission() {
        // The documented force-clobber race: goal A is admitted, a `--force`
        // goal B takes over (bumping the generation), then A's late release must
        // be a no-op rather than wiping B's freshly installed slot.
        let gate = ConcurrencyGate::new();
        let gen_a = admit(&gate, false);
        let guard_a = gate.clone().into_slot_guard(gen_a);

        let gen_b = admit(&gate, true); // B force-admits over A.
        assert_ne!(gen_a, gen_b);

        drop(guard_a); // A's task finally winds down, after B was admitted.

        assert!(is_running(&gate), "B's slot must survive A's stale release");
        assert_eq!(current_generation(&gate), gen_b);
    }

    #[test]
    fn clear_running_frees_slot() {
        let gate = ConcurrencyGate::new();
        admit(&gate, false);
        gate.clear_running();
        assert!(!is_running(&gate));
    }

    #[test]
    fn next_goal_admits_after_guard_release() {
        let gate = ConcurrencyGate::new();
        let generation = admit(&gate, false);
        drop(gate.clone().into_slot_guard(generation));
        // Slot is free again, so a fresh goal is admitted rather than rejected.
        assert_eq!(admit(&gate, false), generation + 1);
    }

    /// A `--force` admission must hand the displaced task's `JoinHandle` back to
    /// the caller (so it can await cooperative teardown) instead of aborting it.
    /// The token is signaled, so awaiting the returned handle resolves `Ok(())`,
    /// proving the task finished cooperatively rather than being `abort()`ed
    /// (which would make the join return a cancelled `JoinError`).
    #[tokio::test]
    async fn force_supersede_returns_old_handle_without_abort() {
        let gate = ConcurrencyGate::new();

        // Cold admission, then register a real task that runs until its token
        // fires, mirroring how a build handler installs its task via `set_task`.
        let gen_a = admit(&gate, false);
        let token = CancellationToken::new();
        let token_for_task = token.clone();
        let task = tokio::spawn(async move {
            token_for_task.cancelled().await;
        });
        gate.set_task(task, token);

        // Force-admit over it.
        let (gen_b, superseded) = match gate.try_admit(60, true) {
            Admission::Admitted {
                generation,
                superseded,
            } => (generation, superseded),
            Admission::AlreadyRunning { .. } => panic!("force admission must succeed"),
        };
        assert_eq!(gen_b, gen_a + 1, "force admission bumps the generation");
        assert!(is_running(&gate));

        let old_task = superseded.expect("the displaced task must be handed back");
        assert!(
            !old_task.is_finished(),
            "the displaced task must not be aborted by `try_admit`"
        );
        let join = old_task.await;
        assert!(
            join.is_ok(),
            "the displaced task should finish cooperatively after its token was signaled, \
             not be aborted (a cancelled join would be `Err`)"
        );
    }

    #[tokio::test]
    async fn reset_cancels_and_drains_both_node_and_stack_operations() {
        for exclusive in [false, true] {
            let state = Arc::new(StackState::default());
            let cancellation = state.cancellation();
            let (release, released) = tokio::sync::oneshot::channel();
            let worker = if exclusive {
                let guard = state.try_begin_change().unwrap();
                tokio::spawn(async move {
                    let _guard = guard;
                    let _ = released.await;
                })
            } else {
                let guard = state.try_admit_node_goal().unwrap();
                tokio::spawn(async move {
                    let _guard = guard;
                    let _ = released.await;
                })
            };
            let reset_state = Arc::clone(&state);
            let reset = tokio::spawn(async move { reset_state.begin_reset().await });
            cancellation.cancelled().await;
            assert!(!reset.is_finished(), "reset must drain the admitted worker");
            assert_eq!(
                state.try_admit_node_goal().err(),
                Some(StackBusy::Change),
                "new work waits for reset"
            );
            release.send(()).unwrap();
            worker.await.unwrap();
            let reset_guard = reset.await.unwrap();
            assert!(!state.cancellation().is_cancelled());
            assert_eq!(
                state.try_admit_node_goal().err(),
                Some(StackBusy::Change),
                "teardown remains exclusive"
            );
            drop(reset_guard);
            assert!(
                state.try_admit_node_goal().is_ok(),
                "new work is admitted after reset"
            );
            assert!(
                cancellation.is_cancelled(),
                "old workers retain the cancelled generation"
            );
        }
    }

    /// A stack change refuses while a node goal runs, and a node goal or a
    /// second change refuses while a change runs, each naming what holds the
    /// stack.
    #[test]
    fn a_change_and_a_node_goal_exclude_each_other() {
        let state = StackState::default();
        let node_goal = state.try_admit_node_goal().unwrap();
        assert_eq!(state.try_begin_change().err(), Some(StackBusy::NodeGoals));
        drop(node_goal);
        let change = state.try_begin_change().unwrap();
        assert_eq!(state.try_admit_node_goal().err(), Some(StackBusy::Change));
        assert_eq!(state.try_begin_change().err(), Some(StackBusy::Change));
        drop(change);
        let _ = state.try_begin_change().unwrap();
    }

    /// The hold of a join or a removal reports its copy change until the
    /// hold ends, and a hold that reports none leaves no change behind.
    #[test]
    fn a_hold_reports_its_copy_change_until_it_ends() {
        let state = StackState::default();
        let interrupted = state.read_unchanged(|| {
            let _launch = state.try_begin_change().unwrap();
            assert_eq!(state.copy_change(), None);
            assert_eq!(state.read_unchanged(|| ()), Err(StackBusy::Change));
        });
        assert_eq!(interrupted, Err(StackBusy::Change));
        assert_eq!(state.read_unchanged(|| ()), Ok(()));
        let join = state.try_begin_change().unwrap();
        let bravo = CopyChange {
            action: CopyAction::Join,
            name: config::runtime::CopyName::new("bravo").unwrap(),
            option: "so101_sim".to_owned(),
        };
        join.report(bravo.clone());
        assert_eq!(state.copy_change(), Some(bravo));
        drop(join);
        assert_eq!(state.copy_change(), None);
        assert!(state.try_begin_change().is_ok(), "the stack is free again");
    }

    #[tokio::test]
    async fn interrupted_work_finishes_cleanup_before_reporting_failure() {
        let cancellation = CancellationToken::new();
        let work_cancel = cancellation.clone();
        let cleaned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_cleaned = Arc::clone(&cleaned);
        let work = async move {
            work_cancel.cancelled().await;
            worker_cleaned.store(true, std::sync::atomic::Ordering::SeqCst);
            true
        };
        cancellation.cancel();
        assert!(!finish_on_reset(work, &cancellation, COOPERATIVE_TEARDOWN_BUDGET, || false).await);
        assert!(cleaned.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// A reset waits for the cooperative stop of a start it cancels: a
    /// cleanup that outlasts [`COOPERATIVE_TEARDOWN_BUDGET`] but fits the
    /// reset's drain budget ends before the reset goes on.
    #[tokio::test(start_paused = true)]
    async fn a_reset_waits_for_a_cleanup_as_long_as_a_cooperative_stop() {
        let grace = Duration::from_secs(5);
        let stop = crate::services::node::teardown_timeout(grace);
        assert!(stop > COOPERATIVE_TEARDOWN_BUDGET, "the case this covers");

        let cancellation = CancellationToken::new();
        let work_cancel = cancellation.clone();
        let cleaned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_cleaned = Arc::clone(&cleaned);
        let work = async move {
            work_cancel.cancelled().await;
            tokio::time::sleep(stop).await;
            worker_cleaned.store(true, std::sync::atomic::Ordering::SeqCst);
            true
        };
        cancellation.cancel();
        assert!(!finish_on_reset(work, &cancellation, reset_drain_budget(grace), || false).await);
        assert!(cleaned.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// The drain budget of a reset covers the longest give-up of a start,
    /// whatever the shutdown grace, and never falls below the fixed budget.
    #[test]
    fn the_reset_drain_budget_covers_the_give_up_of_a_start() {
        for grace_secs in [1, 5, 30, 120, 600] {
            let grace = Duration::from_secs(grace_secs);
            let budget = reset_drain_budget(grace);
            assert!(budget >= COOPERATIVE_TEARDOWN_BUDGET, "{grace_secs}");
            assert!(
                budget >= crate::services::node::run::start_give_up_budget(grace),
                "{grace_secs}"
            );
            assert!(
                budget >= crate::services::node::teardown_timeout(grace),
                "{grace_secs}"
            );
        }
    }
}
