//! Python bindings for the `clock` wire types, the high-level
//! `synchronize` helper and an instance's own clock.
//!
//! Mirrors `core_node_api::encoding::clock::{ClockRequest, ClockResponse,
//! ClockTick}` and `peppylib::clock::{ClockSync, synchronize, PeppyClock,
//! Steps, Step}`.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use core_node_api::encoding::{ClockRequest, ClockResponse, ClockTick};
use peppylib::clock::{
    ClockPublisher, ClockSync, PeppyClock, Steps, for_node, subscribe, synchronize,
};
use peppylib::messaging::Subscription;
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use tokio::sync::Mutex;

use crate::messaging::{
    PyTopicBuffer, decode_err, encoded_to_py_bytes, future_into_py_unit,
    optional_duration_from_secs_f64, to_py_err,
};
use crate::runtime::PyNodeRunner;

/// Request side of the NTP-style 4-timestamp exchange.
///
/// Carries `client_send_time` (`t0`), the client's local clock just before
/// the request goes on the wire. Encoders/decoders use the same capnp wire
/// schema as the Rust [`ClockRequest`].
#[pyclass(name = "ClockRequest")]
#[derive(Debug, Clone)]
pub struct PyClockRequest {
    inner: ClockRequest,
}

impl From<ClockRequest> for PyClockRequest {
    fn from(inner: ClockRequest) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyClockRequest {
    #[new]
    fn new(client_send_time: u64) -> Self {
        Self {
            inner: ClockRequest::new(client_send_time),
        }
    }

    #[getter]
    fn client_send_time(&self) -> u64 {
        self.inner.client_send_time
    }

    fn encode<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        encoded_to_py_bytes(py, "ClockRequest", self.inner.encode())
    }

    #[staticmethod]
    fn decode(data: &[u8]) -> PyResult<Self> {
        ClockRequest::decode(data)
            .map(Self::from)
            .map_err(|e| decode_err("ClockRequest", &e))
    }
}

/// Response side of the NTP-style 4-timestamp exchange.
///
/// Carries the echoed `client_send_time` (`t0`), `server_recv_time` (`t1`),
/// and `server_send_time` (`t2`). `t3` is the client's local time on receive,
/// which never goes on the wire.
#[pyclass(name = "ClockResponse")]
#[derive(Debug, Clone)]
pub struct PyClockResponse {
    inner: ClockResponse,
}

impl From<ClockResponse> for PyClockResponse {
    fn from(inner: ClockResponse) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyClockResponse {
    #[new]
    fn new(client_send_time: u64, server_recv_time: u64, server_send_time: u64) -> Self {
        Self {
            inner: ClockResponse::new(client_send_time, server_recv_time, server_send_time),
        }
    }

    #[getter]
    fn client_send_time(&self) -> u64 {
        self.inner.client_send_time
    }

    #[getter]
    fn server_recv_time(&self) -> u64 {
        self.inner.server_recv_time
    }

    #[getter]
    fn server_send_time(&self) -> u64 {
        self.inner.server_send_time
    }

    fn encode<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        encoded_to_py_bytes(py, "ClockResponse", self.inner.encode())
    }

    #[staticmethod]
    fn decode(data: &[u8]) -> PyResult<Self> {
        ClockResponse::decode(data)
            .map(Self::from)
            .map_err(|e| decode_err("ClockResponse", &e))
    }
}

/// One-way snapshot tick published periodically on the `clock` topic.
///
/// Use [`PyClockResponse`] (the request/response service via
/// [`synchronize`]) when you need to bound staleness with an NTP-style
/// round-trip exchange.
#[pyclass(name = "ClockTick")]
#[derive(Debug, Clone)]
pub struct PyClockTick {
    inner: ClockTick,
}

impl From<ClockTick> for PyClockTick {
    fn from(inner: ClockTick) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyClockTick {
    #[new]
    fn new(time: u64) -> Self {
        Self {
            inner: ClockTick::new(time),
        }
    }

    #[getter]
    fn time(&self) -> u64 {
        self.inner.time()
    }

    fn encode<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        encoded_to_py_bytes(py, "ClockTick", self.inner.encode())
    }

    #[staticmethod]
    fn decode(data: &[u8]) -> PyResult<Self> {
        ClockTick::decode(data)
            .map(Self::from)
            .map_err(|e| decode_err("ClockTick", &e))
    }
}

/// Result of an NTP-style clock-sync exchange.
///
/// Mirrors [`peppylib::clock::ClockSync`]. `synchronize` does not
/// adjust the local clock: it only measures.
#[pyclass(name = "ClockSync")]
#[derive(Debug, Clone)]
pub struct PyClockSync {
    inner: ClockSync,
}

impl From<ClockSync> for PyClockSync {
    fn from(inner: ClockSync) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyClockSync {
    /// `local + offset_ns ≈ core_node`. Signed because the local clock can
    /// lead the core node's clock.
    #[getter]
    fn offset_ns(&self) -> i64 {
        self.inner.offset_ns
    }

    /// Round-trip network delay observed during the exchange.
    #[getter]
    fn round_trip_delay_ns(&self) -> u64 {
        self.inner.round_trip_delay_ns
    }

    /// Raw wire response, exposed for callers that want the individual t0/t1/t2.
    #[getter]
    fn raw(&self) -> PyClockResponse {
        PyClockResponse::from(self.inner.raw.clone())
    }
}

/// Perform an NTP-style clock-sync exchange with `node_runner`'s bound core
/// node.
///
/// Python equivalent of `peppylib::clock::synchronize`.
#[pyfunction]
#[pyo3(name = "synchronize", signature = (node_runner, response_timeout_secs=None))]
fn synchronize_clock<'py>(
    py: Python<'py>,
    node_runner: &PyNodeRunner,
    response_timeout_secs: Option<f64>,
) -> PyResult<Bound<'py, PyAny>> {
    let runner = Arc::clone(&node_runner.inner);
    let timeout = optional_duration_from_secs_f64("response_timeout_secs", response_timeout_secs)?;
    crate::py_future::future_into_py(py, async move {
        let sync = synchronize(&runner, timeout).await.map_err(to_py_err)?;
        Ok(PyClockSync::from(sync))
    })
}

/// Long-lived subscription to the periodic `/clock` topic.
///
/// Wraps the raw [`Subscription`] (not the Rust `ClockSubscription` adapter)
/// so the Python lock guards the same inner state as
/// [`crate::messaging::PySubscription`], with no double-mutex layering.
#[derive(Debug)]
#[pyclass(name = "ClockSubscription")]
pub struct PyClockSubscription {
    inner: Arc<Mutex<Subscription>>,
}

#[pymethods]
impl PyClockSubscription {
    /// Wait for the next tick. Returns `None` if the subscription closes.
    fn on_next_tick<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(&self.inner);
        crate::py_future::future_into_py(py, async move {
            let mut guard = inner.lock().await;
            match guard.on_next_message().await {
                Some(message) => {
                    let tick = ClockTick::decode(message.payload_bytes().as_ref())
                        .map_err(|e| decode_err("ClockTick", &e))?;
                    Ok(Some(PyClockTick::from(tick)))
                }
                None => Ok(None),
            }
        })
    }
}

/// Subscribe to the ticks of `node_runner`'s own clock, held in `buffer`
/// until read. `TopicBuffer.KeepLatest` keeps the newest ticks and drops the
/// oldest unread one when full, so it holds up nothing.
/// `TopicBuffer.Backpressure` waits for the reader: ticks that arrive over a
/// connection (wall time, or a domain the node consumes) hold up every
/// message that arrives over that connection, and when the node publishes
/// its domain itself, its own publish call waits.
///
/// Python equivalent of `peppylib::clock::subscribe`.
#[pyfunction]
#[pyo3(name = "subscribe_clock")]
fn subscribe_clock_py<'py>(
    py: Python<'py>,
    node_runner: &PyNodeRunner,
    buffer: PyTopicBuffer,
) -> PyResult<Bound<'py, PyAny>> {
    let runner = Arc::clone(&node_runner.inner);
    crate::py_future::future_into_py(py, async move {
        let sub = subscribe(&runner, buffer.into())
            .await
            .map_err(to_py_err)?
            .into_inner();
        Ok(PyClockSubscription {
            inner: Arc::new(Mutex::new(sub)),
        })
    })
}

/// How Python reads a clock's monotonic instants: as seconds, through one
/// instant and the seconds it reads as.
#[derive(Debug, Clone, Copy)]
struct Scale {
    instant: Instant,
    secs: f64,
}

/// The wall scale, `time.monotonic()`'s, paired once per process with the
/// machine's monotonic clock that a wall [`PeppyClock`] reads.
static WALL_SCALE: OnceLock<Scale> = OnceLock::new();

/// How many pairings [`Scale::wall`] takes. It keeps the tightest, so a
/// thread preempted inside one pairing leaves the scale as it is.
const WALL_PAIRINGS: usize = 8;

impl Scale {
    /// `time.monotonic()`'s scale, from the tightest of [`WALL_PAIRINGS`]
    /// pairings.
    fn wall(py: Python<'_>) -> PyResult<Self> {
        if let Some(scale) = WALL_SCALE.get() {
            return Ok(*scale);
        }
        let monotonic = py.import("time")?.getattr("monotonic")?;
        let pairings = (0..WALL_PAIRINGS)
            .map(|_| Self::wall_pairing(&monotonic))
            .collect::<PyResult<Vec<_>>>()?;
        let tightest = pairings
            .into_iter()
            .min_by_key(|(bracket, _)| *bracket)
            .map(|(_, scale)| scale)
            .expect("WALL_PAIRINGS takes at least one pairing");
        Ok(*WALL_SCALE.get_or_init(|| tightest))
    }

    /// One reading of `time.monotonic()` taken between two readings of the
    /// machine's monotonic clock, paired with their midpoint, and the span
    /// between those two readings.
    fn wall_pairing(monotonic: &Bound<'_, PyAny>) -> PyResult<(Duration, Self)> {
        let before = Instant::now();
        let secs = monotonic.call0()?.extract::<f64>()?;
        let bracket = before.elapsed();
        Ok((
            bracket,
            Self {
                instant: before + bracket / 2,
                secs,
            },
        ))
    }

    /// The scale of `clock`: seconds since its domain's origin, or `wall`.
    fn of(clock: &PeppyClock, wall: Self) -> Self {
        clock.origin().map_or(wall, |origin| Self {
            instant: origin,
            secs: 0.0,
        })
    }

    /// The seconds `instant` reads as.
    fn secs(self, instant: Instant) -> f64 {
        match instant.checked_duration_since(self.instant) {
            Some(after) => self.secs + after.as_secs_f64(),
            None => self.secs - self.instant.duration_since(instant).as_secs_f64(),
        }
    }

    /// The instant a deadline of `secs` stands for. A deadline at or before
    /// the scale's own instant stands for that instant, which every reading
    /// of the clock has reached.
    fn deadline(self, secs: f64) -> PyResult<Instant> {
        if !secs.is_finite() {
            return Err(PyValueError::new_err(format!(
                "deadline_s must be a finite number of seconds, got {secs}"
            )));
        }
        if secs <= self.secs {
            return Ok(self.instant);
        }
        Duration::try_from_secs_f64(secs - self.secs)
            .ok()
            .and_then(|after| self.instant.checked_add(after))
            .ok_or_else(|| {
                PyValueError::new_err(format!("deadline_s {secs} lies beyond the clock's range"))
            })
    }
}

/// The one pending wait of a handle whose waits move its place in time: the
/// next tick of a clock, the next step of a loop.
#[derive(Debug, Default)]
struct OneWait {
    pending: Option<Py<PyAny>>,
}

impl OneWait {
    /// Starts the wait `wait` builds, or raises `RuntimeError` with `refusal`
    /// while the previous one has not finished. A cancelled wait has
    /// finished.
    fn start<'py>(
        &mut self,
        py: Python<'py>,
        refusal: &'static str,
        wait: impl FnOnce() -> PyResult<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        if let Some(pending) = &self.pending
            && !pending
                .bind(py)
                .call_method0(pyo3::intern!(py, "done"))?
                .is_truthy()?
        {
            return Err(PyRuntimeError::new_err(refusal));
        }
        let started = wait()?;
        self.pending = Some(started.clone().unbind());
        Ok(started)
    }
}

/// The instance's own clock. Mirrors [`peppylib::clock::PeppyClock`]: the
/// time to stamp a message with, the monotonic reading behavior times itself
/// on, in seconds, and the waits on that reading. Every handle of a node
/// reads the node's one clock.
///
/// `monotonic()` is on `time.monotonic()`'s scale under wall time and counts
/// the seconds of simulated time passed since a domain's first tick, `0.0`
/// before it. A wait in a domain resolves at a tick. `next_tick` moves this
/// handle's place in the ticks, so one task waits on it at a time; another
/// task takes a handle of its own from `peppygen.clock.init` or [`for_node`].
///
/// Build via [`clock_for_node_py`].
#[derive(Debug)]
#[pyclass(name = "PeppyClock")]
pub struct PyPeppyClock {
    clock: PeppyClock,
    /// The handle whose place `next_tick` moves.
    ticks: Arc<Mutex<PeppyClock>>,
    next_tick_wait: OneWait,
    scale: Scale,
}

impl PyPeppyClock {
    fn new(clock: PeppyClock, wall: Scale) -> Self {
        Self {
            ticks: Arc::new(Mutex::new(clock.clone())),
            next_tick_wait: OneWait::default(),
            scale: Scale::of(&clock, wall),
            clock,
        }
    }
}

#[pymethods]
impl PyPeppyClock {
    /// Read the current time in nanoseconds since the Unix epoch, on this
    /// instance's own clock. Raises `RuntimeError` if its domain has not
    /// ticked yet.
    fn now_ns(&self) -> PyResult<u64> {
        self.clock.now_ns().map_err(to_py_err)
    }

    /// `now_ns` in seconds since the Unix epoch, the type a message's `time`
    /// field carries. Raises as `now_ns` does.
    fn now(&self) -> PyResult<f64> {
        let now = self.clock.now().map_err(to_py_err)?;
        Ok(now
            .duration_since(UNIX_EPOCH)
            .expect("a clock's time is a span after the Unix epoch")
            .as_secs_f64())
    }

    /// The `monotonic()` reading of a simulated domain before its first
    /// tick, `0.0`, or `None` under wall time.
    fn origin(&self) -> Option<f64> {
        self.clock.origin().map(|origin| self.scale.secs(origin))
    }

    /// The monotonic reading, in seconds: `time.monotonic()` under wall
    /// time, the simulated seconds passed since the first tick in a domain.
    /// It never runs backwards.
    fn monotonic(&self) -> f64 {
        self.scale.secs(self.clock.monotonic())
    }

    /// Wait until `monotonic()` reaches `deadline_s`. In a domain it resolves
    /// at the first tick that brings the reading within a microsecond of the
    /// deadline. Raises `ValueError` on a deadline that is not finite.
    fn sleep_until<'py>(&self, py: Python<'py>, deadline_s: f64) -> PyResult<Bound<'py, PyAny>> {
        let deadline = self.scale.deadline(deadline_s)?;
        let clock = self.clock.clone();
        future_into_py_unit(py, async move {
            clock.sleep_until(deadline).await;
            Ok(())
        })
    }

    /// Wait until the clock has time to give: at once under wall time and in
    /// a domain that has ticked, else at the domain's first tick.
    fn started<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let clock = self.clock.clone();
        future_into_py_unit(py, async move {
            clock.started().await;
            Ok(())
        })
    }

    /// How many ticks so far came before the tick before them: `0` under
    /// wall time.
    fn steps_back(&self) -> u64 {
        self.clock.steps_back()
    }

    /// Wait for the domain's next tick and answer its time in nanoseconds,
    /// whether or not it moved the time. A tick that landed since this
    /// handle last answered answers at once, with the newest tick. Pends
    /// under wall time, which has no ticks. Raises `RuntimeError` while
    /// another task waits on this handle's `next_tick`.
    fn next_tick<'py>(&mut self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let ticks = Arc::clone(&self.ticks);
        self.next_tick_wait.start(
            py,
            "another task waits on this clock's next_tick; each task takes a clock of its \
             own from peppygen.clock.init(node_runner)",
            || {
                crate::py_future::future_into_py(py, async move {
                    Ok::<_, PyErr>(ticks.lock().await.next_tick().await)
                })
            },
        )
    }

    /// The steps of a loop that runs every `period_s` seconds on this clock.
    /// Raises `ValueError` on a period that is not a finite number of
    /// seconds longer than zero.
    fn steps(&self, period_s: f64) -> PyResult<PySteps> {
        let steps = Duration::try_from_secs_f64(period_s)
            .ok()
            .and_then(|period| self.clock.steps(period).ok())
            .ok_or_else(|| {
                PyValueError::new_err(format!(
                    "period_s must be a finite number of seconds longer than zero, got {period_s}"
                ))
            })?;
        Ok(PySteps {
            steps: Arc::new(Mutex::new(steps)),
            next_step_wait: OneWait::default(),
            scale: self.scale,
        })
    }
}

/// The steps of a loop on a [`PyPeppyClock`]. Mirrors
/// [`peppylib::clock::Steps`]: under wall time `next_step` comes one period
/// after the step before it, at once with `late` set when that deadline has
/// passed, and the deadlines start again from then; in a domain each call
/// takes the next point of the grid the newest tick reached. A cancelled
/// `next_step` moves nothing.
#[derive(Debug)]
#[pyclass(name = "Steps")]
pub struct PySteps {
    steps: Arc<Mutex<Steps>>,
    next_step_wait: OneWait,
    scale: Scale,
}

#[pymethods]
impl PySteps {
    /// Wait for the loop's next [`PyStep`]. Raises `RuntimeError` while
    /// another task waits on these steps.
    fn next_step<'py>(&mut self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let steps = Arc::clone(&self.steps);
        let scale = self.scale;
        self.next_step_wait.start(
            py,
            "another task waits on these steps' next_step; each loop takes steps of its own \
             from clock.steps(period_s)",
            || {
                crate::py_future::future_into_py(py, async move {
                    let step = steps.lock().await.next_step().await;
                    Ok::<_, PyErr>(PyStep {
                        at: scale.secs(step.at),
                        late: step.late.as_secs_f64(),
                    })
                })
            },
        )
    }
}

/// One step of a loop. Mirrors [`peppylib::clock::Step`].
#[pyclass(name = "Step", frozen)]
#[derive(Debug, Clone, Copy)]
pub struct PyStep {
    /// The time the step stands for, in seconds on its clock's `monotonic()`
    /// scale.
    #[pyo3(get)]
    at: f64,
    /// How far past its point the loop took the step, in seconds: `0.0` for
    /// a step on time.
    #[pyo3(get)]
    late: f64,
}

#[pymethods]
impl PyStep {
    #[new]
    fn new(at: f64, late: f64) -> Self {
        Self { at, late }
    }

    fn __repr__(&self) -> String {
        format!("Step(at={:?}, late={:?})", self.at, self.late)
    }
}

/// Build a [`PyPeppyClock`] for `node_runner`. Reads the clock its deployment
/// bound it to and installs the matching source.
#[pyfunction]
#[pyo3(name = "clock_for_node")]
fn clock_for_node_py<'py>(
    py: Python<'py>,
    node_runner: &PyNodeRunner,
) -> PyResult<Bound<'py, PyAny>> {
    let runner = Arc::clone(&node_runner.inner);
    let wall = Scale::wall(py)?;
    crate::py_future::future_into_py(py, async move {
        let clock = for_node(&runner).await.map_err(to_py_err)?;
        Ok(PyPeppyClock::new(clock, wall))
    })
}

/// The one clock an instance reads, and its role in that clock's domain.
/// Built by a test or a standalone run to stand in for what a deployment
/// would have bound.
// Taken only by reference from Python, so it needs no extraction impl.
#[pyclass(name = "ClockBinding")]
#[derive(Debug, Clone)]
pub struct PyClockBinding {
    pub(crate) inner: config::runtime::ClockBinding,
}

fn domain_id(
    name: &str,
    core_node: &str,
    incarnation: u64,
) -> PyResult<config::runtime::ClockDomainId> {
    Ok(config::runtime::ClockDomainId::new(
        config::runtime::Name::new(name).map_err(|e| PyValueError::new_err(e.to_string()))?,
        config::runtime::CoreNodeName::new(core_node)
            .map_err(|e| PyValueError::new_err(e.to_string()))?,
        config::runtime::ClockIncarnation::try_from(incarnation)
            .map_err(|e| PyValueError::new_err(e.to_string()))?,
    ))
}

#[pymethods]
impl PyClockBinding {
    /// The instance reads its own machine's clock.
    #[staticmethod]
    fn wall() -> Self {
        Self {
            inner: config::runtime::ClockBinding::Wall,
        }
    }

    /// The instance reads the named domain, supplied by `publisher_instance_id`
    /// on `publisher_core_node`.
    #[staticmethod]
    fn consumer(
        name: &str,
        core_node: &str,
        incarnation: u64,
        publisher_core_node: &str,
        publisher_instance_id: &str,
    ) -> PyResult<Self> {
        Ok(Self {
            inner: config::runtime::ClockBinding::consumer(
                domain_id(name, core_node, incarnation)?,
                config::runtime::ProducerRef::new(publisher_core_node, publisher_instance_id),
            ),
        })
    }

    /// The instance supplies the named domain.
    #[staticmethod]
    fn publisher(name: &str, core_node: &str, incarnation: u64) -> PyResult<Self> {
        Ok(Self {
            inner: config::runtime::ClockBinding::publisher(domain_id(
                name,
                core_node,
                incarnation,
            )?),
        })
    }

    /// The domain as `name@core_node`, or `"wall"`.
    fn __str__(&self) -> String {
        self.inner.label()
    }

    /// The wire segment this binding's domain publishes its ticks under, or
    /// `None` for wall time.
    #[getter]
    fn link_id(&self) -> Option<String> {
        self.inner
            .domain()
            .map(config::runtime::ClockDomainId::link_id)
    }
}

/// The instance that supplies one simulated clock domain. Mirrors
/// [`peppylib::clock::ClockPublisher`]: each `publish` commits the instant
/// locally and sends it on the domain's stream.
#[derive(Debug)]
#[pyclass(name = "ClockPublisher")]
pub struct PyClockPublisher {
    inner: Arc<ClockPublisher>,
}

#[pymethods]
impl PyClockPublisher {
    /// Build the publisher from `node_runner`'s resolved binding, or `None`
    /// when its deployment did not name it a domain's publisher. A node that
    /// may or may not be a source branches on this one call.
    #[staticmethod]
    fn for_node<'py>(py: Python<'py>, node_runner: &PyNodeRunner) -> PyResult<Bound<'py, PyAny>> {
        let runner = Arc::clone(&node_runner.inner);
        crate::py_future::future_into_py(py, async move {
            let publisher = ClockPublisher::for_node(&runner).await.map_err(to_py_err)?;
            Ok(publisher.map(|publisher| Self {
                inner: Arc::new(publisher),
            }))
        })
    }

    /// The domain this instance supplies, as `name@core_node`.
    #[getter]
    fn domain(&self) -> String {
        self.inner.domain().to_string()
    }

    /// Commit `time_ns` as the domain's current instant and send it.
    fn publish<'py>(&self, py: Python<'py>, time_ns: u64) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(&self.inner);
        future_into_py_unit(py, async move {
            inner.publish(time_ns).await.map_err(to_py_err)
        })
    }
}

/// Add the clock wire-type wrappers and `synchronize` to the parent
/// `core_node` Python submodule.
pub(crate) fn register_into(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<PyClockRequest>()?;
    module.add_class::<PyClockResponse>()?;
    module.add_class::<PyClockTick>()?;
    module.add_class::<PyClockSync>()?;
    module.add_class::<PyClockSubscription>()?;
    module.add_class::<PyPeppyClock>()?;
    module.add_class::<PySteps>()?;
    module.add_class::<PyStep>()?;
    module.add_class::<PyClockPublisher>()?;
    module.add_class::<PyClockBinding>()?;
    module.add_function(wrap_pyfunction!(synchronize_clock, module)?)?;
    module.add_function(wrap_pyfunction!(subscribe_clock_py, module)?)?;
    module.add_function(wrap_pyfunction!(clock_for_node_py, module)?)?;
    Ok(())
}
