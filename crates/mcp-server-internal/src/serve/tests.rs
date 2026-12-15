//! The clock the policies of a server read.

use super::policy_clock;
use peppylib::clock::PeppyClock;
use std::time::Duration;

const SECOND_NS: u64 = 1_000_000_000;

#[tokio::test(start_paused = true)]
async fn the_policy_clock_counts_the_monotonic_time_passed_since_it_was_built() {
    let clock = policy_clock(PeppyClock::wall());
    assert_eq!(clock.now_nanos(), 0);
    tokio::time::advance(Duration::from_secs(5)).await;
    assert_eq!(clock.now_nanos(), 5 * SECOND_NS);
}

#[tokio::test(start_paused = true)]
async fn the_policy_clock_never_runs_backwards() {
    let clock = policy_clock(PeppyClock::wall());
    let mut previous = clock.now_nanos();
    for advance_ms in [0, 1, 0, 250, 0, 1_000] {
        tokio::time::advance(Duration::from_millis(advance_ms)).await;
        let reading = clock.now_nanos();
        assert!(reading >= previous, "{reading} ns after {previous} ns");
        previous = reading;
    }
    assert_eq!(previous, 1_251_000_000);
}
