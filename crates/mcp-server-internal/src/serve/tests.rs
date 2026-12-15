//! The clock the policies of a server read.

use super::policy_clock;
use crate::test_support::SimulatedClock;
use peppy_mcp_runtime::Reading;
use peppylib::clock::PeppyClock;
use peppylib::testing::EphemeralRouter;
use std::time::Duration;

const SECOND_NS: u64 = 1_000_000_000;

#[tokio::test(start_paused = true)]
async fn the_policy_clock_counts_the_monotonic_time_passed_since_it_was_built() {
    let clock = policy_clock(PeppyClock::wall());
    assert_eq!(clock.now().nanos, 0);
    tokio::time::advance(Duration::from_secs(5)).await;
    assert_eq!(clock.now().nanos, 5 * SECOND_NS);
}

#[tokio::test(start_paused = true)]
async fn the_policy_clock_never_runs_backwards() {
    let clock = policy_clock(PeppyClock::wall());
    let mut previous = clock.now().nanos;
    for advance_ms in [0, 1, 0, 250, 0, 1_000] {
        tokio::time::advance(Duration::from_millis(advance_ms)).await;
        let reading = clock.now().nanos;
        assert!(reading >= previous, "{reading} ns after {previous} ns");
        previous = reading;
    }
    assert_eq!(previous, 1_251_000_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_policy_clock_counts_the_resets_of_a_simulation() {
    let router = EphemeralRouter::start()
        .await
        .expect("an ephemeral router starts");
    let simulation = SimulatedClock::start(&router).await;
    let clock = policy_clock(simulation.clock.clone());
    simulation.advance(Duration::from_secs(5)).await;
    simulation.reset().await;
    assert_eq!(
        clock.now(),
        Reading {
            nanos: 5 * SECOND_NS,
            steps_back: 1
        }
    );
}
