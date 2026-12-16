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
//! `init` must run before any `now_ns` or `now` call, and each call answers a
//! handle of its own. Initializing a different node rebinds the module. The
//! rules of the clock: <https://docs.peppy.bot/advanced_guides/system_clock/>.

use std::sync::{PoisonError, RwLock};
use std::time::SystemTime;

use peppylib::clock;
pub use peppylib::clock::{Elapsed, PeppyClock, Step, Steps, ZeroPeriod};
use peppylib::runtime::NodeRunner;
use peppylib::{PeppyError, PeppyResult};

/// The clock `now_ns` and `now` read: the one the newest `init` bound.
static CLOCK: RwLock<Option<PeppyClock>> = RwLock::new(None);

/// Answers the clock of `node_runner` and binds `now_ns` and `now` to it.
pub async fn init(node_runner: &NodeRunner) -> PeppyResult<PeppyClock> {
    let bound = clock::for_node(node_runner).await?;
    *CLOCK.write().unwrap_or_else(PoisonError::into_inner) = Some(bound.clone());
    Ok(bound)
}

/// The current time in nanoseconds since the Unix epoch, or
/// `Err(PeppyError::ClockNotReady)` before a simulated domain's first tick.
pub fn now_ns() -> PeppyResult<u64> {
    read_bound_clock(PeppyClock::now_ns)
}

/// [`now_ns`] as the type of a message's stamp.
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
