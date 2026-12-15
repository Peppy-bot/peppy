//! Python bindings for the `clock` wire types, the high-level
//! `synchronize` helper and an instance's own clock.
//!
//! Mirrors `core_node_api::encoding::clock::{ClockRequest, ClockResponse,
//! ClockTick}` and `peppylib::clock::{ClockSync, synchronize}`, and the
//! simulated-domain half of `peppylib::clock::{PeppyClock, Steps, Step}`,
//! which `peppylib/clock.py` completes with wall time.

use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use core_node_api::encoding::{ClockRequest, ClockResponse, ClockTick};
use peppylib::clock::{
    ClockPublisher, ClockSync, PeppyClock, Steps, ZeroPeriod, for_node, subscribe, synchronize,
};
use peppylib::messaging::Subscription;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use tokio::sync::Mutex;

use crate::messaging::{
    PyTopicBuffer, decode_err, duration_from_secs_f64, encoded_to_py_bytes, future_into_py_unit,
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

/// A simulated domain's monotonic reading before its first tick, from which
/// Python reads the domain's instants as seconds.
#[derive(Debug, Clone, Copy)]
struct Origin(Instant);

impl Origin {
    /// The seconds of simulated time `instant` lies after the origin.
    fn secs(self, instant: Instant) -> f64 {
        instant.saturating_duration_since(self.0).as_secs_f64()
    }

    /// The instant a deadline of `secs` stands for. A deadline at or before
    /// the origin stands for the origin, which every reading has reached.
    fn deadline(self, secs: f64) -> PyResult<Instant> {
        if !secs.is_finite() {
            return Err(PyValueError::new_err(format!(
                "deadline_s must be a finite number of seconds, got {secs}"
            )));
        }
        if secs <= 0.0 {
            return Ok(self.0);
        }
        Duration::try_from_secs_f64(secs)
            .ok()
            .and_then(|after| self.0.checked_add(after))
            .ok_or_else(|| {
                PyValueError::new_err(format!("deadline_s {secs} lies beyond the clock's range"))
            })
    }
}

/// The clock of an instance bound to a simulated domain, which
/// `peppylib.clock.PeppyClock` reads and waits on. Mirrors
/// [`peppylib::clock::PeppyClock`] in a domain, with its monotonic reading in
/// seconds since the origin. `PeppyClock` holds a cancelled `next_tick` for
/// its next call, and lets one task at a time wait on it.
///
/// Build via [`domain_clock_for_node`].
#[derive(Debug)]
#[pyclass(name = "_DomainClock")]
pub struct PyDomainClock {
    clock: PeppyClock,
    /// The handle whose place `next_tick` moves.
    ticks: Arc<Mutex<PeppyClock>>,
    origin: Origin,
}

#[pymethods]
impl PyDomainClock {
    /// The newest tick in nanoseconds since the Unix epoch. Raises
    /// `RuntimeError` before the domain's first tick.
    fn now_ns(&self) -> PyResult<u64> {
        self.clock.now_ns().map_err(to_py_err)
    }

    /// `now_ns` in seconds since the Unix epoch. Raises as `now_ns` does.
    fn now(&self) -> PyResult<f64> {
        let now = self.clock.now().map_err(to_py_err)?;
        Ok(now
            .duration_since(UNIX_EPOCH)
            .expect("a clock's time is a span after the Unix epoch")
            .as_secs_f64())
    }

    /// The simulated seconds passed since the first tick: `0.0` before it.
    fn monotonic(&self) -> f64 {
        self.origin.secs(self.clock.monotonic())
    }

    /// Wait for the first tick that brings `monotonic()` within a
    /// microsecond of `deadline_s`. Raises `ValueError` on a deadline that is
    /// not finite.
    fn sleep_until<'py>(&self, py: Python<'py>, deadline_s: f64) -> PyResult<Bound<'py, PyAny>> {
        let deadline = self.origin.deadline(deadline_s)?;
        let clock = self.clock.clone();
        future_into_py_unit(py, async move {
            clock.sleep_until(deadline).await;
            Ok(())
        })
    }

    /// Wait for the domain's first tick: at once when it has ticked.
    fn started<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let clock = self.clock.clone();
        future_into_py_unit(py, async move {
            clock.started().await;
            Ok(())
        })
    }

    /// How many ticks so far came before the tick before them.
    fn steps_back(&self) -> u64 {
        self.clock.steps_back()
    }

    /// Wait for a tick this handle has not answered and answer the newest
    /// tick's time in nanoseconds.
    fn next_tick<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let ticks = Arc::clone(&self.ticks);
        crate::py_future::future_into_py(py, async move {
            Ok::<_, PyErr>(ticks.lock().await.next_tick().await)
        })
    }

    /// The steps of a loop on a grid `period_s` seconds apart. Raises
    /// `ValueError` on a period that is not a finite number of seconds
    /// longer than zero.
    fn steps(&self, period_s: f64) -> PyResult<PyDomainSteps> {
        let steps = self
            .clock
            .steps(duration_from_secs_f64("period_s", period_s)?)
            .map_err(|zero_period| to_py_err(zero_period.into()))?;
        Ok(PyDomainSteps {
            steps: Arc::new(Mutex::new(steps)),
            origin: self.origin,
        })
    }
}

/// The steps of a loop on a [`PyDomainClock`]. Mirrors
/// [`peppylib::clock::Steps`] in a domain: each call takes the next point
/// of the grid the newest tick reached. A cancel reaches the native wait a
/// moment after its waiter, so `peppylib.clock.Steps` holds a cancelled
/// wait for its next call, and lets one task at a time wait on it.
#[derive(Debug)]
#[pyclass(name = "_DomainSteps")]
pub struct PyDomainSteps {
    steps: Arc<Mutex<Steps>>,
    origin: Origin,
}

#[pymethods]
impl PyDomainSteps {
    /// Wait for the loop's next [`PyStep`].
    fn next_step<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let steps = Arc::clone(&self.steps);
        let origin = self.origin;
        crate::py_future::future_into_py(py, async move {
            let step = steps.lock().await.next_step().await;
            Ok::<_, PyErr>(PyStep {
                at: origin.secs(step.at),
                late: step.late.as_secs_f64(),
            })
        })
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

/// The [`PyDomainClock`] of `node_runner`, or `None` when its deployment
/// bound it to wall time, which `peppylib.clock.PeppyClock` reads in Python.
#[pyfunction]
fn domain_clock_for_node<'py>(
    py: Python<'py>,
    node_runner: &PyNodeRunner,
) -> PyResult<Bound<'py, PyAny>> {
    let runner = Arc::clone(&node_runner.inner);
    crate::py_future::future_into_py(py, async move {
        let clock = for_node(&runner).await.map_err(to_py_err)?;
        Ok(clock.origin().map(|origin| PyDomainClock {
            ticks: Arc::new(Mutex::new(clock.clone())),
            origin: Origin(origin),
            clock,
        }))
    })
}

/// `period_s` as the period of a loop's steps, in seconds of whole
/// nanoseconds: the rule [`PyDomainClock::steps`] parses by. Raises
/// `ValueError` on a period that is not a finite number of seconds longer
/// than zero.
#[pyfunction]
fn step_period(period_s: f64) -> PyResult<f64> {
    let period = duration_from_secs_f64("period_s", period_s)?;
    if period.is_zero() {
        return Err(to_py_err(ZeroPeriod.into()));
    }
    Ok(period.as_secs_f64())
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
    module.add_class::<PyDomainClock>()?;
    module.add_class::<PyDomainSteps>()?;
    module.add_class::<PyStep>()?;
    module.add_class::<PyClockPublisher>()?;
    module.add_class::<PyClockBinding>()?;
    module.add_function(wrap_pyfunction!(synchronize_clock, module)?)?;
    module.add_function(wrap_pyfunction!(subscribe_clock_py, module)?)?;
    module.add_function(wrap_pyfunction!(domain_clock_for_node, module)?)?;
    module.add_function(wrap_pyfunction!(step_period, module)?)?;
    Ok(())
}
