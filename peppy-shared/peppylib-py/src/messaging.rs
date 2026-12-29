mod actions;
mod bound_set;
mod observation;
mod pairing;
mod services;
mod target;
mod topics;
mod write_access;

pub(crate) use actions::PyConcurrentAction;
pub(crate) use bound_set::{PyBoundMember, PyCopyTag};
pub(crate) use observation::{
    PyObservationSlot, PyObservationSlotSet, PyObservedSource, PyObservedSubscription,
};
pub(crate) use pairing::{
    PyPeerInfo, PyPeerMember, PyPeerPublisher, PyPeerSlot, PyPeerSlotSet, PyPeerSubscription,
};
pub(crate) use services::PyServiceEndpoint;
pub(crate) use target::{PyEndpointRef, PyProducerRef, PySenderTarget, PyServedTarget};

use config::failure_kind::{FailureKindName, PeppyFailureKind};
use config::namespace::Namespace;
use peppylib::PeppyError;
use peppylib::messaging::{Failure, MessengerHandle, PeerInfo, ProducerRef, SessionScope};
use pmi::{DropWait, HonezAdapter, HonezdInstance, MessengerBackend};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
pub(crate) use topics::{
    PyBoundSetSubscription, PySubscription, PyTopicBuffer, PyTopicMessage, PyTopicMessenger,
    PyTopicPublisher,
};
pub(crate) use write_access::{
    PyCommandSubscription, PyDeviceEndpoint, PyEndpointGroup, PyEndpointWriter, PyGrantedPublisher,
    PyLinkedPublisher, PyTurn, PyWriteAccess, PyWriterRef, PyWriterWatch, PyWrittenSubscription,
    acquire,
};

/// A member's copy as the member reprs spell it: the quoted name, or `None`.
pub(crate) fn repr_copy(copy: Option<&str>) -> String {
    copy.map_or_else(|| "None".to_string(), |copy| format!("{copy:?}"))
}

/// A producer as every repr spells it, the `ProducerRef` constructor call.
pub(crate) fn repr_producer(producer: &ProducerRef) -> String {
    let endpoint = producer
        .endpoint
        .as_ref()
        .map_or_default(|endpoint| format!(", {:?}", endpoint.to_string()));
    format!(
        "ProducerRef({:?}, {:?}{endpoint})",
        producer.core_node, producer.instance_id
    )
}

/// A peer as every repr spells it, the `PeerInfo` constructor call.
pub(crate) fn repr_peer_info(peer: &PeerInfo) -> String {
    format!(
        "PeerInfo(producer={}, peer_link_id={:?})",
        repr_producer(&peer.producer),
        peer.peer_link_id
    )
}

pyo3::create_exception!(
    peppylib,
    FailureError,
    pyo3::exceptions::PyRuntimeError,
    "A provider refused or failed a goal, or gave an error reply: `args` is \
     `(kind, message)`, the failure kind and the message. A service handler \
     raises it to give an error reply with that kind."
);

pyo3::create_exception!(
    peppylib,
    FeedbackOverflowError,
    pyo3::exceptions::PyRuntimeError,
    "The caller of a goal fell behind its feedback by more unread messages \
     than its bound, so it cancelled the goal."
);

/// The failure of the kind named `kind`, with `message`. Raises `ValueError`
/// for a text that is not a failure kind name.
pub(crate) fn failure_from_py(kind: &str, message: String) -> PyResult<Failure> {
    let kind =
        FailureKindName::parse(kind).map_err(|err| PyValueError::new_err(err.to_string()))?;
    Ok(Failure::new(kind, message))
}

/// The failure a Python service handler raised: the kind and message of a
/// `FailureError`, or `attempt_failed` with the text of any other exception.
#[expect(
    clippy::needless_pass_by_value,
    reason = "`map_err` hands the error over by value"
)]
pub(crate) fn failure_of_py_err(err: PyErr) -> Failure {
    let raised = crate::py_future::try_attach_gated(|py| {
        if !err.is_instance_of::<FailureError>(py) {
            return None;
        }
        err.value(py)
            .getattr("args")
            .and_then(|args| args.extract::<(String, String)>())
            .ok()
    })
    .flatten();
    match raised {
        Some((kind, message)) => failure_from_py(&kind, message).unwrap_or_else(|invalid| {
            Failure::new(PeppyFailureKind::AttemptFailed, invalid.to_string())
        }),
        None => Failure::new(PeppyFailureKind::AttemptFailed, err.to_string()),
    }
}

/// Convert a `peppylib::error::Error` into an appropriate Python exception.
///
/// Maps timeout and unreachable variants to their natural Python counterparts
/// so that callers can catch `TimeoutError` or `ConnectionError` by type.
/// `ActionFeedbackProducerGone` joins the `ConnectionError` family (the peer
/// vanished), which keeps it type-distinguishable from the clean
/// end-of-stream close (`ActionFeedbackChannelClosed` → `RuntimeError`).
/// `UnknownPairingSlot`, `UnknownObservationSlot`, `UnknownProducerSlot` and
/// `TargetNotBound` are caller misuse (a `link_id` the manifest never declared as
/// a pairing, observer or consumer slot, or a producer outside the slot's bound
/// set), so they map to `ValueError`, the same type `peer()` and
/// `observation_slot()` raise for the same kind of input, and so do the errors
/// about endpoints that the node does not declare or cannot open. A failure a
/// provider gave (an error reply, or a failed goal) is a `FailureError` that
/// carries its kind and message, and a feedback overflow is a
/// `FeedbackOverflowError`.
#[expect(
    clippy::needless_pass_by_value,
    reason = "`map_err` hands the error over by value"
)]
pub(crate) fn to_py_err(err: PeppyError) -> PyErr {
    if let Some(failure) = err.failure() {
        return FailureError::new_err((failure.kind().to_string(), failure.message().to_string()));
    }
    match &err {
        PeppyError::ActionFeedbackOverflow { .. } => {
            FeedbackOverflowError::new_err(err.to_string())
        }
        PeppyError::ServiceTimeout { .. } | PeppyError::ActionResultTimeout { .. } => {
            PyErr::new::<pyo3::exceptions::PyTimeoutError, _>(err.to_string())
        }
        PeppyError::UnknownPairingSlot { .. }
        | PeppyError::UnknownObservationSlot { .. }
        | PeppyError::PeerNotPaired { .. }
        | PeppyError::UnknownProducerSlot { .. }
        | PeppyError::TargetNotBound { .. }
        | PeppyError::UndeclaredEndpoint { .. }
        | PeppyError::EndpointAlreadyAnnounced { .. }
        | PeppyError::EndpointsSealed { .. }
        | PeppyError::InvalidEndpointBinding { .. }
        | PeppyError::EndpointNotAnnounced { .. }
        | PeppyError::WrongSlot { .. }
        | PeppyError::UnknownEndpoint { .. }
        | PeppyError::NoEndpointOffered { .. }
        | PeppyError::EndpointsRefused { .. }
        | PeppyError::ZeroPeriod(_) => PyValueError::new_err(err.to_string()),
        PeppyError::WriteAccessRefused { .. } => {
            write_access::WriteAccessRefused::new_err(err.to_string())
        }
        PeppyError::NoWriteAccess { .. } => write_access::NoWriteAccess::new_err(err.to_string()),
        PeppyError::EndpointWithdrawn { .. } => {
            write_access::EndpointWithdrawn::new_err(err.to_string())
        }
        PeppyError::ServiceUnreachable { .. }
        | PeppyError::WriterUnknown { .. }
        | PeppyError::ActionResultUnreachable { .. }
        | PeppyError::ActionFeedbackProducerGone { .. } => {
            PyErr::new::<pyo3::exceptions::PyConnectionError, _>(err.to_string())
        }
        _ => PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(err.to_string()),
    }
}

pub(crate) fn duration_from_secs_f64(arg_name: &str, secs: f64) -> PyResult<Duration> {
    Duration::try_from_secs_f64(secs).map_err(|_| {
        PyErr::new::<PyValueError, _>(format!(
            "{arg_name} must be a finite, non-negative number of seconds, got {secs}"
        ))
    })
}

/// [`duration_from_secs_f64`] for an optional seconds argument: `None` stays
/// `None`.
pub(crate) fn optional_duration_from_secs_f64(
    arg_name: &str,
    secs: Option<f64>,
) -> PyResult<Option<Duration>> {
    secs.map(|s| duration_from_secs_f64(arg_name, s))
        .transpose()
}

/// Turn the result of an `encode()` call into Python `bytes`. A failure is
/// raised as a Python `RuntimeError`, because encode failures indicate an
/// internal or wire-shape bug, not caller misuse.
pub(crate) fn encoded_to_py_bytes<'py>(
    py: Python<'py>,
    what: &str,
    encoded: core_node_api::Result<core_node_api::Payload>,
) -> PyResult<Bound<'py, PyBytes>> {
    let payload = encoded.map_err(|err| {
        PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(format!("failed to encode {what}: {err}"))
    })?;
    Ok(PyBytes::new(py, payload.as_ref()))
}

/// Wrap a `core_node_api::Error` from a `decode()` call as a Python
/// `ValueError`: decode failures usually mean the bytes the caller passed in
/// don't match the expected wire schema.
pub(crate) fn decode_err(what: &str, err: &core_node_api::Error) -> PyErr {
    PyValueError::new_err(format!("failed to decode {what}: {err}"))
}

/// Drive a void async binding and resolve it to Python `None`.
///
/// `future_into_py` converts the future's `Ok` value via `IntoPyObject`, and
/// PyO3 converts a bare `()` to an empty tuple rather than `None`, while
/// `Option::<()>::None` converts to `None`. Routing void async methods
/// through this helper gives them the Pythonic `None` return. The
/// `Output = PyResult<()>` bound also means the compiler rejects any non-void
/// future passed here by mistake.
pub(crate) fn future_into_py_unit<F>(py: Python<'_>, fut: F) -> PyResult<Bound<'_, PyAny>>
where
    F: Future<Output = PyResult<()>> + Send + 'static,
{
    crate::py_future::future_into_py(py, async move {
        fut.await?;
        Ok(None::<()>)
    })
}

/// How long a link holds a message of a QoS profile that drops (`sensor_data`
/// and `standard`) before it drops the message, as `pmi::DropWait`:
/// `Deployed` is honez's own wait, 1 ms, and `Harness` waits up to 1 s
/// (`pmi::HARNESS_DROP_WAIT`) for the link to have room, which is what each
/// session and the router of a test harness run with. A publish to a link
/// that never gets room waits that whole second, and the link then drops
/// the message. Python names these two waits only: a wait of the caller's
/// choice, `pmi::DropWait::UpTo`, is for the Rust tests of `pmi`.
#[pyclass(name = "DropWait", eq, eq_int, from_py_object)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PyDropWait {
    Deployed,
    Harness,
}

impl From<PyDropWait> for DropWait {
    fn from(drop_wait: PyDropWait) -> Self {
        match drop_wait {
            PyDropWait::Deployed => Self::Deployed,
            PyDropWait::Harness => Self::Harness,
        }
    }
}

impl TryFrom<DropWait> for PyDropWait {
    type Error = PyErr;

    fn try_from(drop_wait: DropWait) -> PyResult<Self> {
        match drop_wait {
            DropWait::Deployed => Ok(Self::Deployed),
            DropWait::Harness => Ok(Self::Harness),
            DropWait::UpTo(wait) => Err(PyValueError::new_err(format!(
                "the session holds a message that may drop for up to {wait:?}, a wait that no \
                 DropWait of Python names"
            ))),
        }
    }
}

/// Python wrapper for `HonezdInstance` - an ephemeral honezd router for testing.
///
/// Use as an async context manager (`async with`) or call `stop()` explicitly
/// to ensure the router is cleanly shut down.
#[derive(Debug)]
#[pyclass(name = "HonezdInstance")]
pub struct PyHonezdInstance {
    inner: Arc<Mutex<Option<HonezdInstance>>>,
    host: String,
    port: u16,
}

#[pymethods]
impl PyHonezdInstance {
    /// Start an ephemeral honezd router on the specified host.
    ///
    /// If port is None, an available port will be automatically selected.
    /// If port is Some, that specific port will be used.
    ///
    /// `drop_wait` is how long each link of the router holds a message that
    /// may drop. A test harness passes `DropWait.Harness`: the router then
    /// holds a message it relays for up to 1 s until the link has room, and
    /// drops the message after that.
    ///
    /// Returns a `HonezdInstance` that automatically stops the router when dropped.
    #[staticmethod]
    #[pyo3(signature = (host, port=None, drop_wait=PyDropWait::Deployed))]
    fn start_ephemeral(
        py: Python<'_>,
        host: String,
        port: Option<u16>,
        drop_wait: PyDropWait,
    ) -> PyResult<Bound<'_, PyAny>> {
        crate::py_future::future_into_py(py, async move {
            let instance = HonezAdapter::start_router_ephemeral(&host, port, drop_wait.into())
                .await
                .map_err(|e| PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(e.to_string()))?;

            let host = instance.host.clone();
            let port = instance.port;

            Ok(Self {
                inner: Arc::new(Mutex::new(Some(instance))),
                host,
                port,
            })
        })
    }

    /// The host address the router is listening on.
    #[getter]
    fn host(&self) -> &str {
        &self.host
    }

    /// The port the router is listening on.
    #[getter]
    fn port(&self) -> u16 {
        self.port
    }

    /// Stop the router explicitly.
    ///
    /// This is called automatically when the instance is garbage collected,
    /// but can be called manually for deterministic cleanup.
    fn stop<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(&self.inner);
        future_into_py_unit(py, async move {
            let mut guard = inner.lock().await;
            if let Some(mut instance) = guard.take() {
                instance.take_messenger().stop_router().await.map_err(|e| {
                    PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(e.to_string())
                })?;
            }
            Ok(())
        })
    }

    /// Async context manager entry - returns self.
    fn __aenter__(slf: Py<Self>, py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
        // Return a coroutine that immediately resolves to self
        crate::py_future::future_into_py(py, async move { Ok(slf) })
    }

    /// Async context manager exit - stops the router.
    #[pyo3(signature = (_exc_type=None, _exc_val=None, _exc_tb=None))]
    fn __aexit__<'py>(
        &self,
        py: Python<'py>,
        _exc_type: Option<Py<PyAny>>,
        _exc_val: Option<Py<PyAny>>,
        _exc_tb: Option<Py<PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.stop(py)
    }
}

/// Python wrapper for `MessengerHandle`.
///
/// `MessengerHandle` already manages its own internal `Arc<Mutex<Messenger>>`,
/// so no additional outer lock is needed here. Cloning is a cheap `Arc` bump.
#[pyclass(name = "MessengerHandle")]
#[derive(Debug, Clone)]
pub struct PyMessengerHandle {
    pub(crate) inner: MessengerHandle,
}

#[pymethods]
impl PyMessengerHandle {
    /// Connect to a messenger at the specified host and port. `drop_wait` is
    /// how long each link of the session holds a message that may drop; a
    /// test harness passes `DropWait.Harness`.
    #[staticmethod]
    #[pyo3(signature = (host, port, drop_wait=PyDropWait::Deployed))]
    fn from_host_port(
        py: Python<'_>,
        host: String,
        port: u16,
        drop_wait: PyDropWait,
    ) -> PyResult<Bound<'_, PyAny>> {
        crate::py_future::future_into_py(py, async move {
            let handle = MessengerHandle::connect(&host, port)
                .drop_wait(drop_wait.into())
                .await
                .map_err(|e| PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(e.to_string()))?;
            Ok(Self { inner: handle })
        })
    }

    /// How long each link of the session holds a message of a QoS profile
    /// that drops before it drops the message: the wait the open session
    /// opened with. `None` while no session is open, and for a session with
    /// no transport.
    fn drop_wait<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let handle = self.inner.clone();
        crate::py_future::future_into_py(py, async move {
            handle
                .drop_wait()
                .await
                .map(PyDropWait::try_from)
                .transpose()
        })
    }

    /// Connect under a workspace namespace, mirroring
    /// `MessengerHandle::connect(..).scope(SessionScope::Namespace(..))`:
    /// a client-mode session with no listener and no gossip discovery.
    /// `namespace` of `None` resolves to the `local` namespace, the same
    /// logged-out default the node runtime resolves to, so a standalone
    /// control/stub session opens under the runner's namespace and actually
    /// routes to it.
    #[staticmethod]
    #[pyo3(signature = (host, port, namespace=None))]
    fn from_host_port_with_namespace(
        py: Python<'_>,
        host: String,
        port: u16,
        namespace: Option<String>,
    ) -> PyResult<Bound<'_, PyAny>> {
        crate::py_future::future_into_py(py, async move {
            let namespace = match namespace {
                None => Namespace::local(),
                Some(raw) => Namespace::parse(&raw)
                    .map_err(|error| PyErr::new::<PyValueError, _>(error.to_string()))?,
            };
            let handle = MessengerHandle::connect(&host, port)
                .scope(SessionScope::Namespace(namespace))
                .await
                .map_err(|e| PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(e.to_string()))?;
            Ok(Self { inner: handle })
        })
    }

    /// Get the messaging port.
    fn messaging_port<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let handle = self.inner.clone();
        crate::py_future::future_into_py(py, async move { Ok(handle.messaging_port().await) })
    }

    /// Get the messaging endpoint as (host, port) tuple, or None if unavailable.
    fn messaging_endpoint<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let handle = self.inner.clone();
        crate::py_future::future_into_py(py, async move { Ok(handle.messaging_endpoint().await) })
    }
}

/// Register the messaging submodule
pub(crate) fn register(parent_module: &Bound<'_, PyModule>) -> PyResult<()> {
    let messaging_module = PyModule::new(parent_module.py(), "messaging")?;
    messaging_module.add(
        "FailureError",
        parent_module.py().get_type::<FailureError>(),
    )?;
    messaging_module.add(
        "FeedbackOverflowError",
        parent_module.py().get_type::<FeedbackOverflowError>(),
    )?;
    messaging_module.add_class::<PyDropWait>()?;
    messaging_module.add_class::<PyHonezdInstance>()?;
    messaging_module.add_class::<PyMessengerHandle>()?;
    messaging_module.add_class::<PyTopicMessage>()?;
    messaging_module.add_class::<PySubscription>()?;
    messaging_module.add_class::<PyBoundSetSubscription>()?;
    messaging_module.add_class::<PyTopicBuffer>()?;
    messaging_module.add_class::<PyTopicMessenger>()?;
    messaging_module.add_class::<PyTopicPublisher>()?;
    messaging_module.add_class::<PySenderTarget>()?;
    messaging_module.add_class::<PyServedTarget>()?;
    messaging_module.add_class::<PyEndpointRef>()?;
    messaging_module.add_class::<PyProducerRef>()?;
    messaging_module.add_class::<PyPeerInfo>()?;
    messaging_module.add_class::<PyPeerMember>()?;
    messaging_module.add_class::<PyBoundMember>()?;
    messaging_module.add_class::<PyCopyTag>()?;
    messaging_module.add_class::<PyPeerSlot>()?;
    messaging_module.add_class::<PyPeerSlotSet>()?;
    messaging_module.add_class::<PyPeerSubscription>()?;
    messaging_module.add_class::<PyPeerPublisher>()?;
    messaging_module.add_class::<PyObservedSource>()?;
    messaging_module.add_class::<PyObservationSlot>()?;
    messaging_module.add_class::<PyObservationSlotSet>()?;
    messaging_module.add_class::<PyObservedSubscription>()?;
    write_access::register(&messaging_module)?;
    services::register(&messaging_module)?;
    actions::register(&messaging_module)?;
    parent_module.add_submodule(&messaging_module)?;
    Ok(())
}
