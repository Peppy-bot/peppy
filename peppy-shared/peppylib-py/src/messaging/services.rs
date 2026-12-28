use config::failure_kind::PeppyFailureKind;
use peppylib::ServiceMessenger;
use peppylib::messaging::{
    Failure, ServiceEndpoint, ServiceRequestContext, ServiceResponder, ServiceTarget,
};
use peppylib::types::Payload;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use std::sync::Arc;
use tokio::sync::Mutex;

use super::target::{PyProducerRef, PySenderTarget, ServedTargetArg};
use super::{PyMessengerHandle, PyTopicMessage, duration_from_secs_f64, to_py_err};

/// Python wrapper for a service request received by a listener.
///
/// Keeps the Rust [`ServiceRequestContext`] whole for the same reason
/// [`PyTopicMessage`] keeps its message: every getter borrows out of it, so
/// receiving a request copies nothing and Python pays a single copy of the
/// request body in the [`payload`](Self::payload) getter.
#[derive(Debug)]
#[pyclass(name = "ServiceRequestContext")]
pub struct PyServiceRequestContext {
    inner: ServiceRequestContext,
}

#[pymethods]
impl PyServiceRequestContext {
    #[getter]
    fn request_id(&self) -> &str {
        self.inner.request_id()
    }

    #[getter]
    fn payload<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, self.inner.message().payload_bytes().as_ref())
    }

    #[getter]
    fn instance_id(&self) -> &str {
        self.inner.message().instance_id()
    }

    #[getter]
    fn core_node(&self) -> &str {
        self.inner.message().core_node()
    }

    /// Returns the underlying message as a `TopicMessage`. Its `link_id` is
    /// empty: a service request arrives on a query keyexpr, whose caller slots
    /// encode no producer `link_id`.
    #[getter]
    fn message(&self) -> PyTopicMessage {
        PyTopicMessage::from(self.inner.message().clone())
    }
}

impl From<ServiceRequestContext> for PyServiceRequestContext {
    fn from(inner: ServiceRequestContext) -> Self {
        Self { inner }
    }
}

/// Python wrapper for [`ServiceResponder`]: the reply handle paired with a
/// request by [`PyServiceEndpoint::recv_next_request`]. Responding consumes
/// the underlying token, so it is held behind an `Option` and taken on first
/// use; a second respond raises `ValueError`.
#[derive(Debug)]
#[pyclass(name = "ServiceResponder")]
pub struct PyServiceResponder {
    inner: Arc<Mutex<Option<ServiceResponder>>>,
}

#[pymethods]
impl PyServiceResponder {
    /// Send the regular response payload for this request. The bytes are
    /// opaque to the framework and round-trip unchanged.
    fn respond<'py>(&self, py: Python<'py>, payload: Vec<u8>) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(&self.inner);
        super::future_into_py_unit(py, async move {
            let responder = inner
                .lock()
                .await
                .take()
                .ok_or_else(|| PyValueError::new_err("ServiceResponder already used"))?;
            responder
                .respond(Payload::from(payload))
                .await
                .map_err(to_py_err)?;
            Ok(())
        })
    }

    /// Send an error reply with the failure kind `kind` and `message`; the
    /// caller's `poll` raises it as a `FailureError`. Raises `ValueError` for
    /// a text that is not a failure kind name.
    fn respond_failure<'py>(
        &self,
        py: Python<'py>,
        kind: &str,
        message: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let failure = super::failure_from_py(kind, message)?;
        let inner = Arc::clone(&self.inner);
        super::future_into_py_unit(py, async move {
            let responder = inner
                .lock()
                .await
                .take()
                .ok_or_else(|| PyValueError::new_err("ServiceResponder already used"))?;
            responder
                .respond_failure(failure)
                .await
                .map_err(to_py_err)?;
            Ok(())
        })
    }
}

/// Python wrapper for a service endpoint that listens for incoming requests.
#[derive(Debug)]
#[pyclass(name = "ServiceEndpoint")]
pub struct PyServiceEndpoint {
    pub(crate) inner: Arc<Mutex<ServiceEndpoint>>,
}

#[pymethods]
impl PyServiceEndpoint {
    /// Wait for the next incoming request and return it with its reply
    /// handle, instead of pushing it through a handler callable.
    ///
    /// Returns a `(ServiceRequestContext, ServiceResponder)` tuple, or `None`
    /// when the listener has closed. This is the await-request → assert →
    /// respond shape mock services are built from: the caller inspects the
    /// request at its own pace and answers through the responder (each
    /// request must be answered exactly once). The framework ACK has already
    /// been sent when this returns, so the caller's `poll` is waiting on the
    /// responder, bounded by its own response timeout.
    fn recv_next_request<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(&self.inner);
        crate::py_future::future_into_py(py, async move {
            let mut endpoint = inner.lock().await;
            match endpoint.recv_next_request().await.map_err(to_py_err)? {
                Some((context, responder)) => Ok(Some((
                    PyServiceRequestContext::from(context),
                    PyServiceResponder {
                        inner: Arc::new(Mutex::new(Some(responder))),
                    },
                ))),
                None => Ok(None),
            }
        })
    }

    /// Handle the next incoming request using the provided handler callable.
    ///
    /// The handler receives a `ServiceRequestContext` and must return `bytes`.
    /// Both sync and async handlers are supported.
    ///
    /// Returns `True` after processing a request, or `False` if the listener was closed.
    /// Raises when the reply cannot be sent.
    fn handle_next_request<'py>(
        &self,
        py: Python<'py>,
        handler: Py<PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(&self.inner);
        crate::py_future::future_into_py(py, async move {
            // Phase 1: receive next request (pure Rust, no GIL needed)
            let recv_result = {
                let mut endpoint = inner.lock().await;
                endpoint.recv_next_request().await.map_err(to_py_err)?
            };

            let Some((context, responder)) = recv_result else {
                return Ok(false);
            };

            // Phase 2: call the Python handler. During interpreter shutdown
            // the handler can no longer run, so drop the request and report
            // the listener closed.
            let Some(answer) = python_answer(&handler, context).await else {
                return Ok(false);
            };
            // Phase 3: send response (pure Rust).
            let send_result = match answer {
                Ok(bytes) => responder.respond(Payload::from(bytes)).await,
                Err(failure) => responder.respond_failure(failure).await,
            };
            send_result.map_err(to_py_err)?;

            Ok(true)
        })
    }

    /// Answer each incoming request with the provided handler callable, from
    /// this one endpoint, until the listener closes.
    ///
    /// The handler is the one `handle_next_request` takes. A reply that does
    /// not reach its caller is logged, and the endpoint answers the next
    /// request; during interpreter shutdown, when the handler can no longer
    /// run, a request gets an error reply of the kind `resource_unavailable`.
    ///
    /// Returns `None` when the listener has closed, and raises when the
    /// endpoint cannot receive a request.
    fn handle_requests<'py>(
        &self,
        py: Python<'py>,
        handler: Py<PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(&self.inner);
        super::future_into_py_unit(py, async move {
            let handler = &handler;
            let mut endpoint = inner.lock().await;
            endpoint
                .handle_requests(async |context| {
                    let answer = python_answer(handler, context)
                        .await
                        .unwrap_or_else(|| Err(shutting_down()))?;
                    Ok(Payload::from(answer))
                })
                .await
                .map_err(to_py_err)
        })
    }
}

/// The answer of the Python `handler` to the request of `context`: its
/// response bytes, or the failure its caller receives as an error reply, a
/// `FailureError` with its kind and any other exception with
/// `attempt_failed`. Sync and async handlers are supported. None during
/// interpreter shutdown, when the handler can no longer run: the call
/// attaches to the interpreter through the shutdown gate.
async fn python_answer(
    handler: &Py<PyAny>,
    context: ServiceRequestContext,
) -> Option<Result<Vec<u8>, Failure>> {
    let py_context = PyServiceRequestContext::from(context);
    let handler_call = crate::py_future::try_attach_gated(|py| -> PyResult<_> {
        let result = handler.call1(py, (py_context,))?;
        if !result.bind(py).hasattr("__await__")? {
            return Ok(HandlerReply::Ready(result.extract::<Vec<u8>>(py)?));
        }
        let future = pyo3_async_runtimes::tokio::into_future(result.into_bound(py))?;
        Ok(HandlerReply::Pending(future))
    })?;
    Some(match handler_call {
        Ok(HandlerReply::Ready(bytes)) => Ok(bytes),
        Ok(HandlerReply::Pending(future)) => awaited_response_bytes(future.await),
        Err(err) => Err(super::failure_of_py_err(err)),
    })
}

/// The failure of a request a node that shuts down cannot answer.
fn shutting_down() -> Failure {
    Failure::new(
        PeppyFailureKind::ResourceUnavailable,
        "node is shutting down",
    )
}

/// What a Python service handler returned: the response bytes of a
/// synchronous handler, or the future of an async one.
enum HandlerReply<F> {
    Ready(Vec<u8>),
    Pending(F),
}

/// The response bytes an async handler resolved to, or the failure the
/// caller receives as an error reply. Extracting the bytes attaches to the
/// interpreter through the shutdown gate, so a node that is shutting down
/// answers with `resource_unavailable` instead.
fn awaited_response_bytes(awaited: PyResult<Py<PyAny>>) -> Result<Vec<u8>, Failure> {
    let value = awaited.map_err(super::failure_of_py_err)?;
    match crate::py_future::try_attach_gated(|py| value.extract::<Vec<u8>>(py)) {
        Some(extracted) => {
            extracted.map_err(|err| Failure::new(PeppyFailureKind::AttemptFailed, err.to_string()))
        }
        None => Err(shutting_down()),
    }
}

impl From<ServiceEndpoint> for PyServiceEndpoint {
    fn from(endpoint: ServiceEndpoint) -> Self {
        Self {
            inner: Arc::new(Mutex::new(endpoint)),
        }
    }
}

/// Python wrapper for `ServiceMessenger` (request-response pattern).
#[derive(Debug)]
#[pyclass(name = "ServiceMessenger")]
pub struct PyServiceMessenger;

#[pymethods]
impl PyServiceMessenger {
    /// Start listening for service requests.
    ///
    /// `as_identity` is `SenderTarget.node(name, tag)` for a service of the node
    /// itself, or `SenderTarget.contract(name, tag).at(endpoint)` for one of a
    /// contract.
    ///
    /// Returns a `ServiceEndpoint` that can be used to handle incoming requests.
    #[staticmethod]
    #[pyo3(signature = (messenger, as_core_node, as_instance_id, as_identity, as_service_name))]
    fn listen<'py>(
        py: Python<'py>,
        messenger: &PyMessengerHandle,
        as_core_node: String,
        as_instance_id: String,
        as_identity: ServedTargetArg,
        as_service_name: String,
    ) -> PyResult<Bound<'py, PyAny>> {
        let handle = messenger.inner.clone();
        let as_identity = as_identity.into_inner();
        crate::py_future::future_into_py(py, async move {
            let endpoint = ServiceMessenger::listen(
                &handle,
                &as_core_node,
                &as_instance_id,
                as_identity,
                &as_service_name,
            )
            .await
            .map_err(to_py_err)?;
            Ok(PyServiceEndpoint::from(endpoint))
        })
    }

    /// Check whether a service producer is reachable. `target` is the
    /// producer's full `(core_node, instance_id)` pair (`None` probes any
    /// matching producer).
    #[staticmethod]
    #[pyo3(signature = (messenger, bound_core_node, as_instance_id, to_target, to_service_name, target=None))]
    fn is_reachable<'py>(
        py: Python<'py>,
        messenger: &PyMessengerHandle,
        bound_core_node: String,
        as_instance_id: String,
        to_target: PySenderTarget,
        to_service_name: String,
        target: Option<PyProducerRef>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let handle = messenger.inner.clone();
        let to_target = to_target.into_inner();
        crate::py_future::future_into_py(py, async move {
            let target = target.map(PyProducerRef::into_inner);
            let reachable = ServiceMessenger::is_reachable(
                &handle,
                &bound_core_node,
                &as_instance_id,
                to_target,
                &to_service_name,
                target
                    .as_ref()
                    .map_or(ServiceTarget::Any, ServiceTarget::Producer),
            )
            .await
            .map_err(to_py_err)?;
            Ok(reachable)
        })
    }

    /// Send a request to a service and wait for a response. `target` is the
    /// producer's full `(core_node, instance_id)` pair: `Some` pins it (no
    /// discovery), `None` is a genuine wildcard (discover-then-pin).
    /// Generated `poll` wrappers pass their explicit `target` parameter, a
    /// membership-checked member of the slot's bound set.
    #[staticmethod]
    #[pyo3(signature = (messenger, bound_core_node, as_instance_id, to_target, to_service_name, target=None, request_payload=vec![], response_timeout_secs=2.0))]
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the parameters of the Python method"
    )]
    fn poll<'py>(
        py: Python<'py>,
        messenger: &PyMessengerHandle,
        bound_core_node: String,
        as_instance_id: String,
        to_target: PySenderTarget,
        to_service_name: String,
        target: Option<PyProducerRef>,
        request_payload: Vec<u8>,
        response_timeout_secs: f64,
    ) -> PyResult<Bound<'py, PyAny>> {
        let response_timeout =
            duration_from_secs_f64("response_timeout_secs", response_timeout_secs)?;
        let handle = messenger.inner.clone();
        let to_target = to_target.into_inner();
        crate::py_future::future_into_py(py, async move {
            let target = target.map(PyProducerRef::into_inner);
            let response = ServiceMessenger::poll(
                &handle,
                &bound_core_node,
                &as_instance_id,
                to_target,
                &to_service_name,
                target
                    .as_ref()
                    .map_or(ServiceTarget::Any, ServiceTarget::Producer),
                Payload::from(request_payload),
                response_timeout,
            )
            .await
            .map_err(to_py_err)?;
            Ok(PyTopicMessage::from(response))
        })
    }
}

/// Register the services submodule
pub(crate) fn register(parent_module: &Bound<'_, PyModule>) -> PyResult<()> {
    let services_module = PyModule::new(parent_module.py(), "services")?;
    services_module.add_class::<PyServiceMessenger>()?;
    services_module.add_class::<PyServiceEndpoint>()?;
    services_module.add_class::<PyServiceRequestContext>()?;
    services_module.add_class::<PyServiceResponder>()?;
    parent_module.add_submodule(&services_module)?;
    Ok(())
}
