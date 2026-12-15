//! The steps of a loop that runs every period on a clock, and the report of
//! its late steps.

use std::future::pending;
use std::time::{Duration, Instant};

use tracing::warn;

use super::{DomainClock, DomainTime, Source, reached};

/// A loop steps on a period longer than zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a step period must be longer than zero, such as 10 ms")]
pub struct ZeroPeriod;

/// The most simulated time a loop catches up.
const MAX_CATCH_UP: Duration = Duration::from_millis(100);

/// How often, on the machine's clock, a loop's late steps are reported.
const LATE_STEPS_REPORT_PERIOD: Duration = Duration::from_secs(1);

/// One step of a loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    /// The instant the step stands for, on the clock's monotonic reading.
    pub at: Instant,
    /// How far past its point on the grid the loop took the step: `0` for a
    /// step on time.
    pub late: Duration,
}

/// The steps of a loop that runs every period on a [`PeppyClock`]'s
/// monotonic reading, from [`PeppyClock::steps`].
///
/// Under wall time the deadlines lie one period apart from one period after
/// the steps were made. A step on time comes at its deadline, with `at` the
/// deadline and `late` zero. A deadline that has passed when the loop asks
/// gives the step after one yield to the runtime, so its other tasks run
/// while the loop overruns, with `at` the instant the loop asked and `late`
/// how far past, and the deadlines start again from then.
///
/// In a simulated domain the grid lies one period apart from the reading at
/// creation. Each call takes the next point the clock has reached, one per
/// call, in order, after one yield to the runtime, so its other tasks run
/// while the loop runs behind its ticks, with `at` the point and `late` zero;
/// a point within a microsecond of the reading counts as reached. A loop more
/// than 100 ms of simulated time behind takes one step at the reading, with
/// `late` the span it skipped, and the grid starts again from there. A tick
/// that steps back drops the points the loop has yet to take, and the grid
/// starts again from the reading.
///
/// The steps report their late steps themselves: a step with a `late` above
/// zero counts toward one warning logged at most once a second of the
/// machine's clock, the first a second after the steps were made, with how
/// many steps came late since the last warning, the worst lateness among
/// them and the period.
///
/// [`next_step`](Self::next_step) is cancel-safe: the grid moves only when
/// a step is returned.
///
/// [`PeppyClock`]: super::PeppyClock
/// [`PeppyClock::steps`]: super::PeppyClock::steps
#[derive(Debug)]
pub struct Steps {
    period: Duration,
    grid: Grid,
    late_report: LateSteps,
}

#[derive(Debug)]
enum Grid {
    /// `last` is the deadline of the newest step, or the instant an overrun
    /// re-anchored the deadlines to.
    Wall { last: tokio::time::Instant },
    /// `last` is the point of the newest step, or the reading at creation, as
    /// simulated time passed since the first tick.
    Domain { clock: DomainClock, last: Duration },
}

impl Steps {
    pub(super) fn new(source: &Source, period: Duration) -> Result<Self, ZeroPeriod> {
        if period.is_zero() {
            return Err(ZeroPeriod);
        }
        let grid = match source {
            Source::Wall => Grid::Wall {
                last: tokio::time::Instant::now(),
            },
            Source::Domain(clock) => Grid::Domain {
                clock: clock.clone(),
                last: clock.time().map_or(Duration::ZERO, |time| time.passed),
            },
        };
        Ok(Self {
            period,
            grid,
            late_report: LateSteps::reporting_from(tokio::time::Instant::now()),
        })
    }

    /// The period the loop steps on.
    pub fn period(&self) -> Duration {
        self.period
    }

    /// Waits for the loop's next step, and logs the loop's late steps when
    /// their report is due.
    pub async fn next_step(&mut self) -> Step {
        let period = self.period;
        let step = match &mut self.grid {
            Grid::Wall { last } => next_wall_step(last, period).await,
            Grid::Domain { clock, last } => next_domain_step(clock, last, period).await,
        };
        if let Some(Tally { count, worst }) = self
            .late_report
            .record(step.late, tokio::time::Instant::now())
        {
            warn!(
                "{count} late step(s) of a {period:?} loop since the last report (worst \
                 {worst:?} late)"
            );
        }
        step
    }
}

/// The late steps of a loop since their last report.
#[derive(Debug)]
struct LateSteps {
    since_report: Tally,
    /// When the last report went out, or when the steps were made.
    reported_at: tokio::time::Instant,
}

/// How many steps came late, and the worst lateness among them.
#[derive(Debug, Default, PartialEq, Eq)]
struct Tally {
    count: u64,
    worst: Duration,
}

impl LateSteps {
    /// No late steps yet, the first report due [`LATE_STEPS_REPORT_PERIOD`]
    /// after `start`.
    fn reporting_from(start: tokio::time::Instant) -> Self {
        Self {
            since_report: Tally::default(),
            reported_at: start,
        }
    }

    /// Counts a step `late` past its point at `now`, nothing for a step on
    /// time, and answers the tally to report when a report is due: at least
    /// one late step and [`LATE_STEPS_REPORT_PERIOD`] since the last report.
    /// A report starts the tally again.
    fn record(&mut self, late: Duration, now: tokio::time::Instant) -> Option<Tally> {
        if !late.is_zero() {
            self.since_report.count += 1;
            self.since_report.worst = self.since_report.worst.max(late);
        }
        if self.since_report.count == 0
            || now.duration_since(self.reported_at) < LATE_STEPS_REPORT_PERIOD
        {
            return None;
        }
        self.reported_at = now;
        Some(std::mem::take(&mut self.since_report))
    }
}

async fn next_wall_step(last: &mut tokio::time::Instant, period: Duration) -> Step {
    let Some(deadline) = last.checked_add(period) else {
        return pending().await;
    };
    let now = tokio::time::Instant::now();
    if deadline < now {
        // The yield lets the runtime's other tasks run while the loop's body
        // overruns its period.
        tokio::task::yield_now().await;
        *last = now;
        return Step {
            at: now.into_std(),
            late: now - deadline,
        };
    }
    tokio::time::sleep_until(deadline).await;
    *last = deadline;
    Step {
        at: deadline.into_std(),
        late: Duration::ZERO,
    }
}

async fn next_domain_step(clock: &mut DomainClock, last: &mut Duration, period: Duration) -> Step {
    loop {
        // The yield lets the runtime's other tasks run while the loop runs
        // behind its ticks. The clock is read after it, so a step back in the
        // meantime drops the step.
        tokio::task::yield_now().await;
        if let Some(due) = clock
            .time_seen()
            .and_then(|time| due_step(*last, period, time))
        {
            *last = due.point;
            return Step {
                at: clock.origin + due.point,
                late: due.late,
            };
        }
        clock.changed().await;
    }
}

/// The step a domain's grid takes next.
#[derive(Debug, PartialEq, Eq)]
struct DueStep {
    /// Simulated time passed since the first tick.
    point: Duration,
    late: Duration,
}

/// The step after `last` on a grid of `period` at `time`, or `None` when the
/// clock has not reached it.
fn due_step(last: Duration, period: Duration, time: DomainTime) -> Option<DueStep> {
    let next = last.max(time.passed_at_step_back).saturating_add(period);
    if !reached(next, time.passed) {
        return None;
    }
    let behind = time.passed.saturating_sub(next);
    if behind > MAX_CATCH_UP {
        return Some(DueStep {
            point: time.passed,
            late: behind,
        });
    }
    Some(DueStep {
        point: next,
        late: Duration::ZERO,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{ClockCell, PeppyClock, commit_tick};
    use futures::FutureExt;
    use std::assert_matches;
    use std::sync::{Arc, Mutex};

    const PERIOD: Duration = Duration::from_millis(10);

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    fn time(passed: Duration) -> DomainTime {
        DomainTime {
            newest_ns: 1,
            passed,
            steps_back: 0,
            passed_at_step_back: Duration::ZERO,
        }
    }

    fn on_time(point: Duration) -> DueStep {
        DueStep {
            point,
            late: Duration::ZERO,
        }
    }

    #[test]
    fn a_zero_period_is_refused_on_every_binding() {
        let cell = ClockCell::new();
        for source in [Source::Wall, Source::Domain(cell.domain_clock())] {
            assert_eq!(
                Steps::new(&source, Duration::ZERO).map(drop),
                Err(ZeroPeriod)
            );
        }
    }

    #[test]
    fn steps_answer_the_period_they_were_made_with_on_every_binding() {
        let cell = ClockCell::new();
        for source in [Source::Wall, Source::Domain(cell.domain_clock())] {
            let steps = Steps::new(&source, PERIOD).expect("a period longer than zero");
            assert_eq!(steps.period(), PERIOD);
        }
    }

    #[test]
    fn a_zero_period_reaches_a_peppy_result_through_the_question_mark() {
        fn steps_of(clock: &PeppyClock, period: Duration) -> crate::error::Result<Steps> {
            Ok(clock.steps(period)?)
        }
        let clock = PeppyClock::wall();
        let error = steps_of(&clock, Duration::ZERO).expect_err("a zero period");
        assert_matches!(error, crate::error::Error::ZeroPeriod(ZeroPeriod));
    }

    /// Polls a new `next_step` twice. The first poll answers nothing: the
    /// step waits for its time, or yields to the runtime before a step that
    /// is due. The second answers the due step, or `None` while it waits.
    fn poll_past_the_yield(steps: &mut Steps) -> Option<Step> {
        let mut step = std::pin::pin!(steps.next_step());
        assert_eq!(
            step.as_mut().now_or_never(),
            None,
            "the first poll answers nothing"
        );
        step.now_or_never()
    }

    // Wall: a step on time comes at its deadline, and a deadline passed gives
    // the step with its lateness and starts the deadlines again from then.

    /// Steps made now on a paused tokio clock, and the instant they were made.
    fn wall_steps() -> (Steps, tokio::time::Instant) {
        let start = tokio::time::Instant::now();
        let steps = PeppyClock::wall()
            .steps(PERIOD)
            .expect("a period longer than zero");
        (steps, start)
    }

    fn wall_step(at: tokio::time::Instant, late: Duration) -> Step {
        Step {
            at: at.into_std(),
            late,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn wall_steps_keep_an_absolute_timeline() {
        let (mut steps, start) = wall_steps();
        assert_eq!(
            steps.next_step().await,
            wall_step(start + PERIOD, Duration::ZERO)
        );
        // The body ends half a period in: the next deadline is still one
        // period after the last.
        tokio::time::advance(PERIOD / 2).await;
        assert_eq!(
            steps.next_step().await,
            wall_step(start + 2 * PERIOD, Duration::ZERO)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_wall_step_asked_exactly_at_its_deadline_is_on_time() {
        let (mut steps, start) = wall_steps();
        tokio::time::advance(PERIOD).await;
        assert_eq!(
            steps.next_step().await,
            wall_step(start + PERIOD, Duration::ZERO)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_wall_overrun_steps_after_one_yield_with_its_lateness_and_reanchors() {
        let (mut steps, start) = wall_steps();
        let late_finish = start + PERIOD + PERIOD / 2;
        tokio::time::advance(late_finish - start).await;
        let overrun =
            poll_past_the_yield(&mut steps).expect("a passed deadline steps after one yield");
        assert_eq!(overrun, wall_step(late_finish, PERIOD / 2));
        assert_eq!(
            steps.next_step().await,
            wall_step(late_finish + PERIOD, Duration::ZERO)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn each_wall_overrun_carries_its_own_lateness() {
        let (mut steps, start) = wall_steps();
        tokio::time::advance(PERIOD + PERIOD / 2).await;
        assert_eq!(steps.next_step().await.late, PERIOD / 2);
        tokio::time::advance(PERIOD + PERIOD / 4).await;
        assert_eq!(
            steps.next_step().await,
            wall_step(start + 2 * PERIOD + 3 * PERIOD / 4, PERIOD / 4)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_wall_step_dropped_while_it_waits_leaves_the_deadlines_in_place() {
        let (mut steps, start) = wall_steps();
        tokio::time::timeout(PERIOD / 2, steps.next_step())
            .await
            .expect_err("the first deadline is a period away");
        assert_eq!(
            steps.next_step().await,
            wall_step(start + PERIOD, Duration::ZERO)
        );
        // A late step dropped at its yield.
        tokio::time::advance(2 * PERIOD).await;
        assert_eq!(steps.next_step().now_or_never(), None);
        assert_eq!(
            steps.next_step().await,
            wall_step(start + 3 * PERIOD, PERIOD)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_wall_step_lets_the_runtimes_other_tasks_run_first() {
        let (mut steps, _) = wall_steps();
        for _ in 0..3 {
            // The body runs past the next deadline.
            tokio::time::advance(2 * PERIOD).await;
            let other_task = tokio::spawn(async {});
            assert!(!steps.next_step().await.late.is_zero());
            assert!(other_task.is_finished(), "the other task ran first");
        }
    }

    // Simulated domain: the rule as a function of the clock's time.

    #[test]
    fn a_point_the_reading_has_not_reached_is_not_due() {
        assert_eq!(due_step(ms(0), PERIOD, time(ms(9))), None);
    }

    #[test]
    fn a_point_within_a_microsecond_of_the_reading_is_reached() {
        let just_short = Duration::from_micros(9_999);
        assert_eq!(
            due_step(ms(0), PERIOD, time(just_short)),
            Some(on_time(ms(10)))
        );
        let further_short = Duration::from_nanos(9_998_999);
        assert_eq!(due_step(ms(0), PERIOD, time(further_short)), None);
    }

    #[test]
    fn a_loop_up_to_100_ms_behind_takes_the_next_point_on_time() {
        assert_eq!(
            due_step(ms(0), PERIOD, time(ms(10) + MAX_CATCH_UP)),
            Some(on_time(ms(10)))
        );
    }

    #[test]
    fn a_loop_further_behind_steps_once_at_the_reading_with_the_span_it_skipped() {
        assert_eq!(
            due_step(ms(0), PERIOD, time(ms(1_000))),
            Some(DueStep {
                point: ms(1_000),
                late: ms(990),
            })
        );
    }

    /// A clock bound to a domain, with the cell that writes its ticks.
    fn domain_clock() -> (ClockCell, PeppyClock) {
        let cell = ClockCell::new();
        let clock = PeppyClock {
            source: Source::Domain(cell.domain_clock()),
        };
        (cell, clock)
    }

    /// The tick `offset` after a domain's first tick.
    const FIRST_TICK_NS: u64 = 1_000_000_000;
    fn tick_at(cell: &ClockCell, offset: Duration) {
        let offset_ns = u64::try_from(offset.as_nanos()).expect("a test offset fits in u64");
        commit_tick(&cell.time, FIRST_TICK_NS + offset_ns);
    }

    /// Every step the loop takes before it waits for a tick, as how long
    /// after `origin` it stands and how late it is.
    fn steps_due(steps: &mut Steps, origin: Instant) -> Vec<(Duration, Duration)> {
        std::iter::from_fn(|| poll_past_the_yield(steps))
            .map(|step| (step.at - origin, step.late))
            .collect()
    }

    /// The points of the grid from `first` to `last`, each on time.
    fn points(first: u64, last: u64) -> Vec<(Duration, Duration)> {
        (first..=last)
            .map(|index| (ms(10 * index), Duration::ZERO))
            .collect()
    }

    #[tokio::test]
    async fn a_loop_that_runs_once_per_two_ticks_takes_every_step() {
        let (cell, clock) = domain_clock();
        let mut steps = clock.steps(PERIOD).expect("a period longer than zero");
        tick_at(&cell, Duration::ZERO);
        let mut taken = Vec::new();
        // A second of a 60 Hz clock.
        for pair in 1..=30 {
            for tick in [2 * pair - 1, 2 * pair] {
                tick_at(&cell, Duration::from_nanos(tick * 1_000_000_000 / 60));
            }
            taken.extend(steps_due(&mut steps, cell.origin));
        }
        assert_eq!(taken, points(1, 100));
    }

    #[tokio::test]
    async fn a_tick_of_100_ms_gives_every_point_it_reaches() {
        let (cell, clock) = domain_clock();
        let mut steps = clock.steps(PERIOD).expect("a period longer than zero");
        tick_at(&cell, Duration::ZERO);
        tick_at(&cell, ms(100));
        assert_eq!(steps_due(&mut steps, cell.origin), points(1, 10));
    }

    #[tokio::test]
    async fn a_longer_tick_gives_one_step_late_by_the_span_it_skipped() {
        for jump in [900, 1_000] {
            let (cell, clock) = domain_clock();
            let mut steps = clock.steps(PERIOD).expect("a period longer than zero");
            tick_at(&cell, Duration::ZERO);
            tick_at(&cell, ms(jump));
            assert_eq!(
                steps_due(&mut steps, cell.origin),
                [(ms(jump), ms(jump - 10))]
            );
            // The grid starts again from the reading.
            tick_at(&cell, ms(jump + 10));
            assert_eq!(
                steps_due(&mut steps, cell.origin),
                [(ms(jump + 10), Duration::ZERO)]
            );
        }
    }

    #[tokio::test]
    async fn domain_steps_wait_for_ticks_and_stand_on_the_grid() {
        let (cell, clock) = domain_clock();
        let mut steps = clock.steps(PERIOD).expect("a period longer than zero");
        tick_at(&cell, Duration::ZERO);
        assert_eq!(
            poll_past_the_yield(&mut steps),
            None,
            "the first tick passes no time"
        );
        tick_at(&cell, ms(25));
        let origin = cell.origin;
        assert_eq!(
            poll_past_the_yield(&mut steps),
            Some(Step {
                at: origin + ms(10),
                late: Duration::ZERO
            })
        );
        assert_eq!(
            poll_past_the_yield(&mut steps),
            Some(Step {
                at: origin + ms(20),
                late: Duration::ZERO
            })
        );
        let mut pending_step = Box::pin(steps.next_step());
        assert_eq!((&mut pending_step).now_or_never(), None, "the yield");
        assert_eq!(
            (&mut pending_step).now_or_never(),
            None,
            "the clock has not reached 30 ms"
        );
        tick_at(&cell, ms(31));
        assert_eq!(
            (&mut pending_step).now_or_never(),
            None,
            "the step the tick makes due yields once"
        );
        assert_eq!(
            pending_step.now_or_never(),
            Some(Step {
                at: origin + ms(30),
                late: Duration::ZERO
            }),
            "the tick wakes the waiting step"
        );
    }

    /// Steps after a tick to 25 ms, which reaches the points at 10 and 20 ms,
    /// with the point at 10 ms taken.
    fn steps_with_a_point_untaken() -> (ClockCell, Steps) {
        let (cell, clock) = domain_clock();
        let mut steps = clock.steps(PERIOD).expect("a period longer than zero");
        tick_at(&cell, Duration::ZERO);
        tick_at(&cell, ms(25));
        let step = poll_past_the_yield(&mut steps).expect("the tick is due");
        assert_eq!(step.at, cell.origin + ms(10));
        (cell, steps)
    }

    #[tokio::test]
    async fn a_tick_that_repeats_the_newest_instant_leaves_the_points_untaken() {
        let (cell, mut steps) = steps_with_a_point_untaken();
        tick_at(&cell, ms(25));
        assert_eq!(steps_due(&mut steps, cell.origin), points(2, 2));
    }

    #[tokio::test]
    async fn a_step_back_drops_the_points_untaken_and_starts_the_grid_again() {
        let (cell, mut steps) = steps_with_a_point_untaken();
        tick_at(&cell, Duration::ZERO);
        assert_eq!(steps_due(&mut steps, cell.origin), []);
        // The reading holds at 25 ms over the step back and counts on.
        tick_at(&cell, ms(9));
        assert_eq!(steps_due(&mut steps, cell.origin), []);
        tick_at(&cell, ms(10));
        assert_eq!(
            steps_due(&mut steps, cell.origin),
            [(ms(35), Duration::ZERO)]
        );
    }

    #[tokio::test]
    async fn a_step_back_during_the_yield_drops_the_step() {
        let (cell, mut steps) = steps_with_a_point_untaken();
        let mut step = Box::pin(steps.next_step());
        assert_eq!((&mut step).now_or_never(), None, "the due step yields");
        tick_at(&cell, Duration::ZERO);
        assert_eq!((&mut step).now_or_never(), None, "the step back drops it");
        tick_at(&cell, ms(10));
        assert_eq!((&mut step).now_or_never(), None, "the tick's step yields");
        assert_eq!(
            step.now_or_never(),
            Some(Step {
                at: cell.origin + ms(35),
                late: Duration::ZERO
            })
        );
    }

    #[tokio::test]
    async fn a_domain_grid_starts_from_the_reading_at_creation() {
        let (cell, clock) = domain_clock();
        tick_at(&cell, Duration::ZERO);
        tick_at(&cell, ms(4));
        let mut steps = clock.steps(PERIOD).expect("a period longer than zero");
        tick_at(&cell, ms(14));
        let step = poll_past_the_yield(&mut steps).expect("the tick is due");
        assert_eq!(step.at, cell.origin + ms(14));
    }

    #[tokio::test]
    async fn nothing_steps_before_the_first_tick_however_short_the_period() {
        let (_cell, clock) = domain_clock();
        let mut steps = clock
            .steps(Duration::from_nanos(1))
            .expect("a period longer than zero");
        assert_eq!(poll_past_the_yield(&mut steps), None);
    }

    #[tokio::test]
    async fn a_domain_step_dropped_while_it_waits_leaves_the_grid_in_place() {
        let (cell, clock) = domain_clock();
        let mut steps = clock.steps(PERIOD).expect("a period longer than zero");
        tick_at(&cell, Duration::ZERO);
        assert!(steps.next_step().now_or_never().is_none());
        tick_at(&cell, ms(12));
        // A due step dropped at its yield.
        assert_eq!(steps.next_step().now_or_never(), None);
        let step = poll_past_the_yield(&mut steps).expect("the tick is due");
        assert_eq!(step.at, cell.origin + ms(10));
    }

    #[tokio::test]
    async fn a_domain_loop_behind_its_ticks_lets_the_runtimes_other_tasks_run_first() {
        let (cell, clock) = domain_clock();
        let mut steps = clock.steps(PERIOD).expect("a period longer than zero");
        tick_at(&cell, Duration::ZERO);
        // The ticks run ahead of the loop: each of its steps is due when it
        // asks.
        tick_at(&cell, ms(35));
        for _ in 0..3 {
            let other_task = tokio::spawn(async {});
            steps.next_step().await;
            assert!(other_task.is_finished(), "the other task ran first");
        }
    }

    // Late steps: tallied, and reported at most once a second of the
    // machine's clock.

    #[test]
    fn late_steps_are_reported_a_report_period_after_the_last_report() {
        let start = tokio::time::Instant::now();
        let second = LATE_STEPS_REPORT_PERIOD;
        let mut late_steps = LateSteps::reporting_from(start);
        // The late steps of the first second are held.
        assert_eq!(late_steps.record(ms(2), start + ms(250)), None);
        assert_eq!(late_steps.record(Duration::ZERO, start + ms(400)), None);
        assert_eq!(late_steps.record(ms(4), start + ms(500)), None);
        assert_eq!(late_steps.record(ms(3), start + ms(750)), None);
        // The step a second after the start reports them.
        assert_eq!(
            late_steps.record(Duration::ZERO, start + second),
            Some(Tally {
                count: 3,
                worst: ms(4)
            })
        );
        // The tally starts again, its report due a second after the last.
        assert_eq!(late_steps.record(ms(1), start + second + ms(500)), None);
        assert_eq!(
            late_steps.record(Duration::ZERO, start + 2 * second - ms(1)),
            None
        );
        assert_eq!(
            late_steps.record(Duration::ZERO, start + 2 * second),
            Some(Tally {
                count: 1,
                worst: ms(1)
            })
        );
    }

    #[test]
    fn a_loop_on_time_reports_nothing() {
        let start = tokio::time::Instant::now();
        let mut late_steps = LateSteps::reporting_from(start);
        for seconds in 1..=3 {
            assert_eq!(
                late_steps.record(Duration::ZERO, start + seconds * LATE_STEPS_REPORT_PERIOD),
                None
            );
        }
    }

    /// The lines logged on this thread, without time, level or target, while
    /// the guard [`LoggedLines::capture`] answers lives.
    #[derive(Clone, Default)]
    struct LoggedLines(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for LoggedLines {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("no writer panicked")
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl LoggedLines {
        fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
            let lines = Self::default();
            let writer = lines.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .without_time()
                .with_level(false)
                .with_target(false)
                .finish();
            (lines, tracing::subscriber::set_default(subscriber))
        }

        fn lines(&self) -> Vec<String> {
            let bytes = self.0.lock().expect("no writer panicked").clone();
            String::from_utf8(bytes)
                .expect("a log line is text")
                .lines()
                .map(str::to_owned)
                .collect()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn wall_steps_log_their_late_steps_once_a_second_of_the_machines_clock() {
        let (logged, _capture) = LoggedLines::capture();
        let (mut steps, start) = wall_steps();
        // Three bodies run past their deadlines: 2, 4 and 3 ms.
        for late in [ms(2), ms(4), ms(3)] {
            tokio::time::advance(PERIOD + late).await;
            assert_eq!(steps.next_step().await.late, late);
        }
        // On-time steps up to a second after the steps were made log nothing.
        let report_due = (start + LATE_STEPS_REPORT_PERIOD).into_std();
        while steps.next_step().await.at < report_due {
            assert_eq!(logged.lines(), Vec::<String>::new());
        }
        assert_eq!(
            logged.lines(),
            ["3 late step(s) of a 10ms loop since the last report (worst 4ms late)"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn domain_steps_log_the_span_a_step_skips_as_its_lateness() {
        let (logged, _capture) = LoggedLines::capture();
        let (cell, clock) = domain_clock();
        let mut steps = clock.steps(PERIOD).expect("a period longer than zero");
        tick_at(&cell, Duration::ZERO);
        tick_at(&cell, ms(150));
        let skipping = poll_past_the_yield(&mut steps).expect("the tick is due");
        assert_eq!(skipping.late, ms(140));
        assert_eq!(logged.lines(), Vec::<String>::new());
        tokio::time::advance(LATE_STEPS_REPORT_PERIOD).await;
        tick_at(&cell, ms(160));
        let on_time = poll_past_the_yield(&mut steps).expect("the tick is due");
        assert_eq!(on_time.late, Duration::ZERO);
        assert_eq!(
            logged.lines(),
            ["1 late step(s) of a 10ms loop since the last report (worst 140ms late)"]
        );
    }

    #[tokio::test]
    async fn domain_steps_pend_once_the_clock_has_no_writer() {
        let (cell, clock) = domain_clock();
        let mut steps = clock.steps(PERIOD).expect("a period longer than zero");
        drop(cell);
        assert_eq!(poll_past_the_yield(&mut steps), None);
    }
}
