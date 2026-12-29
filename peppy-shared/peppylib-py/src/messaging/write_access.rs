//! Python bindings of the links of a contract: [`PyDeviceEndpoint`] and
//! [`PyEndpointGroup`] for the node that offers its endpoints, [`PyTurn`] and
//! [`PyCommandSubscription`] for the commands it takes, [`PyEndpointWriter`],
//! [`PyWriteGrant`] and the two publishers for a node that sends them, and
//! [`PyWrittenSubscription`] and [`PyWriterWatch`] for a node that looks on.

use super::target::{PyEndpointRef, PyProducerRef};
use super::topics::PyTopicMessage;
use super::{future_into_py_unit, to_py_err};
use config::node::WriteAccess;
use peppylib::PeppyError;
use peppylib::runtime::{
    CommandSubscription, GrantedPublisher, LinkedPublisher, WrittenSubscription,
};
use peppylib::types::Payload;
use peppylib::write_access::{
    DeviceEndpoint, EndpointGroup, EndpointWriter, LinkWatch, Turn, TurnPermit, WriteGrant,
    WriterRef, WriterWatch,
};
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

pyo3::create_exception!(
    peppylib,
    WriteAccessHeld,
    PyRuntimeError,
    "Another writer has the write access to the device: `holder` is the \
     `WriterRef` of it."
);

pyo3::create_exception!(
    peppylib,
    WriteAccessRefused,
    PyRuntimeError,
    "The device or its daemon refused a writer for another reason than a \
     writer that has the access."
);

pyo3::create_exception!(
    peppylib,
    NoWriteAccess,
    PyRuntimeError,
    "A command was published without the write access to its device: the \
     grant ended, or the link has no turn."
);

pyo3::create_exception!(
    peppylib,
    EndpointWithdrawn,
    PyRuntimeError,
    "The endpoint that a publisher publishes at is withdrawn: the robot that \
     it is a part of is gone."
);

/// The exception of a refused `acquire`: one that names the holder carries it
/// as its `holder`.
fn acquire_err(err: PeppyError) -> PyErr {
    let PeppyError::WriteAccessHeld { holder, .. } = &err else {
        return to_py_err(err);
    };
    let held = WriteAccessHeld::new_err(err.to_string());
    let holder = PyWriterRef::from((**holder).clone());
    crate::py_future::try_attach_gated(|py| held.value(py).setattr("holder", holder))
        .transpose()
        .err()
        .unwrap_or(held)
}

/// How a slot gets its write access: with its link (`WhileLinked`), or with
/// an explicit `acquire` (`OnDemand`).
#[pyclass(name = "WriteAccess", eq, eq_int, from_py_object)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PyWriteAccess {
    WhileLinked,
    OnDemand,
}

impl From<PyWriteAccess> for WriteAccess {
    fn from(access: PyWriteAccess) -> Self {
        match access {
            PyWriteAccess::WhileLinked => Self::WhileLinked,
            PyWriteAccess::OnDemand => Self::OnDemand,
        }
    }
}

impl From<WriteAccess> for PyWriteAccess {
    fn from(access: WriteAccess) -> Self {
        match access {
            WriteAccess::WhileLinked => Self::WhileLinked,
            WriteAccess::OnDemand => Self::OnDemand,
        }
    }
}

/// One writer slot of one instance: the instance and the `link_id` of its
/// slot.
#[pyclass(name = "WriterRef", frozen, eq, hash)]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PyWriterRef {
    inner: WriterRef,
}

#[pymethods]
impl PyWriterRef {
    /// The instance that writes.
    #[getter]
    fn instance(&self) -> PyProducerRef {
        PyProducerRef::from(self.inner.instance.clone())
    }

    /// The `link_id` of the slot it writes through.
    #[getter]
    fn link_id(&self) -> &str {
        &self.inner.link_id
    }

    fn __str__(&self) -> String {
        self.inner.to_string()
    }

    fn __repr__(&self) -> String {
        format!(
            "WriterRef(instance={}, link_id={:?})",
            super::repr_producer(&self.inner.instance),
            self.inner.link_id
        )
    }
}

impl From<WriterRef> for PyWriterRef {
    fn from(inner: WriterRef) -> Self {
        Self { inner }
    }
}

/// The turn that a command came with. The device code keeps it with the
/// command for as long as the command can still have an effect.
#[pyclass(name = "Turn", frozen, eq)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PyTurn {
    inner: Turn,
}

#[pymethods]
impl PyTurn {
    /// The number of the turn. A later turn of the device has a greater one.
    #[getter]
    fn id(&self) -> u64 {
        self.inner.id().get()
    }

    /// The writer that has the turn.
    #[getter]
    fn writer(&self) -> PyWriterRef {
        PyWriterRef::from(self.inner.writer().clone())
    }

    /// Whether the commands of the turn still take effect. A turn that ended
    /// never becomes active again.
    fn is_active(&self) -> bool {
        self.inner.is_active()
    }

    /// Starts to apply a command of the turn. Answers `None` when the turn
    /// ended and the command must have no effect, or the permit to enter with
    /// `with permit:` around the change. The end of the turn waits for the end
    /// of that block, so keep the block short and await nothing in it.
    fn try_apply(&self) -> Option<PyTurnPermit> {
        self.inner.try_apply().map(|permit| PyTurnPermit {
            open: Mutex::new(Some(permit)),
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "Turn(id={}, writer={})",
            self.inner.id(),
            PyWriterRef::from(self.inner.writer().clone()).__repr__()
        )
    }
}

impl From<Turn> for PyTurn {
    fn from(inner: Turn) -> Self {
        Self { inner }
    }
}

/// The right to apply one command, for the length of one `with` block.
#[pyclass(name = "TurnPermit", frozen)]
#[derive(Debug)]
pub struct PyTurnPermit {
    open: Mutex<Option<TurnPermit>>,
}

#[pymethods]
impl PyTurnPermit {
    fn __enter__(slf: PyRef<'_, Self>) -> PyResult<PyRef<'_, Self>> {
        let is_open = slf
            .open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        if is_open {
            Ok(slf)
        } else {
            Err(PyRuntimeError::new_err(
                "a permit is good for one block: call `try_apply` again",
            ))
        }
    }

    fn __exit__(
        &self,
        _exc_type: &Bound<'_, PyAny>,
        _exc: &Bound<'_, PyAny>,
        _traceback: &Bound<'_, PyAny>,
    ) {
        self.open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}

/// One endpoint of this node: a contract that it implements under one name.
/// Vended by `node_runner.device_endpoint(link_id)` for a slot that offers one,
/// and by an `EndpointGroup` for a slot that offers several.
#[pyclass(name = "DeviceEndpoint", frozen, from_py_object)]
#[derive(Debug, Clone)]
pub struct PyDeviceEndpoint {
    pub(crate) inner: DeviceEndpoint,
}

impl From<DeviceEndpoint> for PyDeviceEndpoint {
    fn from(inner: DeviceEndpoint) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyDeviceEndpoint {
    /// The name of the endpoint on this node.
    #[getter]
    fn name(&self) -> PyEndpointRef {
        PyEndpointRef::from(self.inner.name().clone())
    }

    /// The endpoint itself when it is one of the slot `link_id`. Raises
    /// `ValueError` for one of another slot.
    fn at_slot(&self, link_id: &str) -> PyResult<Self> {
        self.inner
            .at_slot(link_id)
            .cloned()
            .map(Self::from)
            .map_err(to_py_err)
    }

    /// Whether a consumer is linked to the endpoint: a node that reads its
    /// topics, writes to it or calls it. A device does the work of an endpoint,
    /// such as rendering a camera, only while one is. `False` once the endpoint
    /// is withdrawn, and always `True` in a node that runs with no daemon.
    fn is_linked(&self) -> bool {
        self.inner.is_linked()
    }

    /// Whether a consumer is linked to the endpoint, and every change of it.
    fn watch_links(&self) -> PyLinkWatch {
        PyLinkWatch::from(self.inner.watch_links())
    }

    /// The writer whose commands this node takes now, or `None`.
    fn writer(&self) -> Option<PyWriterRef> {
        self.inner.writer().map(PyWriterRef::from)
    }

    /// The writer of the endpoint and every change of it.
    fn watch_writer(&self) -> PyWriterWatch {
        PyWriterWatch::from(self.inner.watch_writer())
    }

    /// Decides which writers may be linked to this endpoint, also while it has no
    /// writer: `admit(writer, access)` answers `None`, or the reason that the
    /// writer is refused with. A writer is refused with the exception that
    /// `admit` raises too.
    fn admit_writers(&self, admit: Py<PyAny>) {
        self.inner.admit_writers(move |writer, access| {
            let writer = PyWriterRef::from(writer.clone());
            let access = PyWriteAccess::from(access);
            let answer = crate::py_future::try_attach_gated(|py| {
                admit
                    .call1(py, (writer, access))?
                    .extract::<Option<String>>(py)
            });
            match answer {
                Some(Ok(None)) => Ok(()),
                Some(Ok(Some(reason))) => Err(reason),
                Some(Err(err)) => Err(format!("the device cannot say: {err}")),
                None => Err("the device stops".to_owned()),
            }
        });
    }
}

/// The named endpoints that this node offers for one robot copy, or for no copy,
/// vended by `node_runner.open_endpoints(...)`. They are offered and withdrawn
/// together. The end of the last reference to the group withdraws it.
#[pyclass(name = "EndpointGroup", frozen)]
#[derive(Debug)]
pub struct PyEndpointGroup {
    inner: Arc<EndpointGroup>,
}

impl From<EndpointGroup> for PyEndpointGroup {
    fn from(group: EndpointGroup) -> Self {
        Self {
            inner: Arc::new(group),
        }
    }
}

#[pymethods]
impl PyEndpointGroup {
    /// The robot copy of the group, or `None` for the group of no copy.
    #[getter]
    fn copy(&self) -> Option<&str> {
        self.inner.copy()
    }

    /// The endpoint `part` of the slot `slot`. Raises `ValueError` for one that
    /// the group does not hold.
    fn endpoint(&self, slot: &str, part: &str) -> PyResult<PyDeviceEndpoint> {
        self.inner
            .endpoint(slot, part)
            .map(PyDeviceEndpoint::from)
            .map_err(to_py_err)
    }

    /// Every endpoint of the group, by slot and name.
    fn endpoints(&self) -> Vec<PyDeviceEndpoint> {
        self.inner
            .endpoints()
            .cloned()
            .map(PyDeviceEndpoint::from)
            .collect()
    }

    /// Offers the endpoints to their consumers, once the node serves them. A
    /// writer that waited for one of them has its turn when the call returns.
    /// Offering the group again changes nothing.
    fn offer<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let group = Arc::clone(&self.inner);
        future_into_py_unit(py, async move { group.offer().await.map_err(to_py_err) })
    }

    /// Withdraws the endpoints, and waits until nothing is served at them, no
    /// command to them can have an effect, and the daemon knows it. The copy can
    /// be opened again from then on. The withdrawal goes on without the caller
    /// when the call is cancelled.
    fn withdraw<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let group = Arc::clone(&self.inner);
        future_into_py_unit(py, async move {
            group.withdraw().await;
            Ok(())
        })
    }
}

/// A watch that knows what its caller has seen. A call that waits for a change
/// waits on a copy, so that the watch answers other calls meanwhile, and a call
/// that is cancelled has seen nothing.
#[derive(Debug, Clone)]
struct SharedWatch<W>(Arc<Mutex<W>>);

impl<W> From<W> for SharedWatch<W> {
    fn from(watch: W) -> Self {
        Self(Arc::new(Mutex::new(watch)))
    }
}

impl<W> SharedWatch<W> {
    fn held(&self) -> MutexGuard<'_, W> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Whether a consumer is linked to one endpoint of this node, and every change
/// of it.
#[pyclass(name = "LinkWatch", frozen)]
#[derive(Debug)]
pub struct PyLinkWatch(SharedWatch<LinkWatch>);

impl From<LinkWatch> for PyLinkWatch {
    fn from(watch: LinkWatch) -> Self {
        Self(SharedWatch::from(watch))
    }
}

#[pymethods]
impl PyLinkWatch {
    /// Whether a consumer is linked to the endpoint now. The answer counts as
    /// seen: `changed()` waits for what comes after it.
    fn is_linked(&self) -> bool {
        self.0.held().is_linked()
    }

    /// Waits until the first consumer is linked or the last one is gone, and
    /// answers whether one is linked. Waits forever once the endpoint is gone.
    fn changed<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let shared = self.0.clone();
        let mut watch = shared.held().clone();
        crate::py_future::future_into_py(py, async move {
            watch.changed().await;
            Ok(shared.held().is_linked())
        })
    }
}

/// Stream of the commands that this node takes on one topic at one endpoint,
/// vended by `node_runner.subscribe_commands(...)`. Each `on_next_message()`
/// yields a `(turn, message)` tuple, or `None` once the endpoint is withdrawn or
/// the node shuts down. A command of a writer without the turn never surfaces.
#[pyclass(name = "CommandSubscription", frozen)]
#[derive(Debug)]
pub struct PyCommandSubscription {
    inner: Arc<tokio::sync::Mutex<CommandSubscription>>,
}

impl From<CommandSubscription> for PyCommandSubscription {
    fn from(subscription: CommandSubscription) -> Self {
        Self {
            inner: Arc::new(tokio::sync::Mutex::new(subscription)),
        }
    }
}

#[pymethods]
impl PyCommandSubscription {
    /// Waits for the next command, with the turn that it was sent under.
    fn on_next_message<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(&self.inner);
        crate::py_future::future_into_py(py, async move {
            let next = inner.lock().await.on_next_message().await;
            Ok(next.map(|(turn, message)| (PyTurn::from(turn), PyTopicMessage::from(message))))
        })
    }
}

/// Stream of the commands that the devices of a slot take on one topic, for a
/// node that only looks at them, vended by `node_runner.subscribe_written(...)`.
/// Each `on_next_message()` yields a `(device, message)` tuple, or `None` once
/// the node shuts down.
#[pyclass(name = "WrittenSubscription", frozen)]
#[derive(Debug)]
pub struct PyWrittenSubscription {
    inner: Arc<tokio::sync::Mutex<WrittenSubscription>>,
}

impl From<WrittenSubscription> for PyWrittenSubscription {
    fn from(subscription: WrittenSubscription) -> Self {
        Self {
            inner: Arc::new(tokio::sync::Mutex::new(subscription)),
        }
    }
}

#[pymethods]
impl PyWrittenSubscription {
    /// Waits for the next command that a bound device takes, with that device.
    fn on_next_message<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(&self.inner);
        crate::py_future::future_into_py(py, async move {
            let next = inner.lock().await.on_next_message().await;
            Ok(next.map(|(device, message)| {
                (PyProducerRef::from(device), PyTopicMessage::from(message))
            }))
        })
    }
}

/// The writer of one device and every change of it.
#[pyclass(name = "WriterWatch", frozen)]
#[derive(Debug)]
pub struct PyWriterWatch(SharedWatch<WriterWatch>);

impl From<WriterWatch> for PyWriterWatch {
    fn from(watch: WriterWatch) -> Self {
        Self(SharedWatch::from(watch))
    }
}

#[pymethods]
impl PyWriterWatch {
    /// The writer that has the device now, or `None`. It counts as seen:
    /// `changed()` waits for what comes after it.
    fn writer(&self) -> Option<PyWriterRef> {
        self.0.held().writer().map(PyWriterRef::from)
    }

    /// Waits for the next change of the turn, and answers the writer that has
    /// the device after it, or `None`. One writer that ends its turn and
    /// begins another one is a change too. Waits forever once the node stops.
    fn changed<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let shared = self.0.clone();
        let mut watch = shared.held().clone();
        crate::py_future::future_into_py(py, async move {
            watch.changed().await;
            Ok(shared.held().writer().map(PyWriterRef::from))
        })
    }
}

/// One writer slot of this node on one device, vended by
/// `node_runner.endpoint_writer(link_id, device)`.
#[pyclass(name = "EndpointWriter", frozen)]
#[derive(Debug)]
pub struct PyEndpointWriter {
    pub(crate) inner: EndpointWriter,
}

#[pymethods]
impl PyEndpointWriter {
    /// Asks for the exclusive write access to the device. The answer comes at
    /// once: the grant, or `WriteAccessHeld` with its `holder`, or
    /// `WriteAccessRefused`.
    fn acquire<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        acquire(py, self.inner.clone())
    }

    /// Waits until the link of a `while_linked` slot has its turn. Answers
    /// `False` when the node stops first.
    fn wait_linked<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let writer = self.inner.clone();
        crate::py_future::future_into_py(py, async move { Ok(writer.wait_linked().await) })
    }

    /// Waits until the link of a `while_linked` slot has no turn: its device
    /// ended, or an operator freed it. Answers `False` when the node stops
    /// first.
    fn wait_unlinked<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let writer = self.inner.clone();
        crate::py_future::future_into_py(py, async move { Ok(writer.wait_unlinked().await) })
    }
}

/// The `acquire` of a writer slot, for a node and for a mocked writer.
pub(crate) fn acquire(py: Python<'_>, writer: EndpointWriter) -> PyResult<Bound<'_, PyAny>> {
    crate::py_future::future_into_py(py, async move {
        writer
            .acquire()
            .await
            .map(PyWriteGrant::from)
            .map_err(acquire_err)
    })
}

/// The exclusive write access of this node to one device, from its acquire to
/// its release. It stays with the node for as long as the grant is kept, also
/// while the node sends nothing. `async with grant:` releases it at the end of
/// the block, and so does the end of the last reference to it.
#[pyclass(name = "WriteGrant", frozen)]
#[derive(Debug)]
pub struct PyWriteGrant {
    inner: Arc<WriteGrant>,
}

impl From<WriteGrant> for PyWriteGrant {
    fn from(grant: WriteGrant) -> Self {
        Self {
            inner: Arc::new(grant),
        }
    }
}

impl PyWriteGrant {
    fn let_go<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let grant = Arc::clone(&self.inner);
        future_into_py_unit(py, async move {
            grant.release_shared().await;
            Ok(())
        })
    }
}

#[pymethods]
impl PyWriteGrant {
    /// The device that the grant is for.
    #[getter]
    fn device(&self) -> PyProducerRef {
        PyProducerRef::from(self.inner.device().clone())
    }

    /// The writer slot that holds the access.
    #[getter]
    fn link_id(&self) -> &str {
        self.inner.link_id()
    }

    /// The number of the turn that the commands of this grant carry.
    #[getter]
    fn turn(&self) -> u64 {
        self.inner.turn().get()
    }

    /// Whether the device still takes the commands of this grant. An operator
    /// can free the device, and a device that stops ends the grant.
    fn is_active(&self) -> bool {
        self.inner.is_active()
    }

    /// Waits until the grant ended.
    fn ended<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let grant = Arc::clone(&self.inner);
        future_into_py_unit(py, async move {
            grant.ended().await;
            Ok(())
        })
    }

    /// Lets go of the access and waits until the daemon of the device
    /// confirms: no command of this grant can have an effect any more, and
    /// another writer can have the device. The release goes on without the
    /// caller when the call is cancelled.
    fn release<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.let_go(py)
    }

    fn __aenter__(slf: Py<Self>, py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
        crate::py_future::future_into_py(py, async move { Ok(slf) })
    }

    fn __aexit__<'py>(
        &self,
        py: Python<'py>,
        _exc_type: &Bound<'py, PyAny>,
        _exc: &Bound<'py, PyAny>,
        _traceback: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.let_go(py)
    }
}

/// Publishes one topic of an `on_demand` writer slot, vended by
/// `node_runner.declare_granted_publisher(...)`.
#[pyclass(name = "GrantedPublisher", frozen)]
#[derive(Debug)]
pub struct PyGrantedPublisher {
    inner: Arc<GrantedPublisher>,
}

impl From<GrantedPublisher> for PyGrantedPublisher {
    fn from(publisher: GrantedPublisher) -> Self {
        Self {
            inner: Arc::new(publisher),
        }
    }
}

#[pymethods]
impl PyGrantedPublisher {
    /// Publishes `payload` to the device of `grant`. Raises `NoWriteAccess`
    /// for a grant that ended.
    fn publish<'py>(
        &self,
        py: Python<'py>,
        grant: &PyWriteGrant,
        payload: Vec<u8>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let publisher = Arc::clone(&self.inner);
        let grant = Arc::clone(&grant.inner);
        future_into_py_unit(py, async move {
            publisher
                .publish(&grant, Payload::from(payload))
                .await
                .map_err(to_py_err)
        })
    }
}

/// Publishes one topic of a `while_linked` writer slot, vended by
/// `node_runner.declare_linked_publisher(...)`.
#[pyclass(name = "LinkedPublisher", frozen)]
#[derive(Debug)]
pub struct PyLinkedPublisher {
    inner: Arc<LinkedPublisher>,
}

impl From<LinkedPublisher> for PyLinkedPublisher {
    fn from(publisher: LinkedPublisher) -> Self {
        Self {
            inner: Arc::new(publisher),
        }
    }
}

#[pymethods]
impl PyLinkedPublisher {
    /// Publishes `payload` to `device`, one of the devices of the slot. Raises
    /// `NoWriteAccess` while the link to it has no turn. The first publish to
    /// a device waits for the answer of its daemon.
    fn publish<'py>(
        &self,
        py: Python<'py>,
        device: PyProducerRef,
        payload: Vec<u8>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let publisher = Arc::clone(&self.inner);
        future_into_py_unit(py, async move {
            publisher
                .publish(device.as_inner(), Payload::from(payload))
                .await
                .map_err(to_py_err)
        })
    }
}

pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    module.add("WriteAccessHeld", py.get_type::<WriteAccessHeld>())?;
    module.add("WriteAccessRefused", py.get_type::<WriteAccessRefused>())?;
    module.add("NoWriteAccess", py.get_type::<NoWriteAccess>())?;
    module.add("EndpointWithdrawn", py.get_type::<EndpointWithdrawn>())?;
    module.add_class::<PyWriteAccess>()?;
    module.add_class::<PyWriterRef>()?;
    module.add_class::<PyTurn>()?;
    module.add_class::<PyTurnPermit>()?;
    module.add_class::<PyDeviceEndpoint>()?;
    module.add_class::<PyEndpointGroup>()?;
    module.add_class::<PyLinkWatch>()?;
    module.add_class::<PyCommandSubscription>()?;
    module.add_class::<PyWrittenSubscription>()?;
    module.add_class::<PyWriterWatch>()?;
    module.add_class::<PyEndpointWriter>()?;
    module.add_class::<PyWriteGrant>()?;
    module.add_class::<PyGrantedPublisher>()?;
    module.add_class::<PyLinkedPublisher>()?;
    Ok(())
}
