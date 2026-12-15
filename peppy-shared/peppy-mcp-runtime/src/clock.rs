//! The injected time source behind freshness and update-rate policies and
//! the call record's timestamps.

use std::fmt;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// One reading of a [`Clock`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    /// A count that never runs backwards.
    pub nanos: u64,
    /// How often the source's time stepped back, as a simulation that resets
    /// steps it.
    pub steps_back: u64,
}

impl Reading {
    /// The nanoseconds passed since `earlier`, or `None` when the source's
    /// time stepped back in between.
    pub(crate) fn nanos_since(self, earlier: Self) -> Option<u64> {
        (self.steps_back == earlier.steps_back).then(|| self.nanos.saturating_sub(earlier.nanos))
    }
}

/// A time source. The freshness and update-rate policies only compare
/// differences between readings, so for them the count may start anywhere:
/// the wall clock, a node's sim-time-aware clock, or a test counter. The call
/// record renders the readings of its wall clock as dates, so that clock
/// counts nanoseconds since the Unix epoch.
#[derive(Clone)]
pub struct Clock {
    now: Arc<dyn Fn() -> Reading + Send + Sync>,
}

impl Clock {
    /// Wraps a reading, such as the host's sim-time-aware clock's.
    pub fn from_fn(now: impl Fn() -> Reading + Send + Sync + 'static) -> Self {
        Self { now: Arc::new(now) }
    }

    /// The host wall clock, as nanoseconds since the Unix epoch.
    pub fn wall() -> Self {
        Self::from_fn(|| {
            let since_epoch = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            Reading {
                nanos: peppy_config_model::duration::saturating_nanos(since_epoch),
                steps_back: 0,
            }
        })
    }

    pub fn now(&self) -> Reading {
        (self.now)()
    }
}

impl fmt::Debug for Clock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Clock").finish_non_exhaustive()
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::{Clock, Reading};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A millisecond in the nanoseconds a clock counts.
    pub(crate) const MS: u64 = 1_000_000;

    /// A clock the test advances by hand.
    pub(crate) fn manual_clock() -> (Clock, Arc<AtomicU64>) {
        let (clock, nanos, _steps_back) = manual_clock_that_steps_back();
        (clock, nanos)
    }

    /// A clock the test advances and steps back by hand, with its count of
    /// nanoseconds and its count of steps back.
    pub(crate) fn manual_clock_that_steps_back() -> (Clock, Arc<AtomicU64>, Arc<AtomicU64>) {
        let nanos = Arc::new(AtomicU64::new(0));
        let steps_back = Arc::new(AtomicU64::new(0));
        let (nanos_read, steps_back_read) = (Arc::clone(&nanos), Arc::clone(&steps_back));
        let clock = Clock::from_fn(move || Reading {
            nanos: nanos_read.load(Ordering::SeqCst),
            steps_back: steps_back_read.load(Ordering::SeqCst),
        });
        (clock, nanos, steps_back)
    }
}
