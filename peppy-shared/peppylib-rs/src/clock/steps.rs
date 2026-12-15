//! The steps of a loop that runs every period on a clock, and the report of
//! its late steps.

use std::future::pending;
use std::time::{Duration, Instant};

use tracing::warn;

use super::{DomainClock, DomainTime, REACHED_WITHIN, Source, reached};

/// A loop steps on a period longer than zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a step period must be longer than zero, such as 10 ms")]
pub struct ZeroPeriod;

/// How far a domain's monotonic reading may run past the next point of a
/// grid before the grid re-anchors to the reading.
const REANCHOR_PAST: Duration = Duration::from_secs(1);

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
/// creation, and only a tick moves it. Each call takes the next point the
/// newest tick reached, one per call, in order, after one yield to the
/// runtime, so its other tasks run while the loop runs behind its ticks,
/// with `at` the point and `late` zero; a point within a microsecond of the
/// reading counts as reached. A tick that repeats the newest instant or
/// steps back leaves the points the loop has yet to take. Once time passes
/// again, points that an earlier tick reached and the loop did not take are
/// skipped, and a tick more than a second past the grid re-anchors it to the
/// tick's reading: the step after a skip carries the simulated span it
/// skipped as `late`. The first tick that holds more than one step logs a
/// warning.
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
    /// `last` is the point of the newest step, or the reading the grid
    /// anchored to, as simulated time passed since the first tick.
    Domain {
        clock: DomainClock,
        last: Duration,
        warned_of_a_crowded_tick: bool,
    },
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
                warned_of_a_crowded_tick: false,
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
            Grid::Domain {
                clock,
                last,
                warned_of_a_crowded_tick,
            } => next_domain_step(clock, last, period, warned_of_a_crowded_tick).await,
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

async fn next_domain_step(
    clock: &mut DomainClock,
    last: &mut Duration,
    period: Duration,
    warned_of_a_crowded_tick: &mut bool,
) -> Step {
    loop {
        if let Some(due) = clock
            .time_seen()
            .and_then(|time| due_step(*last, period, time))
        {
            // The yield lets the runtime's other tasks run while the loop
            // runs behind its ticks.
            tokio::task::yield_now().await;
            if due.tick_holds_more && !*warned_of_a_crowded_tick {
                *warned_of_a_crowded_tick = true;
                warn!(
                    ?period,
                    "one tick of the clock holds more than one step of this loop: its period is \
                     shorter than the clock's tick, and the steps of a tick read the same deliveries"
                );
            }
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
    /// Whether the newest tick also reached the point after this one.
    tick_holds_more: bool,
}

/// The step after `last` on a grid of `period` at `time`, or `None` when the
/// newest tick reached no point the loop may take.
fn due_step(last: Duration, period: Duration, time: DomainTime) -> Option<DueStep> {
    let next = last.saturating_add(period);
    if !reached(next, time.passed) {
        return None;
    }
    let past_grid = time.passed.saturating_sub(next);
    if past_grid > REANCHOR_PAST {
        return Some(DueStep {
            point: time.passed,
            late: past_grid,
            tick_holds_more: false,
        });
    }
    let point = first_point_unreached(last, period, time.passed_before_newest);
    reached(point, time.passed).then(|| DueStep {
        point,
        late: point.saturating_sub(next),
        tick_holds_more: reached(point.saturating_add(period), time.passed),
    })
}

/// The first point after `last` on a grid of `period` that `reading` has not
/// reached.
fn first_point_unreached(last: Duration, period: Duration, reading: Duration) -> Duration {
    let behind = (reading + REACHED_WITHIN).saturating_sub(last);
    let periods = behind.as_nanos() / period.as_nanos() + 1;
    last.saturating_add(Duration::from_nanos_u128(periods * period.as_nanos()))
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

    fn time(passed: Duration, passed_before_newest: Duration) -> DomainTime {
        DomainTime {
            newest_ns: 1,
            passed,
            passed_before_newest,
            steps_back: 0,
        }
    }

    fn on_time(point: Duration) -> DueStep {
        DueStep {
            point,
            late: Duration::ZERO,
            tick_holds_more: false,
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
        assert_eq!(due_step(ms(0), PERIOD, time(ms(9), ms(0))), None);
    }

    #[test]
    fn the_newest_tick_gives_its_points_one_per_call_in_order() {
        // One tick from 0 to 25 ms reaches the points at 10 and 20 ms.
        let tick = time(ms(25), ms(0));
        assert_eq!(
            due_step(ms(0), PERIOD, tick),
            Some(DueStep {
                point: ms(10),
                late: Duration::ZERO,
                tick_holds_more: true,
            })
        );
        assert_eq!(due_step(ms(10), PERIOD, tick), Some(on_time(ms(20))));
        assert_eq!(due_step(ms(20), PERIOD, tick), None);
    }

    #[test]
    fn a_point_within_a_microsecond_of_the_reading_is_reached() {
        let just_short = Duration::from_micros(9_999);
        assert_eq!(
            due_step(ms(0), PERIOD, time(just_short, ms(0))),
            Some(on_time(ms(10)))
        );
        let further_short = Duration::from_nanos(9_998_999);
        assert_eq!(due_step(ms(0), PERIOD, time(further_short, ms(0))), None);
    }

    #[test]
    fn points_an_earlier_tick_reached_are_skipped_and_the_next_step_counts_the_span() {
        // The ticks to 25 ms and then to 35 ms landed while the loop took
        // nothing past 0: the points at 10 and 20 ms belong to the earlier
        // tick, and the newest reaches 30 ms.
        assert_eq!(
            due_step(ms(0), PERIOD, time(ms(35), ms(25))),
            Some(DueStep {
                point: ms(30),
                late: ms(20),
                tick_holds_more: false,
            })
        );
    }

    #[test]
    fn a_tick_that_reaches_no_point_of_its_own_steps_nothing() {
        // The point at 10 ms belongs to the tick to 15 ms, and the newest
        // tick, to 18 ms, falls short of 20 ms.
        assert_eq!(due_step(ms(0), PERIOD, time(ms(18), ms(15))), None);
    }

    #[test]
    fn a_tick_more_than_a_second_past_the_grid_reanchors_it_at_its_reading() {
        let jump = ms(10) + REANCHOR_PAST + ms(5);
        assert_eq!(
            due_step(ms(0), PERIOD, time(jump, ms(0))),
            Some(DueStep {
                point: jump,
                late: REANCHOR_PAST + ms(5),
                tick_holds_more: false,
            })
        );
        // Exactly a second past the grid keeps it.
        let second_past = ms(10) + REANCHOR_PAST;
        assert_eq!(
            due_step(ms(0), PERIOD, time(second_past, ms(0))).map(|due| due.point),
            Some(ms(10))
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
        assert_matches!(
            steps.grid,
            Grid::Domain {
                warned_of_a_crowded_tick: true,
                ..
            },
            "the tick holds two steps"
        );
        assert_eq!(
            poll_past_the_yield(&mut steps),
            Some(Step {
                at: origin + ms(20),
                late: Duration::ZERO
            })
        );
        let mut pending_step = Box::pin(steps.next_step());
        assert!((&mut pending_step).now_or_never().is_none());
        tick_at(&cell, ms(31));
        assert!(
            (&mut pending_step).now_or_never().is_none(),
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

    #[tokio::test]
    async fn a_tick_that_passes_no_time_leaves_the_points_the_loop_has_yet_to_take() {
        // The tick to 25 ms reaches the points at 10 and 20 ms. The tick after
        // it repeats its instant, or steps back to the domain's first.
        for standing_still in [ms(25), Duration::ZERO] {
            let (cell, clock) = domain_clock();
            let mut steps = clock.steps(PERIOD).expect("a period longer than zero");
            tick_at(&cell, Duration::ZERO);
            tick_at(&cell, ms(25));
            let on_time_at = |point| {
                Some(Step {
                    at: cell.origin + point,
                    late: Duration::ZERO,
                })
            };
            assert_eq!(poll_past_the_yield(&mut steps), on_time_at(ms(10)));
            tick_at(&cell, standing_still);
            assert_eq!(poll_past_the_yield(&mut steps), on_time_at(ms(20)));
        }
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
        let (cell, clock) = domain_clock();
        let mut steps = clock
            .steps(Duration::from_nanos(1))
            .expect("a period longer than zero");
        assert_eq!(poll_past_the_yield(&mut steps), None);
        tick_at(&cell, Duration::ZERO);
        assert_eq!(
            poll_past_the_yield(&mut steps),
            None,
            "the points within a microsecond belong to no tick after the first"
        );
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
        // The ticks to 25 and 35 ms land while the loop takes no step: its
        // step at 30 ms skips 20 ms.
        tick_at(&cell, ms(25));
        tick_at(&cell, ms(35));
        let skipping = poll_past_the_yield(&mut steps).expect("the tick is due");
        assert_eq!(skipping.late, ms(20));
        assert_eq!(logged.lines(), Vec::<String>::new());
        tokio::time::advance(LATE_STEPS_REPORT_PERIOD).await;
        tick_at(&cell, ms(45));
        let on_time = poll_past_the_yield(&mut steps).expect("the tick is due");
        assert_eq!(on_time.late, Duration::ZERO);
        assert_eq!(
            logged.lines(),
            ["1 late step(s) of a 10ms loop since the last report (worst 20ms late)"]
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
