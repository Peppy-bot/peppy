//! The instance's clock and the clocks around it.
//!
//! - [`for_node`] answers the instance's clock, a [`PeppyClock`]: the time
//!   the node stamps its messages with ([`PeppyClock::now_ns`],
//!   [`PeppyClock::now`]), the monotonic reading its behavior times itself
//!   on ([`PeppyClock::monotonic`]), the waits on that reading, and the
//!   [`Steps`] of a loop that runs every period. Under wall time it reads the
//!   machine's clock; bound to a simulated domain it reads the domain's
//!   ticks, through one feeder per node.
//! - [`ClockPublisher`] is held by the instance that supplies a simulated
//!   domain: each `publish` commits an instant to the instance's clock and
//!   sends it to every instance bound to the domain.
//! - [`subscribe`] and [`subscribe_domain_stream`] read the raw tick stream
//!   of the instance's clock or of a domain.
//! - [`synchronize`] measures, with an NTP-style 4-timestamp exchange, the
//!   offset of the local clock from the core node's and the round trip of
//!   the exchange; it adjusts no clock. [`handle_clock_request`] answers that
//!   exchange on the serving side, from a [`ClockSource`].

mod steps;

use std::future::pending;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::{OnceCell, watch};
use tracing::warn;

use config::node::{QoSProfile, TopicRetention};
use config::runtime::{ClockBinding, ClockDomainId, ClockRole, ProducerRef};
use core_node_api::encoding::{ClockRequest, ClockResponse, ClockTick};
use core_node_api::{TopicId, names};

use crate::core_node::poll_bound_core_node;
use crate::error::{Error, Result};
use crate::messaging::{
    Failure, SenderTarget, ServiceAnswer, ServiceRequestContext, Subscription, TopicBuffer,
    TopicMessenger, TopicPublisher,
};
use crate::runtime::{NodeFailure, NodeRunner, TaskHandle, spawn};
use config::failure_kind::PeppyFailureKind;

pub use steps::{Step, Steps, ZeroPeriod};

/// The deadline of [`PeppyClock::timeout_at`] passed on the instance's clock
/// before its future completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the deadline passed on the instance's clock before the wait completed")]
pub struct Elapsed;

/// Failures observable from a [`ClockSource`]. Wall mode propagates a system
/// clock error; sim mode reports a missing first tick.
#[derive(Debug, thiserror::Error)]
pub enum ClockSourceError {
    #[error("system clock unavailable: {0}")]
    Wall(String),
    #[error("clock not ready: this clock domain has published no tick yet")]
    NotReady,
}

impl From<ClockSourceError> for Error {
    fn from(error: ClockSourceError) -> Self {
        match error {
            ClockSourceError::NotReady => Self::ClockNotReady,
            ClockSourceError::Wall(reason) => Self::Io(std::io::Error::other(reason)),
        }
    }
}

/// Server-side abstraction over "what time is it". The `clock` service
/// handler ([`handle_clock_request`]) and the periodic tick publishers go
/// through this trait so a server can serve sim/replay timestamps without
/// changing the wire. Lives here (not in the daemon) so the daemon and the
/// test harness's clock stand-in serve literally the same semantics.
pub trait ClockSource: Send + Sync {
    fn now_ns(&self) -> std::result::Result<u64, ClockSourceError>;
}

/// Reads OS wall time. Used when the serving side resolves the clock source
/// to `wall` (the default).
#[derive(Debug)]
pub struct WallClockSource;

impl ClockSource for WallClockSource {
    fn now_ns(&self) -> std::result::Result<u64, ClockSourceError> {
        wall_now_ns().map_err(|e| ClockSourceError::Wall(e.to_string()))
    }
}

/// Answers one `clock` service request from `source`: the server half of the
/// NTP-style exchange [`synchronize`] performs. The single implementation of
/// the t1/t2 stamping discipline, shared by the daemon's clock service and
/// the test harness's stand-in.
#[expect(
    clippy::needless_pass_by_value,
    reason = "a request handler owns the context of its request"
)]
pub fn handle_clock_request(
    source: &dyn ClockSource,
    context: ServiceRequestContext,
) -> ServiceAnswer {
    // Stamp t1 first: every line after this point inflates server processing
    // time and corrupts the offset estimate the client computes.
    let server_recv_time = source.now_ns().map_err(clock_unavailable)?;
    let request = ClockRequest::decode(context.message().payload_bytes().as_ref())
        .map_err(|e| invalid_clock_request(&context, e))?;

    // Stamp t2 last: the response encode + send happens after this point and
    // is part of the round-trip delay the client measures, not server time.
    let server_send_time = source.now_ns().map_err(clock_unavailable)?;

    ClockResponse::new(request.client_send_time, server_recv_time, server_send_time)
        .encode()
        .map_err(|e| Failure::new(PeppyFailureKind::AttemptFailed, e.to_string()))
}

/// The error reply of a `clock` request when the source has no time to give.
/// It is built only on a failure, so the success path pays nothing between
/// the t1 and t2 stamps.
#[expect(
    clippy::needless_pass_by_value,
    reason = "`map_err` hands the error over by value"
)]
fn clock_unavailable(error: ClockSourceError) -> Failure {
    let kind = match error {
        ClockSourceError::NotReady => PeppyFailureKind::PreconditionFailed,
        ClockSourceError::Wall(_) => PeppyFailureKind::AttemptFailed,
    };
    Failure::new(kind, error.to_string())
}

/// The refusal of a `clock` request that does not decode, attributed to the
/// calling instance.
fn invalid_clock_request(
    context: &ServiceRequestContext,
    error: impl std::fmt::Display,
) -> Failure {
    Failure::new(
        PeppyFailureKind::Rejected,
        format!(
            "invalid clock request from {}: {error}",
            context.message().instance_id()
        ),
    )
}

/// Wall-clock "now" in nanoseconds since the UNIX epoch, the canonical reader
/// on the publish/poll paths and in tests. Returns an error if the system clock
/// is set before the epoch; saturates to `u64::MAX` if the timestamp would
/// overflow `u64` (post-year-2554, unreachable in practice).
///
/// Lives in `peppylib` (the lowest crate shared by both the daemon and clients)
/// rather than in `core-node-api`: reading the system clock is a side effect a
/// pure wire-codec crate should not perform.
pub fn wall_now_ns() -> Result<u64> {
    let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH)?;
    Ok(config::duration::saturating_nanos(since_epoch))
}

/// Result of an NTP-style clock-sync exchange with the core node.
#[derive(Debug, Clone)]
pub struct ClockSync {
    /// `local + offset_ns ≈ core_node`. Signed because the local clock can lead
    /// the core node's clock.
    pub offset_ns: i64,
    /// Round-trip network delay observed during the exchange.
    pub round_trip_delay_ns: u64,
    /// Raw wire response, exposed for callers that want the individual t0/t1/t2.
    pub raw: ClockResponse,
}

impl ClockSync {
    /// The result of the exchange that the caller sent at `t0` and whose
    /// `response` it received at `t3`, both on the caller's clock.
    pub fn from_exchange(t0: u64, response: ClockResponse, t3: u64) -> Self {
        let (offset_ns, round_trip_delay_ns) =
            compute_sync(t0, response.server_recv_time, response.server_send_time, t3);
        Self {
            offset_ns,
            round_trip_delay_ns,
            raw: response,
        }
    }
}

pub async fn synchronize(
    node_runner: &NodeRunner,
    response_timeout: Option<Duration>,
) -> Result<ClockSync> {
    let t0 = wall_now_ns()?;
    let response =
        poll_bound_core_node(node_runner, &ClockRequest::new(t0), response_timeout).await?;
    let t3 = wall_now_ns()?;
    Ok(ClockSync::from_exchange(t0, response, t3))
}

/// One NTP-style exchange with the `clock` service of the daemon of
/// `to_core_node`, as the caller `as_instance_id` bound to `bound_core_node`:
/// what a daemon runs to compare its clock with the clock of another daemon.
/// `local` stamps the two ends of the exchange on the caller's side, so the
/// result reads `local + offset_ns ≈ to_core_node`. `response_timeout` bounds
/// the wait for the answer; `None` waits with no bound of its own.
pub async fn synchronize_with_core_node(
    messenger: &crate::MessengerHandle,
    bound_core_node: &str,
    as_instance_id: &str,
    to_core_node: &str,
    local: &dyn ClockSource,
    response_timeout: Option<Duration>,
) -> Result<ClockSync> {
    let t0 = local.now_ns()?;
    let response = crate::core_node::transport::poll(
        &ClockRequest::new(t0),
        messenger,
        bound_core_node,
        as_instance_id,
        to_core_node,
        response_timeout,
    )
    .await?;
    let t3 = local.now_ns()?;
    Ok(ClockSync::from_exchange(t0, response, t3))
}

/// Subscription handle returned by [`subscribe`]. Each call to
/// [`ClockSubscription::on_next_tick`] yields the next decoded [`ClockTick`].
#[derive(Debug)]
pub struct ClockSubscription {
    inner: Subscription,
}

impl ClockSubscription {
    /// Wait for the next tick from the core node's `clock` topic. Returns
    /// `Ok(None)` if the underlying subscription closes.
    pub async fn on_next_tick(&mut self) -> Result<Option<ClockTick>> {
        match self.inner.on_next_message().await {
            Some(message) => {
                let tick = ClockTick::decode(message.payload_bytes().as_ref())?;
                Ok(Some(tick))
            }
            None => Ok(None),
        }
    }

    /// Unwrap the typed wrapper to get the raw `Subscription` underneath.
    /// Used by the Python bindings so they can lock the subscription directly
    /// instead of stacking a second `Arc<Mutex<_>>` over this thin wrapper.
    pub fn into_inner(self) -> Subscription {
        self.inner
    }
}

/// How close a monotonic reading may come to a deadline or a step's point
/// for the deadline or the point to count as reached: a tick that lands a
/// rounding error short of it does not leave the wait for the next tick.
const REACHED_WITHIN: Duration = Duration::from_micros(1);

/// The instance's own clock: the time to stamp a message with, the
/// monotonic reading its behavior times itself on, and the waits on that
/// reading.
///
/// Under wall time `now_ns` is the OS realtime clock and `monotonic` the
/// machine's monotonic clock, read through tokio, so a test on paused tokio
/// time drives it. Bound to a simulated domain, `now_ns` is the newest tick
/// and `monotonic` an origin plus the simulated time passed since the first
/// tick: a tick before the tick before it passes none and counts one step
/// back, and before the first tick the reading stays at the origin. A wait
/// in a domain resolves at a tick, so it stays waiting while the domain's
/// time stands still.
///
/// Build one with [`for_node`]; every handle of a node reads the one clock
/// of that node, and a clone is a handle of its own. Its waits pend once the
/// node's feeder of ticks has ended, as when the node shuts down; select on
/// the node's cancellation token to end a task that waits. The instance that
/// publishes its domain reads what its [`ClockPublisher`] committed, and its
/// waits resolve as it commits.
#[derive(Debug, Clone)]
pub struct PeppyClock {
    source: Source,
}

#[derive(Debug, Clone)]
enum Source {
    Wall,
    Domain(DomainClock),
}

impl PeppyClock {
    /// A handle on the machine's clock with every method of the instance's
    /// clock: a node times its transport and compute bounds and steps its
    /// device and UI loops on it, and its behavior on the instance's clock,
    /// which [`for_node`] gives it.
    pub fn wall() -> Self {
        Self {
            source: Source::Wall,
        }
    }

    /// Read the current time in nanoseconds since the Unix epoch, on this
    /// instance's own clock. Wall time is the local OS clock. A simulated
    /// domain is the last instant its publisher supplied, or
    /// [`Error::ClockNotReady`] before the first one.
    pub fn now_ns(&self) -> Result<u64> {
        match &self.source {
            Source::Wall => wall_now_ns(),
            Source::Domain(domain) => domain
                .time()
                .map(|time| time.newest_ns)
                .ok_or(Error::ClockNotReady),
        }
    }

    /// [`now_ns`](Self::now_ns) as the type a message's stamp is read and
    /// aged in: the instant this instance stamps its messages with, and the
    /// same [`Error::ClockNotReady`] before a domain's first tick.
    pub fn now(&self) -> Result<SystemTime> {
        self.now_ns()
            .map(|time_ns| UNIX_EPOCH + Duration::from_nanos(time_ns))
    }

    /// The monotonic reading behavior times itself on: the machine's
    /// monotonic clock under wall time, the origin plus the simulated time
    /// passed in a domain. It never runs backwards.
    pub fn monotonic(&self) -> Instant {
        match &self.source {
            Source::Wall => tokio::time::Instant::now().into_std(),
            Source::Domain(domain) => domain.reading(domain.time()),
        }
    }

    /// The monotonic reading of a simulated domain before its first tick, or
    /// `None` under wall time.
    pub fn origin(&self) -> Option<Instant> {
        match &self.source {
            Source::Wall => None,
            Source::Domain(domain) => Some(domain.origin),
        }
    }

    /// Waits until [`monotonic`](Self::monotonic) reaches `deadline`. In a
    /// domain it resolves at the first tick at which the reading comes
    /// within a microsecond of the deadline, and at once for a deadline the
    /// reading has already reached.
    pub async fn sleep_until(&self, deadline: Instant) {
        match &self.source {
            Source::Wall => tokio::time::sleep_until(deadline.into()).await,
            Source::Domain(domain) => {
                domain
                    .wait_until(|time| reached(deadline, domain.reading(*time)))
                    .await;
            }
        }
    }

    /// Waits for `future`, bounded by `deadline` on
    /// [`monotonic`](Self::monotonic): the future's output when it completes
    /// first, [`Elapsed`] once the reading reaches the deadline, as
    /// [`sleep_until`](Self::sleep_until) reaches it. The future is polled
    /// first, so a future that completes as the deadline passes wins. It is
    /// the counterpart of `tokio::time::timeout_at` on the instance's clock.
    pub async fn timeout_at<F: Future>(
        &self,
        deadline: Instant,
        future: F,
    ) -> std::result::Result<F::Output, Elapsed> {
        tokio::select! {
            biased;
            output = future => Ok(output),
            () = self.sleep_until(deadline) => Err(Elapsed),
        }
    }

    /// Waits until the clock has time to give: at once under wall time and
    /// in a domain that has ticked, else at the domain's first tick.
    pub async fn started(&self) {
        if let Source::Domain(domain) = &self.source {
            domain.wait_until(Option::is_some).await;
        }
    }

    /// How many ticks so far came before the tick before them: `0` under
    /// wall time.
    pub fn steps_back(&self) -> u64 {
        match &self.source {
            Source::Wall => 0,
            Source::Domain(domain) => domain.time().map_or(0, |time| time.steps_back),
        }
    }

    /// Waits for the domain's next tick and answers its time in
    /// nanoseconds, whether or not the tick moved the time. Each handle
    /// keeps its own place in the ticks, as a tokio `watch` receiver does:
    /// a tick that landed since this handle last returned answers at once,
    /// with the newest tick. A handle from [`for_node`] starts before the
    /// domain's first tick, so its first call answers at once when the
    /// domain has ticked; a clone starts at the place of the handle it was
    /// cloned from. Pends under wall time, which has no ticks.
    pub async fn next_tick(&mut self) -> u64 {
        match &mut self.source {
            Source::Wall => pending().await,
            Source::Domain(domain) => domain.next_tick().await,
        }
    }

    /// The steps of a loop that runs every `period` on this clock. See
    /// [`Steps`] for the rule of each binding; a zero period is
    /// [`ZeroPeriod`].
    pub fn steps(&self, period: Duration) -> std::result::Result<Steps, ZeroPeriod> {
        Steps::new(&self.source, period)
    }
}

/// The simulated time the instance's clock has read from its domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DomainTime {
    /// The newest tick, in nanoseconds since the Unix epoch.
    newest_ns: u64,
    /// The simulated time passed since the first tick.
    passed: Duration,
    /// [`Self::passed`] before the newest tick that passed time.
    passed_before_newest: Duration,
    /// How many ticks so far came before the tick before them.
    steps_back: u64,
}

impl DomainTime {
    /// The time after `time` reads the tick `time_ns`. Time passes at a tick
    /// later than the newest one, and a tick before the newest one counts a
    /// step back.
    fn after_tick(time: Option<Self>, time_ns: u64) -> Self {
        let Some(time) = time else {
            return Self {
                newest_ns: time_ns,
                passed: Duration::ZERO,
                passed_before_newest: Duration::ZERO,
                steps_back: 0,
            };
        };
        if time_ns <= time.newest_ns {
            return Self {
                newest_ns: time_ns,
                steps_back: time.steps_back + u64::from(time_ns < time.newest_ns),
                ..time
            };
        }
        let advance = Duration::from_nanos(time_ns - time.newest_ns);
        Self {
            newest_ns: time_ns,
            passed: time.passed.saturating_add(advance),
            passed_before_newest: time.passed,
            ..time
        }
    }
}

/// Whether a reading has reached `point`, within [`REACHED_WITHIN`].
fn reached<T>(point: T, reading: T) -> bool
where
    T: Copy + PartialOrd + std::ops::Add<Duration, Output = T>,
{
    point <= reading + REACHED_WITHIN
}

/// Writes the tick `time_ns` into the instance's clock and wakes every handle
/// that waits on it.
fn commit_tick(time: &watch::Sender<Option<DomainTime>>, time_ns: u64) {
    time.send_modify(|time| *time = Some(DomainTime::after_tick(*time, time_ns)));
}

/// A handle onto the instance's clock in a domain.
#[derive(Debug, Clone)]
struct DomainClock {
    /// The monotonic reading before the first tick.
    origin: Instant,
    time: watch::Receiver<Option<DomainTime>>,
}

impl DomainClock {
    fn time(&self) -> Option<DomainTime> {
        *self.time.borrow()
    }

    /// The monotonic reading at `time`.
    fn reading(&self, time: Option<DomainTime>) -> Instant {
        self.origin + time.map_or(Duration::ZERO, |time| time.passed)
    }

    /// Waits until the clock's time meets `condition`, at once when it
    /// already does. Pends once the clock's writers are gone.
    async fn wait_until(&self, condition: impl FnMut(&Option<DomainTime>) -> bool) {
        let mut time = self.time.clone();
        if time.wait_for(condition).await.is_err() {
            pending::<()>().await;
        }
    }

    /// Waits for a tick this handle has not seen and answers the newest.
    async fn next_tick(&mut self) -> u64 {
        loop {
            self.changed().await;
            if let Some(time) = *self.time.borrow_and_update() {
                return time.newest_ns;
            }
        }
    }

    /// The clock's time, marked seen by this handle.
    fn time_seen(&mut self) -> Option<DomainTime> {
        *self.time.borrow_and_update()
    }

    /// Waits for a write this handle has not seen. Pends once the clock's
    /// writers are gone.
    async fn changed(&mut self) {
        if self.time.changed().await.is_err() {
            pending::<()>().await;
        }
    }
}

/// The clock of one node, held by its runner: what its domain's ticks have
/// told it, read by every [`PeppyClock`] the node builds and written by the
/// node's feeder of ticks or by its [`ClockPublisher`].
#[derive(Debug)]
pub(crate) struct ClockCell {
    time: watch::Sender<Option<DomainTime>>,
    origin: Instant,
    /// The task that writes each tick of a consumed domain as it lands,
    /// started by the node's first [`for_node`].
    feeder: OnceCell<TaskHandle<()>>,
}

impl ClockCell {
    pub(crate) fn new() -> Self {
        Self {
            time: watch::Sender::new(None),
            origin: tokio::time::Instant::now().into_std(),
            feeder: OnceCell::new(),
        }
    }

    /// A handle that has not returned a tick yet: its first
    /// [`PeppyClock::next_tick`] answers at once when the domain has ticked.
    fn domain_clock(&self) -> DomainClock {
        let mut time = self.time.subscribe();
        if time.borrow().is_some() {
            time.mark_changed();
        }
        DomainClock {
            origin: self.origin,
            time,
        }
    }

    /// Starts the node's feeder of `domain`'s ticks, once per node.
    async fn feed_from(
        &self,
        node_runner: &NodeRunner,
        domain: &ClockDomainId,
        publisher: &ProducerRef,
    ) -> Result<()> {
        self.feeder
            .get_or_try_init(async || {
                let mut subscription =
                    subscribe_domain(node_runner, domain, publisher, TopicBuffer::Backpressure)
                        .await?;
                let ticks_end = TicksEnd {
                    domain: domain.to_string(),
                    publisher: publisher.instance_id.clone(),
                    node: node_runner.failure().clone(),
                };
                Ok::<_, Error>(spawn(feed_ticks(
                    async move || {
                        let message = subscription.on_next_message().await?;
                        Some(ClockTick::decode(message.payload_bytes().as_ref()))
                    },
                    self.time.clone(),
                    ticks_end,
                )))
            })
            .await?;
        Ok(())
    }
}

impl Drop for ClockCell {
    /// Stops the feeder: tokio's `JoinHandle` only detaches on drop.
    fn drop(&mut self) {
        if let Some(feeder) = self.feeder.get() {
            feeder.abort();
        }
    }
}

/// The domain whose ticks a feeder writes, and the node their end fails.
struct TicksEnd {
    domain: String,
    publisher: String,
    node: NodeFailure,
}

/// Writes each tick that `next_tick` decodes into the instance's clock as it
/// lands, until the ticks end. A tick that does not decode is left out, with
/// a warning at most every [`UNDECODABLE_TICK_WARN_PERIOD`]. Ticks that end
/// while the node runs leave its time standing still for good, so they end
/// the node with [`Error::ClockTicksEnded`]; an end during the node's
/// shutdown, which closes the subscription, ends nothing.
async fn feed_ticks(
    mut next_tick: impl AsyncFnMut() -> Option<core_node_api::Result<ClockTick>>,
    time: watch::Sender<Option<DomainTime>>,
    ticks_end: TicksEnd,
) {
    let mut undecodable = UndecodableTicks::default();
    while let Some(decoded) = next_tick().await {
        match decoded {
            Ok(tick) => commit_tick(&time, tick.time()),
            Err(error) => {
                if let Some(left_out) = undecodable.left_out(tokio::time::Instant::now()) {
                    warn!(
                        left_out,
                        %error,
                        "ticks of the instance's clock did not decode and are left out"
                    );
                }
            }
        }
    }
    if ticks_end.node.is_shutting_down() {
        return;
    }
    ticks_end.node.raise(Error::ClockTicksEnded {
        domain: ticks_end.domain,
        publisher: ticks_end.publisher,
    });
}

/// How often the feeder of the instance's clock warns of ticks it leaves out.
const UNDECODABLE_TICK_WARN_PERIOD: Duration = Duration::from_secs(10);

/// The ticks a feeder left out since its last warning, and when it warned.
#[derive(Debug, Default)]
struct UndecodableTicks {
    since_warning: u64,
    warned_at: Option<tokio::time::Instant>,
}

impl UndecodableTicks {
    /// Counts one tick left out at `now`, and answers the count a warning
    /// due now reports, the first warning at once and the next once
    /// [`UNDECODABLE_TICK_WARN_PERIOD`] has passed.
    fn left_out(&mut self, now: tokio::time::Instant) -> Option<u64> {
        self.since_warning += 1;
        if self
            .warned_at
            .is_some_and(|warned_at| now.duration_since(warned_at) < UNDECODABLE_TICK_WARN_PERIOD)
        {
            return None;
        }
        self.warned_at = Some(now);
        Some(std::mem::take(&mut self.since_warning))
    }
}

/// Build a [`PeppyClock`] for `node_runner` from the clock its deployment
/// bound it to.
///
/// The node's first call as a consumer of a domain starts its one feeder of
/// that domain's ticks, so the first `now_ns()` after a tick lands returns
/// without setup latency. Ticks that stop reaching the node while it runs
/// end it with [`Error::ClockTicksEnded`]. A publisher opens nothing: it
/// reads what its own [`ClockPublisher::publish`] commits.
pub async fn for_node(node_runner: &NodeRunner) -> Result<PeppyClock> {
    let cell = node_runner.clock_cell();
    let source = match node_runner.processor().clock() {
        ClockBinding::Wall => Source::Wall,
        ClockBinding::Sim {
            role: ClockRole::Publisher,
            ..
        } => Source::Domain(cell.domain_clock()),
        ClockBinding::Sim {
            domain,
            role: ClockRole::Consumer { publisher },
        } => {
            cell.feed_from(node_runner, domain, publisher).await?;
            Source::Domain(cell.domain_clock())
        }
    };
    Ok(PeppyClock { source })
}

/// The wire target a domain's ticks are published on: the `clock` topic of
/// the machine hosting the domain, exactly where that machine's daemon
/// publishes its own wall ticks. The `link_id` segment tells the two apart: a
/// domain's carries its name and incarnation, the daemon's is the reserved
/// default, and each subscription names the one it reads.
fn domain_target(domain: &ClockDomainId) -> Result<SenderTarget> {
    Ok(SenderTarget::node(
        domain.core_node.as_str(),
        names::CORE_NODE_TAG,
    )?)
}

/// Subscribe to `domain`'s stream, pinned to the instance that publishes it,
/// on the node's own session.
async fn subscribe_domain(
    node_runner: &NodeRunner,
    domain: &ClockDomainId,
    publisher: &ProducerRef,
    buffer: TopicBuffer,
) -> Result<Subscription> {
    let processor = node_runner.processor();
    subscribe_pinned_domain(
        node_runner.messenger(),
        processor.bound_core_node(),
        processor.bound_instance_id(),
        domain,
        publisher,
        buffer,
    )
    .await
}

/// Subscribe to one domain's tick stream from outside a node runtime.
///
/// A node reads its own clock through [`for_node`], which needs no argument
/// because its binding says which domain and whose ticks. This is the same
/// subscription for a caller that holds only a messenger: the daemon hosting a
/// domain watches it this way, so `peppy clock list` can say whether the
/// domain has published an instant and what it was. The subscription keeps
/// backpressure: its caller reads every tick as it lands.
pub async fn subscribe_domain_stream(
    messenger: &crate::MessengerHandle,
    as_core_node: &str,
    as_instance_id: &str,
    domain: &ClockDomainId,
    publisher: &ProducerRef,
) -> Result<Subscription> {
    subscribe_pinned_domain(
        messenger,
        as_core_node,
        as_instance_id,
        domain,
        publisher,
        TopicBuffer::Backpressure,
    )
    .await
}

/// The subscription to `domain`'s stream that [`subscribe_domain`] and
/// [`subscribe_domain_stream`] open, held in `buffer`.
async fn subscribe_pinned_domain(
    messenger: &crate::MessengerHandle,
    as_core_node: &str,
    as_instance_id: &str,
    domain: &ClockDomainId,
    publisher: &ProducerRef,
    buffer: TopicBuffer,
) -> Result<Subscription> {
    TopicMessenger::subscribe_publisher_pinned(
        messenger,
        as_core_node,
        as_instance_id,
        publisher,
        domain_target(domain)?,
        &domain.link_id(),
        TopicId::Clock.name(),
        QoSProfile::SensorData,
        buffer,
    )
    .await
}

/// Subscribe to the ticks of this instance's own clock.
///
/// Under wall time that is the bound core node's periodic `clock` topic, on
/// the reserved default `link_id` its daemon publishes under, so a domain
/// hosted on that machine stays out of this stream. Under a simulated domain
/// it is that domain's stream, whichever machine its publisher runs on, so a
/// source reading this sees exactly what it sent.
///
/// The subscription lives on the node's own session, and `buffer` holds the
/// ticks the caller has not read yet. With [`TopicBuffer::KeepLatest`] it
/// keeps the newest ticks and drops the oldest unread one when full, so a
/// caller that reads late, or stops reading, holds up nothing. With
/// [`TopicBuffer::Backpressure`] a full subscription waits for the caller,
/// and what waits with it depends on where the ticks come from. Ticks that
/// arrive over a connection (wall time, or a domain this node consumes) hold
/// up every message that arrives over that connection. When the node
/// publishes its domain itself, its own publish call waits, because the
/// session hands a publish to its own subscriptions inside the publish.
pub async fn subscribe(node_runner: &NodeRunner, buffer: TopicBuffer) -> Result<ClockSubscription> {
    let processor = node_runner.processor();
    let inner = match processor.clock().clone() {
        ClockBinding::Wall => {
            crate::core_node::subscribe_core_topic(node_runner, TopicId::Clock.name(), buffer)
                .await?
        }
        ClockBinding::Sim { domain, role } => {
            let publisher = match role {
                ClockRole::Publisher => {
                    ProducerRef::new(processor.bound_core_node(), processor.bound_instance_id())
                }
                ClockRole::Consumer { publisher } => publisher,
            };
            subscribe_domain(node_runner, &domain, &publisher, buffer).await?
        }
    };
    Ok(ClockSubscription { inner })
}

/// The instance that supplies one simulated clock domain.
///
/// Held only by the instance a domain declaration named, so holding one IS
/// being that domain's source. Each `publish` commits the instant locally and
/// sends one tick on the domain's stream; every instance bound to the domain
/// reads that stream, wherever it runs.
#[derive(Debug)]
pub struct ClockPublisher {
    domain: ClockDomainId,
    time: watch::Sender<Option<DomainTime>>,
    publisher: TopicPublisher,
}

impl ClockPublisher {
    /// Builds the publisher for `node_runner` from its resolved binding, or
    /// `None` when its deployment did not name it a domain's publisher. A node
    /// that may or may not be a source branches on this one call.
    pub async fn for_node(node_runner: &NodeRunner) -> Result<Option<Self>> {
        let processor = node_runner.processor();
        let ClockBinding::Sim {
            domain,
            role: ClockRole::Publisher,
        } = processor.clock()
        else {
            return Ok(None);
        };
        let domain = domain.clone();
        let publisher = TopicMessenger::declare_publisher(
            node_runner.messenger(),
            processor.bound_core_node(),
            processor.bound_instance_id(),
            domain_target(&domain)?,
            Some(&domain.link_id()),
            TopicId::Clock.name(),
            QoSProfile::SensorData,
            TopicRetention::LiveOnly,
        )
        .await?;
        Ok(Some(Self {
            domain,
            time: node_runner.clock_cell().time.clone(),
            publisher,
        }))
    }

    /// The domain this instance supplies.
    pub fn domain(&self) -> &ClockDomainId {
        &self.domain
    }

    /// Commits `time_ns` as this domain's current instant and sends it.
    ///
    /// The commit happens first: the source's own clock reads the instant it
    /// is publishing, so it stamps the data it emits for this step with it,
    /// and the waits of its own clock resolve on it.
    pub async fn publish(&self, time_ns: u64) -> Result<()> {
        let tick = ClockTick::new(time_ns);
        commit_tick(&self.time, tick.time());
        self.publisher.publish(tick.encode()?).await
    }
}

fn compute_sync(t0: u64, t1: u64, t2: u64, t3: u64) -> (i64, u64) {
    // i128 widening: subtracting two u64s can underflow, and the standard NTP
    // formula sums two such differences before halving, so it needs headroom.
    // t1/t2 come from an unauthenticated peer, so saturate (don't wrap) on the
    // narrow back to i64/u64: a misbehaving server could otherwise flip signs.
    let (t0, t1, t2, t3) = (
        i128::from(t0),
        i128::from(t1),
        i128::from(t2),
        i128::from(t3),
    );
    let offset = i128::midpoint(t1 - t0, t2 - t3);
    let delay = (t3 - t0) - (t2 - t1);

    #[expect(
        clippy::cast_possible_truncation,
        reason = "the clamp bounds the value to the range of `i64`"
    )]
    let offset = offset.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the clamp bounds the value to the range of `u64`"
    )]
    let delay = delay.clamp(0, i128::from(u64::MAX)) as u64;
    (offset, delay)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::CancellationToken;
    use futures::FutureExt;
    use std::assert_matches;

    const SECOND: Duration = Duration::from_secs(1);

    /// A clock bound to a domain, with the cell its ticks are written to, as
    /// a node's feeder or its publisher writes them.
    fn domain_clock() -> (ClockCell, PeppyClock) {
        let cell = ClockCell::new();
        let clock = PeppyClock {
            source: Source::Domain(cell.domain_clock()),
        };
        (cell, clock)
    }

    /// The domain's first tick, in nanoseconds since the Unix epoch.
    const FIRST_TICK_NS: u64 = 1_000_000_000;
    const SECOND_NS: u64 = 1_000_000_000;

    /// Writes the tick `secs` seconds after the domain's first tick.
    fn tick_at(cell: &ClockCell, secs: u64) {
        commit_tick(&cell.time, FIRST_TICK_NS + secs * SECOND_NS);
    }

    #[test]
    fn peppy_clock_wall_returns_a_value() {
        let now = PeppyClock::wall()
            .now_ns()
            .expect("wall should always succeed");
        assert!(now > 0);
    }

    #[test]
    fn wall_now_ns_is_past_2020_and_non_decreasing() {
        // Deterministic without sleeping: assert only invariants true of any
        // real clock: a timestamp past 2020-01-01 (1_577_836_800 s) and a
        // monotonic-ish non-regression between two back-to-back reads.
        const Y2020_NS: u64 = 1_577_836_800_000_000_000;
        let first = wall_now_ns().expect("clock read");
        let second = wall_now_ns().expect("clock read");
        assert!(first >= Y2020_NS, "clock before 2020: {first}");
        assert!(second >= first, "clock went backwards: {first} -> {second}");
    }

    #[tokio::test(start_paused = true)]
    async fn the_wall_monotonic_reading_is_the_machines_through_tokio() {
        let clock = PeppyClock::wall();
        let before = clock.monotonic();
        assert_eq!(before, tokio::time::Instant::now().into_std());
        tokio::time::advance(5 * SECOND).await;
        assert_eq!(clock.monotonic() - before, 5 * SECOND);
    }

    #[test]
    fn a_wall_clock_has_no_origin() {
        assert_eq!(PeppyClock::wall().origin(), None);
    }

    #[test]
    fn a_domain_origin_is_its_reading_before_the_first_tick_and_stays() {
        let (cell, clock) = domain_clock();
        assert_eq!(clock.origin(), Some(clock.monotonic()));
        tick_at(&cell, 0);
        tick_at(&cell, 2);
        assert_eq!(clock.origin(), Some(cell.origin));
        assert_eq!(clock.monotonic(), cell.origin + 2 * SECOND);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wall_sleep_resolves_at_its_deadline() {
        let clock = PeppyClock::wall();
        let deadline = clock.monotonic() + 3 * SECOND;
        clock.sleep_until(deadline).await;
        assert_eq!(clock.monotonic(), deadline);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wall_clock_is_started_never_steps_back_and_has_no_ticks() {
        let mut clock = PeppyClock::wall();
        clock
            .started()
            .now_or_never()
            .expect("wall time is there at once");
        assert_eq!(clock.steps_back(), 0);
        let mut next_tick = Box::pin(clock.next_tick());
        assert!((&mut next_tick).now_or_never().is_none());
        tokio::time::advance(60 * SECOND).await;
        assert!(next_tick.now_or_never().is_none(), "wall time has no ticks");
    }

    #[test]
    fn a_domain_reports_not_ready_until_its_first_tick() {
        let (cell, clock) = domain_clock();
        let error = clock.now_ns().expect_err("no tick yet");
        assert_matches!(error, Error::ClockNotReady, "got {error:?}");
        let error = clock.now().expect_err("no tick yet");
        assert_matches!(error, Error::ClockNotReady, "got {error:?}");
        tick_at(&cell, 0);
        assert_eq!(clock.now_ns().expect("ticked"), FIRST_TICK_NS);
    }

    #[test]
    fn now_is_the_newest_tick_as_a_system_time() {
        let (cell, clock) = domain_clock();
        tick_at(&cell, 2);
        assert_eq!(
            clock.now().expect("ticked"),
            UNIX_EPOCH + Duration::from_nanos(FIRST_TICK_NS) + 2 * SECOND
        );
    }

    #[test]
    fn undecodable_ticks_warn_at_once_then_at_most_once_a_period() {
        let start = tokio::time::Instant::now();
        let mut undecodable = UndecodableTicks::default();
        assert_eq!(undecodable.left_out(start), Some(1));
        assert_eq!(undecodable.left_out(start + SECOND), None);
        assert_eq!(undecodable.left_out(start + 2 * SECOND), None);
        assert_eq!(
            undecodable.left_out(start + UNDECODABLE_TICK_WARN_PERIOD),
            Some(3),
            "the warning counts the ticks left out since the last one"
        );
        assert_eq!(
            undecodable.left_out(start + UNDECODABLE_TICK_WARN_PERIOD + SECOND),
            None
        );
    }

    /// Feeds `cell` the ticks at `secs` after the domain's first, then the
    /// end of the ticks, for the node that `node` fails.
    async fn feed_then_end(cell: &ClockCell, secs: &[u64], node: &NodeFailure) {
        let mut ticks = secs
            .iter()
            .map(|secs| Ok(ClockTick::new(FIRST_TICK_NS + secs * SECOND_NS)));
        let ticks_end = TicksEnd {
            domain: "robot@machine".to_string(),
            publisher: "simulator".to_string(),
            node: node.clone(),
        };
        feed_ticks(async || ticks.next(), cell.time.clone(), ticks_end).await;
    }

    #[tokio::test]
    async fn ticks_that_end_while_the_node_runs_end_it_with_a_failure() {
        let (cell, clock) = domain_clock();
        let node = NodeFailure::new(CancellationToken::new());
        feed_then_end(&cell, &[0, 1], &node).await;
        assert_eq!(
            clock.now_ns().expect("ticked"),
            FIRST_TICK_NS + SECOND_NS,
            "the ticks before the end are read"
        );
        assert!(node.is_shutting_down(), "the node stops");
        assert_matches!(
            node.take(),
            Some(Error::ClockTicksEnded { domain, publisher })
                if domain == "robot@machine" && publisher == "simulator"
        );
    }

    #[tokio::test]
    async fn ticks_that_end_as_the_node_shuts_down_end_nothing() {
        let (cell, _clock) = domain_clock();
        let stopping = CancellationToken::new();
        stopping.cancel();
        let node = NodeFailure::new(stopping);
        feed_then_end(&cell, &[0], &node).await;
        assert_matches!(node.take(), None);
    }

    #[test]
    fn the_wall_now_is_the_os_realtime_clock() {
        let reference = SystemTime::now();
        let now = PeppyClock::wall()
            .now()
            .expect("wall should always succeed");
        // The realtime clock may step between the two reads; a second covers
        // any read pair on a working machine.
        let gap = now
            .duration_since(reference)
            .unwrap_or_else(|before| before.duration());
        assert!(gap < SECOND, "{now:?} is {gap:?} from {reference:?}");
    }

    #[test]
    fn the_domain_reading_counts_the_simulated_time_passed_since_the_first_tick() {
        let (cell, clock) = domain_clock();
        assert_eq!(clock.monotonic(), cell.origin, "the origin before a tick");
        tick_at(&cell, 10);
        assert_eq!(clock.monotonic(), cell.origin, "the first tick passes none");
        tick_at(&cell, 12);
        assert_eq!(clock.monotonic(), cell.origin + 2 * SECOND);
    }

    #[test]
    fn a_tick_before_the_tick_before_it_passes_none_and_counts_a_step_back() {
        let (cell, clock) = domain_clock();
        tick_at(&cell, 5);
        tick_at(&cell, 7);
        tick_at(&cell, 3);
        assert_eq!(clock.steps_back(), 1);
        assert_eq!(clock.monotonic(), cell.origin + 2 * SECOND);
        assert_eq!(
            clock.now_ns().expect("ticked"),
            FIRST_TICK_NS + 3_000_000_000
        );
        // Time passes again from the tick that stepped back.
        tick_at(&cell, 4);
        assert_eq!(clock.monotonic(), cell.origin + 3 * SECOND);
        // A tick equal to the newest passes none and is no step back.
        tick_at(&cell, 4);
        assert_eq!(clock.steps_back(), 1);
        assert_eq!(clock.monotonic(), cell.origin + 3 * SECOND);
    }

    #[tokio::test]
    async fn a_domain_starts_at_its_first_tick() {
        let (cell, clock) = domain_clock();
        let mut started = Box::pin(clock.started());
        assert!((&mut started).now_or_never().is_none());
        tick_at(&cell, 0);
        started
            .now_or_never()
            .expect("the first tick starts the clock");
    }

    #[tokio::test]
    async fn a_domain_sleep_resolves_at_the_first_tick_that_reaches_its_deadline() {
        let (cell, clock) = domain_clock();
        tick_at(&cell, 0);
        let deadline = clock.monotonic() + 2 * SECOND;
        let mut sleep = Box::pin(clock.sleep_until(deadline));
        assert!((&mut sleep).now_or_never().is_none());
        tick_at(&cell, 1);
        assert!((&mut sleep).now_or_never().is_none());
        tick_at(&cell, 2);
        sleep.now_or_never().expect("the tick reached the deadline");
    }

    #[tokio::test(start_paused = true)]
    async fn a_wall_timeout_answers_the_future_that_completes_first() {
        let clock = PeppyClock::wall();
        let deadline = clock.monotonic() + SECOND;
        let early = async {
            tokio::time::sleep(SECOND / 2).await;
            7
        };
        assert_eq!(clock.timeout_at(deadline, early).await, Ok(7));
    }

    #[tokio::test(start_paused = true)]
    async fn a_wall_timeout_elapses_at_its_deadline() {
        let clock = PeppyClock::wall();
        let deadline = clock.monotonic() + SECOND;
        assert_eq!(
            clock.timeout_at(deadline, pending::<()>()).await,
            Err(Elapsed)
        );
        assert_eq!(clock.monotonic(), deadline);
    }

    #[tokio::test]
    async fn a_domain_timeout_elapses_at_the_tick_that_passes_its_deadline() {
        let (cell, clock) = domain_clock();
        tick_at(&cell, 0);
        let deadline = clock.monotonic() + 2 * SECOND;
        let mut timeout = Box::pin(clock.timeout_at(deadline, pending::<()>()));
        assert!((&mut timeout).now_or_never().is_none());
        tick_at(&cell, 1);
        assert!((&mut timeout).now_or_never().is_none());
        tick_at(&cell, 3);
        assert_eq!(timeout.now_or_never(), Some(Err(Elapsed)));
    }

    #[tokio::test]
    async fn a_domain_timeout_answers_a_future_that_completes_before_the_deadline() {
        let (cell, clock) = domain_clock();
        tick_at(&cell, 0);
        let (answer, answered) = tokio::sync::oneshot::channel();
        let mut timeout = Box::pin(clock.timeout_at(clock.monotonic() + SECOND, answered));
        assert!((&mut timeout).now_or_never().is_none());
        answer.send(7).expect("the wait listens");
        assert_eq!(timeout.now_or_never(), Some(Ok(Ok(7))));
    }

    #[tokio::test]
    async fn a_future_complete_when_the_deadline_passes_wins() {
        let (cell, clock) = domain_clock();
        tick_at(&cell, 0);
        let deadline = clock.monotonic() + SECOND;
        tick_at(&cell, 2);
        assert_eq!(
            clock
                .timeout_at(deadline, std::future::ready(7))
                .now_or_never(),
            Some(Ok(7))
        );
    }

    #[test]
    fn an_elapsed_wait_reaches_a_peppy_result_through_the_question_mark() {
        fn bounded() -> Result<()> {
            Err(Elapsed)?
        }
        assert_matches!(bounded(), Err(Error::Elapsed(Elapsed)));
    }

    #[tokio::test]
    async fn a_domain_deadline_within_a_microsecond_of_the_reading_is_reached() {
        let (cell, clock) = domain_clock();
        tick_at(&cell, 0);
        let reading = clock.monotonic();
        clock
            .sleep_until(reading + Duration::from_micros(1))
            .now_or_never()
            .expect("a microsecond short counts as reached");
        let mut beyond = Box::pin(clock.sleep_until(reading + Duration::from_nanos(1_001)));
        assert!((&mut beyond).now_or_never().is_none());
    }

    #[tokio::test]
    async fn next_tick_answers_each_tick_this_handle_has_not_seen() {
        let (cell, mut clock) = domain_clock();
        let mut next_tick = Box::pin(clock.next_tick());
        assert!((&mut next_tick).now_or_never().is_none());
        tick_at(&cell, 1);
        assert_eq!(next_tick.now_or_never(), Some(FIRST_TICK_NS + SECOND_NS));
        // Two ticks since the last return: the newest answers at once.
        tick_at(&cell, 2);
        tick_at(&cell, 3);
        assert_eq!(
            clock.next_tick().now_or_never(),
            Some(FIRST_TICK_NS + 3_000_000_000)
        );
        assert!(clock.next_tick().now_or_never().is_none());
        // A tick that does not move the time is still a tick.
        tick_at(&cell, 3);
        assert_eq!(
            clock.next_tick().now_or_never(),
            Some(FIRST_TICK_NS + 3_000_000_000)
        );
    }

    #[tokio::test]
    async fn each_handle_keeps_its_own_place_in_the_ticks() {
        let (cell, mut first) = domain_clock();
        let mut second = first.clone();
        tick_at(&cell, 1);
        assert!(first.next_tick().now_or_never().is_some());
        assert!(first.next_tick().now_or_never().is_none());
        assert!(
            second.next_tick().now_or_never().is_some(),
            "a clone sees the tick its original took"
        );
        let mut third = first.clone();
        assert!(
            third.next_tick().now_or_never().is_none(),
            "a clone starts at the place of its original"
        );
    }

    #[tokio::test]
    async fn a_new_handle_on_a_domain_that_ticked_answers_its_first_next_tick_at_once() {
        let cell = ClockCell::new();
        tick_at(&cell, 1);
        let mut clock = PeppyClock {
            source: Source::Domain(cell.domain_clock()),
        };
        assert_eq!(
            clock.next_tick().now_or_never(),
            Some(FIRST_TICK_NS + SECOND_NS)
        );
    }

    #[tokio::test]
    async fn every_wait_pends_once_the_clock_has_no_writer() {
        let (cell, mut clock) = domain_clock();
        drop(cell);
        assert!(clock.started().now_or_never().is_none());
        assert!(
            clock
                .sleep_until(clock.monotonic() + SECOND)
                .now_or_never()
                .is_none()
        );
        assert!(clock.next_tick().now_or_never().is_none());
    }
}

#[cfg(test)]
mod clock_source_tests {
    use super::*;

    #[test]
    fn wall_clock_source_returns_a_value() {
        let now = WallClockSource.now_ns().expect("system clock available");
        assert!(now > 0);
    }
}

#[cfg(test)]
mod clock_request_tests {
    use super::*;
    use bytes::Bytes;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const CALLER_INSTANCE: &str = "caller_inst";

    /// Answers its first `ready_reads` reads with `100 + read index` and every
    /// later read with `NotReady`, so a test picks which stamp fails.
    struct ClockReadyFor {
        ready_reads: usize,
        reads: AtomicUsize,
    }

    impl ClockReadyFor {
        fn new(ready_reads: usize) -> Self {
            Self {
                ready_reads,
                reads: AtomicUsize::new(0),
            }
        }
    }

    impl ClockSource for ClockReadyFor {
        fn now_ns(&self) -> std::result::Result<u64, ClockSourceError> {
            let read = self.reads.fetch_add(1, Ordering::Relaxed);
            if read >= self.ready_reads {
                return Err(ClockSourceError::NotReady);
            }
            Ok(100 + read as u64)
        }
    }

    fn clock_request_context(payload: Bytes) -> ServiceRequestContext {
        ServiceRequestContext::new(
            pmi::TopicMessage::from_parts(
                "caller_core".to_string(),
                CALLER_INSTANCE.to_string(),
                payload,
            ),
            "request".to_string(),
            "_".to_string(),
        )
    }

    fn encoded_clock_request(client_send_time: u64) -> Bytes {
        ClockRequest::new(client_send_time)
            .encode()
            .expect("clock request encodes")
            .into_inner()
    }

    fn assert_failure(result: ServiceAnswer, expected_kind: &str, expected_message: &str) {
        match result {
            Err(failure) => {
                assert_eq!(failure.kind().as_str(), expected_kind);
                assert_eq!(failure.message(), expected_message);
            }
            Ok(payload) => panic!("expected an error reply, got {payload:?}"),
        }
    }

    #[test]
    fn a_ready_clock_answers_with_both_server_stamps() {
        let source = ClockReadyFor::new(2);
        let payload =
            handle_clock_request(&source, clock_request_context(encoded_clock_request(7)))
                .expect("a ready clock answers");
        let response = ClockResponse::decode(payload.as_ref()).expect("response decodes");
        assert_eq!(response, ClockResponse::new(7, 100, 101));
    }

    #[test]
    fn a_clock_not_ready_at_the_receive_stamp_fails_with_a_precondition() {
        let source = ClockReadyFor::new(0);
        let result = handle_clock_request(&source, clock_request_context(encoded_clock_request(7)));
        assert_failure(
            result,
            "precondition_failed",
            &ClockSourceError::NotReady.to_string(),
        );
    }

    #[test]
    fn a_clock_not_ready_at_the_send_stamp_fails_with_a_precondition_once() {
        let source = ClockReadyFor::new(1);
        let result = handle_clock_request(&source, clock_request_context(encoded_clock_request(7)));
        assert_failure(
            result,
            "precondition_failed",
            &ClockSourceError::NotReady.to_string(),
        );
    }

    #[test]
    fn an_undecodable_request_is_rejected_with_the_decode_error_of_its_caller() {
        let source = ClockReadyFor::new(2);
        let garbage = Bytes::from_static(b"\x01");
        let decode_error = ClockRequest::decode(garbage.as_ref())
            .expect_err("one byte is no capnp message")
            .to_string();
        let result = handle_clock_request(&source, clock_request_context(garbage));
        assert_failure(
            result,
            "rejected",
            &format!("invalid clock request from {CALLER_INSTANCE}: {decode_error}"),
        );
    }
}

#[cfg(test)]
mod compute_sync_tests {
    use super::compute_sync;

    #[test]
    fn zero_offset_zero_delay() {
        let (offset, delay) = compute_sync(100, 100, 100, 100);
        assert_eq!(offset, 0);
        assert_eq!(delay, 0);
    }

    #[test]
    fn local_clock_lags_by_50_ns_with_no_delay() {
        // Local at t0=100, server stamps t1=t2=150 instantly, response at t3=100.
        // offset = ((150-100) + (150-100)) / 2 = 50.
        let (offset, delay) = compute_sync(100, 150, 150, 100);
        assert_eq!(offset, 50);
        assert_eq!(delay, 0);
    }

    #[test]
    fn symmetric_round_trip_with_offset() {
        // Local at t0=0; one-way delay = 10 ns; server processing = 5 ns;
        // server clock leads local by 100 ns.
        // t1 = 0 + 10 + 100 = 110
        // t2 = 110 + 5     = 115
        // t3 = 0 + 10 + 5 + 10 = 25
        // offset = ((110 - 0) + (115 - 25)) / 2 = (110 + 90) / 2 = 100.
        // delay  = (25 - 0) - (115 - 110)       = 25 - 5         =  20.
        let (offset, delay) = compute_sync(0, 110, 115, 25);
        assert_eq!(offset, 100);
        assert_eq!(delay, 20);
    }

    #[test]
    fn local_clock_leads_yields_negative_offset() {
        // Local at t0=200; server clock trails by 100 ns; instantaneous link.
        // t1 = t2 = 100, t3 = 200. offset = ((100-200)+(100-200))/2 = -100.
        let (offset, _) = compute_sync(200, 100, 100, 200);
        assert_eq!(offset, -100);
    }

    #[test]
    fn compute_sync_clamps_offset_overflow() {
        // Adversarial peer returns t1 = t2 = u64::MAX with a normal local clock.
        // Raw offset is ~u64::MAX (≈1.8e19), well above i64::MAX (≈9.2e18):
        // narrowing without clamping would wrap to a negative value.
        let (offset, _) = compute_sync(0, u64::MAX, u64::MAX, 0);
        assert_eq!(offset, i64::MAX);
    }

    #[test]
    fn compute_sync_clamps_delay_overflow() {
        // delay = (t3 - t0) - (t2 - t1) = u64::MAX - (-u64::MAX) = 2*u64::MAX
        // in i128, which exceeds u64::MAX, so saturate rather than wrap.
        let (_, delay) = compute_sync(0, u64::MAX, 0, u64::MAX);
        assert_eq!(delay, u64::MAX);
    }

    #[test]
    fn compute_sync_clamps_negative_offset_overflow() {
        // A peer stamping t1 = t2 = 0 against a local clock at u64::MAX gives
        // a raw offset of -u64::MAX, below i64::MIN.
        let (offset, _) = compute_sync(u64::MAX, 0, 0, u64::MAX);
        assert_eq!(offset, i64::MIN);
    }

    #[test]
    fn compute_sync_clamps_negative_delay_to_zero() {
        // A peer claiming more processing time (t2 - t1) than the whole round
        // trip (t3 - t0) gives a negative raw delay.
        let (_, delay) = compute_sync(0, 0, u64::MAX, 0);
        assert_eq!(delay, 0);
    }
}
