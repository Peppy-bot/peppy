//! Python bindings of the write access of a harness, which `peppylib.testing`
//! exports: [`PyHarnessDevice`] and its mocked writers. They run the
//! implementation of the Rust harness, so both languages test against the
//! same daemon.

use crate::config::PyQoSProfile;
use crate::messaging::{
    PyMessengerHandle, PyProducerRef, PyTopicMessage, PyTurn, PyWriteAccess, PyWriterRef,
    PyWriterWatch, acquire, future_into_py_unit, to_py_err,
};
use crate::runtime::PyNodeRunner;
use peppylib::testing::{
    HarnessCommands, HarnessDevice, MockCommandPublisher, MockTurns, MockWriter,
};
use peppylib::types::Payload;
use peppylib::write_access::{ContractKey, TurnId};
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::watch;

/// How the `setup` of a harness ended, as the harness tells its devices.
#[pyclass(name = "SetupSignal", frozen)]
#[derive(Debug)]
pub struct PySetupSignal {
    /// Gone once the setup ended.
    running: Mutex<Option<watch::Sender<bool>>>,
    told: watch::Receiver<bool>,
}

#[pymethods]
impl PySetupSignal {
    #[new]
    fn new() -> Self {
        let (running, told) = watch::channel(false);
        Self {
            running: Mutex::new(Some(running)),
            told,
        }
    }

    /// `setup` returned, so the node takes its writers.
    fn returned(&self) {
        let running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(running) = &*running {
            running.send_replace(true);
        }
    }

    /// `setup` ended. A node whose `setup` did not return before takes no
    /// writer any more.
    fn ended(&self) {
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}

/// A device of a harness, with the daemon that gives its writers their turns:
/// the mock that the node under test sends commands to, or the node under test
/// itself.
#[pyclass(name = "HarnessDevice", frozen)]
#[derive(Debug, Clone)]
pub struct PyHarnessDevice {
    inner: HarnessDevice,
}

impl From<HarnessDevice> for PyHarnessDevice {
    fn from(inner: HarnessDevice) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyHarnessDevice {
    /// Runs the mock `instance_id`, which implements the contract, on the
    /// router that `messenger` is connected to.
    #[staticmethod]
    fn mock<'py>(
        py: Python<'py>,
        messenger: &PyMessengerHandle,
        core_node: String,
        instance_id: String,
        contract_name: String,
        contract_tag: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let messenger = messenger.inner.clone();
        crate::py_future::future_into_py(py, async move {
            let contract = ContractKey::new(contract_name, contract_tag);
            HarnessDevice::mock(&messenger, &core_node, &instance_id, contract)
                .await
                .map(Self::from)
                .map_err(to_py_err)
        })
    }

    /// The contract that `node_runner` implements at `link_id`. `HarnessCore`
    /// calls it with the signal of its `setup`.
    #[staticmethod]
    fn of_node<'py>(
        py: Python<'py>,
        messenger: &PyMessengerHandle,
        node_runner: &PyNodeRunner,
        link_id: String,
        set_up: &PySetupSignal,
    ) -> PyResult<Bound<'py, PyAny>> {
        let messenger = messenger.inner.clone();
        let node_runner = node_runner.shared();
        let set_up = set_up.told.clone();
        crate::py_future::future_into_py(py, async move {
            HarnessDevice::of_node(&messenger, &node_runner, &link_id, set_up)
                .await
                .map(Self::from)
                .map_err(to_py_err)
        })
    }

    /// Links the writer slot `link_id` of `node` to the device, as the daemon
    /// of the node does at its start.
    fn link<'py>(
        &self,
        py: Python<'py>,
        node: PyProducerRef,
        link_id: String,
        access: PyWriteAccess,
    ) -> PyResult<Bound<'py, PyAny>> {
        let device = self.inner.clone();
        future_into_py_unit(py, async move {
            device
                .link(node.as_inner(), &link_id, access.into())
                .await
                .map_err(to_py_err)
        })
    }

    /// Links the mocked writer `instance_id` to the device, once the device
    /// runs. Raises `WriteAccessRefused`, which names the writer that excludes
    /// it or gives the reason of the device.
    fn writer_as<'py>(
        &self,
        py: Python<'py>,
        instance_id: String,
        access: PyWriteAccess,
    ) -> PyResult<Bound<'py, PyAny>> {
        let device = self.inner.clone();
        crate::py_future::future_into_py(py, async move {
            device
                .writer_as(&instance_id, access.into())
                .await
                .map(PyMockWriter::from)
                .map_err(to_py_err)
        })
    }

    /// Subscribes to every command that writers send to the device on one
    /// topic.
    fn commands<'py>(
        &self,
        py: Python<'py>,
        topic: String,
        qos: PyQoSProfile,
    ) -> PyResult<Bound<'py, PyAny>> {
        let device = self.inner.clone();
        crate::py_future::future_into_py(py, async move {
            device
                .commands(&topic, qos.into())
                .await
                .map(PyHarnessCommands::from)
                .map_err(to_py_err)
        })
    }

    /// The instance that is the device.
    #[getter]
    fn device(&self) -> PyProducerRef {
        PyProducerRef::from(self.inner.endpoint().device.clone())
    }

    /// The writer whose commands the device takes now, or `None`.
    fn writer(&self) -> Option<PyWriterRef> {
        self.inner.writer().map(PyWriterRef::from)
    }

    /// The number of the turn whose commands the device takes now, or `None`.
    fn turn(&self) -> Option<u64> {
        self.inner.turn().map(TurnId::get)
    }

    /// The writer of the device and every change of it.
    fn watch_writer(&self) -> PyWriterWatch {
        PyWriterWatch::from(self.inner.watch_writer())
    }

    /// Ends the turn of the writer, as an operator does with
    /// `peppy node free`.
    fn free<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let device = self.inner.clone();
        future_into_py_unit(py, async move {
            device.free().await;
            Ok(())
        })
    }

    /// Ends the turns of the device as the end of its process does, once its
    /// daemon noticed that.
    fn stop(&self) {
        let _runtime = pyo3_async_runtimes::tokio::get_runtime().enter();
        self.inner.stop();
    }
}

/// Every command that writers send to a device on one topic, in order, also
/// the command of a turn that ended.
#[pyclass(name = "HarnessCommands", frozen)]
#[derive(Debug)]
pub struct PyHarnessCommands {
    inner: Arc<tokio::sync::Mutex<HarnessCommands>>,
}

impl From<HarnessCommands> for PyHarnessCommands {
    fn from(commands: HarnessCommands) -> Self {
        Self {
            inner: Arc::new(tokio::sync::Mutex::new(commands)),
        }
    }
}

#[pymethods]
impl PyHarnessCommands {
    /// The next command as `(turn, message)`, with the number of the turn that
    /// it was sent under, or `None` once the session closes.
    fn on_next_message<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(&self.inner);
        crate::py_future::future_into_py(py, async move {
            let next = inner.lock().await.on_next_message().await;
            Ok(next.map(|(turn, message)| (turn.get(), PyTopicMessage::from(message))))
        })
    }
}

/// A mocked writer of a `HarnessDevice`.
#[pyclass(name = "MockWriter", frozen)]
#[derive(Debug)]
pub struct PyMockWriter {
    running: Mutex<Option<Arc<MockWriter>>>,
}

impl From<MockWriter> for PyMockWriter {
    fn from(writer: MockWriter) -> Self {
        Self {
            running: Mutex::new(Some(Arc::new(writer))),
        }
    }
}

impl PyMockWriter {
    fn running(&self) -> PyResult<Arc<MockWriter>> {
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| PyRuntimeError::new_err("the mocked writer ended"))
    }

    /// Takes the writer out for its end, which no other call of it may
    /// outlive.
    fn end(&self) -> PyResult<MockWriter> {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        let writer = running
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("the mocked writer ended"))?;
        Arc::try_unwrap(writer).map_err(|writer| {
            *running = Some(writer);
            PyRuntimeError::new_err("a call of the mocked writer still runs")
        })
    }
}

#[pymethods]
impl PyMockWriter {
    /// Asks for the turn of an `OnDemand` mock.
    fn acquire<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        acquire(py, self.running()?.endpoint().clone())
    }

    /// Declares the publisher of one topic to the device.
    fn publisher<'py>(
        &self,
        py: Python<'py>,
        topic: String,
        qos: PyQoSProfile,
    ) -> PyResult<Bound<'py, PyAny>> {
        let writer = self.running()?;
        crate::py_future::future_into_py(py, async move {
            writer
                .publisher(&topic, qos.into())
                .await
                .map(PyMockCommandPublisher::from)
                .map_err(to_py_err)
        })
    }

    /// The writer slot that the mock plays.
    fn identity(&self) -> PyResult<PyWriterRef> {
        Ok(PyWriterRef::from(self.running()?.identity().clone()))
    }

    /// How the mock gets its write access.
    fn access(&self) -> PyResult<PyWriteAccess> {
        Ok(PyWriteAccess::from(self.running()?.access()))
    }

    /// Ends the mock as the end of its process does: its daemon removes the
    /// link, and the turn ends with it.
    fn stop<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let writer = self.end()?;
        future_into_py_unit(py, async move { writer.stop().await.map_err(to_py_err) })
    }

    /// Ends the mock without a word of it: the daemon of the device finds out
    /// when it asks.
    fn crash(&self) -> PyResult<()> {
        self.end()?.crash();
        Ok(())
    }

    /// Cuts the daemon of the mock off, so that nobody can tell whether the
    /// mock still runs.
    fn cut_off(&self) -> PyResult<()> {
        self.running()?.cut_off();
        Ok(())
    }
}

/// Publishes one topic of a `MockWriter`. The first publish waits until the
/// subscription of the device is visible.
#[pyclass(name = "MockCommandPublisher", frozen)]
#[derive(Debug)]
pub struct PyMockCommandPublisher {
    inner: MockCommandPublisher,
}

impl From<MockCommandPublisher> for PyMockCommandPublisher {
    fn from(inner: MockCommandPublisher) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyMockCommandPublisher {
    /// Publishes under the turn that the mock has, or with no turn when it has
    /// none.
    fn publish<'py>(&self, py: Python<'py>, payload: Vec<u8>) -> PyResult<Bound<'py, PyAny>> {
        let publisher = self.inner.clone();
        future_into_py_unit(py, async move {
            publisher
                .publish(Payload::from(payload))
                .await
                .map_err(to_py_err)
        })
    }

    /// Publishes as a command of the turn with the number `turn`, also after
    /// it ended.
    fn publish_in_turn<'py>(
        &self,
        py: Python<'py>,
        turn: u64,
        payload: Vec<u8>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let turn = TurnId::new(turn)
            .ok_or_else(|| PyValueError::new_err(format!("{turn} is not the number of a turn")))?;
        let publisher = self.inner.clone();
        future_into_py_unit(py, async move {
            publisher
                .publish_in_turn(turn, Payload::from(payload))
                .await
                .map_err(to_py_err)
        })
    }
}

/// The turns of one device, for a unit test of device code with no harness, no
/// daemon and no messages.
#[pyclass(name = "MockTurns", frozen)]
#[derive(Debug)]
pub struct PyMockTurns {
    inner: Arc<MockTurns>,
}

#[pymethods]
impl PyMockTurns {
    #[new]
    fn new() -> Self {
        Self {
            inner: Arc::default(),
        }
    }

    /// Ends the turn that runs, if any, and starts one of the writer
    /// `instance_id`. Waits until the permits of the turn before it are
    /// closed, as a daemon does.
    fn start<'py>(&self, py: Python<'py>, instance_id: String) -> PyResult<Bound<'py, PyAny>> {
        let turns = Arc::clone(&self.inner);
        crate::py_future::future_into_py(py, async move {
            Ok(PyTurn::from(turns.start(&instance_id).await))
        })
    }

    /// Ends the turn that runs, if any, and waits until its permits are
    /// closed.
    fn end<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let turns = Arc::clone(&self.inner);
        future_into_py_unit(py, async move {
            turns.end().await;
            Ok(())
        })
    }
}

pub(crate) fn register(parent_module: &Bound<'_, PyModule>) -> PyResult<()> {
    let testing_module = PyModule::new(parent_module.py(), "testing")?;
    testing_module.add_class::<PySetupSignal>()?;
    testing_module.add_class::<PyHarnessDevice>()?;
    testing_module.add_class::<PyHarnessCommands>()?;
    testing_module.add_class::<PyMockWriter>()?;
    testing_module.add_class::<PyMockCommandPublisher>()?;
    testing_module.add_class::<PyMockTurns>()?;
    parent_module.add_submodule(&testing_module)?;
    Ok(())
}
