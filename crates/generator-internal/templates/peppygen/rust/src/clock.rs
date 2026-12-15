//! Pre-bound clock for the generated peppygen module.
//!
//! Wraps `peppylib::clock::for_node`: `init` answers the instance's clock
//! handle and binds the module's `now_ns` and `now` to it, so code that only
//! stamps messages reads the time with a single call:
//!
//! ```ignore
//! async fn run(node_runner: &peppygen::NodeRunner) -> peppygen::Result<()> {
//!     let clock = peppygen::clock::init(node_runner).await?;
//!     let stamp_ns = peppygen::clock::now_ns()?;
//!     let stamp = peppygen::clock::now()?;
//!     let mut steps = clock.steps(std::time::Duration::from_millis(10))?;
//!     let step = steps.next_step().await;
//!     Ok(())
//! }
//! ```
//!
//! The clock's types are re-exported here, so a node names them as
//! `peppygen::clock::PeppyClock` and its siblings.
//!
//! `init` must run before any `now_ns` or `now` call. Each call answers a
//! handle of its own on the node's one clock and binds the module to that
//! node, so it is safe to call from both top-level setup and the helpers
//! that need a handle. Initializing a different node rebinds, which is how
//! consecutive test-harness boots in one process each read their own clock;
//! the harness serializes boots, so a rebind never races a live node.

use std::sync::{PoisonError, RwLock};
use std::time::SystemTime;

use peppylib::clock;
pub use peppylib::clock::{Elapsed, PeppyClock, Step, Steps, ZeroPeriod};
use peppylib::runtime::NodeRunner;
use peppylib::{PeppyError, PeppyResult};

/// The clock `now_ns` and `now` read: the one the newest `init` bound.
static CLOCK: RwLock<Option<PeppyClock>> = RwLock::new(None);

/// Answers the clock of `node_runner`, reading whichever clock the instance
/// is bound to, and binds `now_ns` and `now` to it.
///
/// A wall instance reads its machine's clock. A consumer of a simulated
/// domain reads the ticks its node's one subscription to that domain
/// delivers, so the first `now_ns` call after a tick is delivered returns
/// immediately. The instance publishing a domain reads back the instant it
/// last committed.
pub async fn init(node_runner: &NodeRunner) -> PeppyResult<PeppyClock> {
    let bound = clock::for_node(node_runner).await?;
    *CLOCK.write().unwrap_or_else(PoisonError::into_inner) = Some(bound.clone());
    Ok(bound)
}

/// Read the current time in nanoseconds since the Unix epoch, on the clock
/// this instance is bound to.
///
/// An unbound module names `init` as the call to add. Once bound, a consumer
/// that has seen no tick of its domain and a publisher that has committed no
/// instant both return `Err(PeppyError::ClockNotReady)`, which points at the
/// domain's publisher.
pub fn now_ns() -> PeppyResult<u64> {
    read_bound_clock(PeppyClock::now_ns)
}

/// [`now_ns`] as the type a message's stamp is read and aged in: the instant
/// this instance stamps its messages with, with the same errors.
pub fn now() -> PeppyResult<SystemTime> {
    read_bound_clock(PeppyClock::now)
}

fn read_bound_clock<T>(read: impl FnOnce(&PeppyClock) -> PeppyResult<T>) -> PeppyResult<T> {
    match &*CLOCK.read().unwrap_or_else(PoisonError::into_inner) {
        Some(bound_clock) => read(bound_clock),
        None => Err(PeppyError::Node(
            "peppygen::clock::init(&node_runner).await? must run before now_ns or now".into(),
        )),
    }
}
