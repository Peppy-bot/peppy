use config::runtime::{EndpointRef, Name};
use peppylib::messaging::{
    ContractIdentifier, NodeIdentifier, PairingIdentifier, ProducerRef, SenderTarget,
    SenderTargetError, ServedTarget,
};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

#[expect(
    clippy::needless_pass_by_value,
    reason = "`map_err` hands the error over by value"
)]
fn sender_target_error_to_py(err: SenderTargetError) -> PyErr {
    PyValueError::new_err(err.to_string())
}

/// Python wrapper for [`SenderTarget`]. Mirrors the Rust API: construct via
/// the `node(name, tag)` / `contract(name, tag)` static methods. Each
/// emission addresses either a node or a contract, never both. The wire
/// format embeds a `contract` / `node` discriminator so the two namespaces
/// cannot collide.
///
/// Subscribers that should match any publisher pass `None` for `from_target`
/// in `subscribe()` rather than constructing a wildcard `SenderTarget`.
#[pyclass(name = "SenderTarget", frozen, eq, hash, from_py_object)]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PySenderTarget {
    pub(crate) inner: SenderTarget,
}

#[pymethods]
impl PySenderTarget {
    /// Build a node-shaped target. `name` is the node's `manifest.name`,
    /// `tag` is the node's `manifest.tag`. Raises `ValueError` if either
    /// segment fails validation (empty, contains `/`, or collides with a
    /// reserved sentinel).
    #[staticmethod]
    fn node(name: &str, tag: &str) -> PyResult<Self> {
        NodeIdentifier::new(name, tag)
            .map(|inner| Self {
                inner: SenderTarget::Node(inner),
            })
            .map_err(sender_target_error_to_py)
    }

    /// Build a contract-shaped target. Used for topics / services / actions
    /// backed by a `manifest.implements` slot. Raises `ValueError` if either
    /// segment fails validation.
    #[staticmethod]
    fn contract(name: &str, tag: &str) -> PyResult<Self> {
        ContractIdentifier::new(name, tag)
            .map(|inner| Self {
                inner: SenderTarget::Contract(inner),
            })
            .map_err(sender_target_error_to_py)
    }

    /// Build a pairing-shaped target. Used for topics exchanged over a
    /// `depends_on.pairings` slot. Raises `ValueError` if either segment
    /// fails validation.
    #[staticmethod]
    fn pairing(name: &str, tag: &str) -> PyResult<Self> {
        PairingIdentifier::new(name, tag)
            .map(|inner| Self {
                inner: SenderTarget::Pairing(inner),
            })
            .map_err(sender_target_error_to_py)
    }

    /// What a producer of this contract serves: the contract at `endpoint`, an
    /// `EndpointRef` or the text of one. A node serves a target of its own with
    /// no endpoint.
    fn at(&self, endpoint: EndpointArg) -> PyResult<PyServedTarget> {
        let inner = self.inner.clone().at(endpoint.parse()?);
        Ok(PyServedTarget { inner })
    }

    #[getter]
    fn is_node(&self) -> bool {
        self.inner.is_node()
    }

    #[getter]
    fn is_contract(&self) -> bool {
        self.inner.is_contract()
    }

    #[getter]
    fn is_pairing(&self) -> bool {
        self.inner.is_pairing()
    }

    #[getter]
    fn name(&self) -> &str {
        self.inner.name()
    }

    #[getter]
    fn tag(&self) -> &str {
        self.inner.tag()
    }

    fn __repr__(&self) -> String {
        match &self.inner {
            SenderTarget::Node(_) => {
                format!(
                    "SenderTarget.node({:?}, {:?})",
                    self.inner.name(),
                    self.inner.tag()
                )
            }
            SenderTarget::Contract(_) => {
                format!(
                    "SenderTarget.contract({:?}, {:?})",
                    self.inner.name(),
                    self.inner.tag()
                )
            }
            SenderTarget::Pairing(_) => {
                format!(
                    "SenderTarget.pairing({:?}, {:?})",
                    self.inner.name(),
                    self.inner.tag()
                )
            }
        }
    }
}

impl PySenderTarget {
    pub(crate) fn into_inner(self) -> SenderTarget {
        self.inner
    }
}

/// A contract at one endpoint, which a producer serves: the answer of
/// `SenderTarget.contract(...).at(...)`.
#[pyclass(name = "ServedTarget", frozen, from_py_object)]
#[derive(Debug, Clone)]
pub(crate) struct PyServedTarget {
    inner: ServedTarget,
}

/// What a listener serves: a node as its `SenderTarget`, or a contract at an
/// endpoint as its `ServedTarget`.
#[derive(Debug, FromPyObject)]
pub(crate) enum ServedTargetArg {
    Served(PyServedTarget),
    Node(PySenderTarget),
}

impl ServedTargetArg {
    pub(crate) fn into_inner(self) -> ServedTarget {
        match self {
            Self::Served(served) => served.inner,
            Self::Node(target) => target.into_inner().into(),
        }
    }
}

/// The name of one endpoint of an instance: the `link_id` of the implementation
/// slot, with the name of the endpoint at a slot that offers several. Its text
/// is `<slot>` or `<slot>/<endpoint>`, the part of a link target after the
/// instance. An endpoint of a robot copy is named `<copy>.<part>`.
#[pyclass(name = "EndpointRef", frozen, eq, hash, str, from_py_object)]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PyEndpointRef {
    inner: EndpointRef,
}

#[pymethods]
impl PyEndpointRef {
    /// Raises `ValueError` for a text that names no endpoint.
    #[new]
    fn new(text: &str) -> PyResult<Self> {
        parse_endpoint(text).map(Self::from)
    }

    /// The `link_id` of the implementation slot.
    #[getter]
    fn slot(&self) -> &str {
        self.inner.slot().as_str()
    }

    /// The robot copy that the endpoint is a part of, or `None`.
    #[getter]
    fn copy(&self) -> Option<&str> {
        self.inner.copy().map(Name::as_str)
    }

    /// The name of the endpoint without its copy, or `None` at a slot that
    /// offers one endpoint.
    #[getter]
    fn part(&self) -> Option<&str> {
        self.inner.member().map(|member| member.part().as_str())
    }

    /// The endpoint as one segment of a wire address, the `link_id` of the
    /// topics that are published at it.
    fn to_wire_segment(&self) -> String {
        self.inner.to_wire_segment()
    }

    fn __repr__(&self) -> String {
        format!("EndpointRef({:?})", self.inner.to_string())
    }
}

impl std::fmt::Display for PyEndpointRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.fmt(f)
    }
}

impl From<EndpointRef> for PyEndpointRef {
    fn from(inner: EndpointRef) -> Self {
        Self { inner }
    }
}

/// An endpoint as a caller names it: an `EndpointRef`, or the text of one.
#[derive(Debug, FromPyObject)]
pub(crate) enum EndpointArg {
    Ref(PyEndpointRef),
    Text(String),
}

impl EndpointArg {
    pub(crate) fn parse(self) -> PyResult<EndpointRef> {
        match self {
            Self::Ref(endpoint) => Ok(endpoint.inner),
            Self::Text(text) => parse_endpoint(&text),
        }
    }
}

fn parse_endpoint(text: &str) -> PyResult<EndpointRef> {
    text.parse()
        .map_err(|error| PyValueError::new_err(format!("`{text}` names no endpoint: {error}")))
}

/// Python wrapper for [`ProducerRef`], the full address of a producer: its
/// `(core_node, instance_id)` identity, and the endpoint of it that a contract
/// link names. Returned alongside every consumed message, and accepted by every
/// producer-targeting call site (topic subscribe, service poll, action
/// `send_goal`) so a consumer can pass the address it received straight back.
/// `instance_id` alone is only unique within one stack, and one instance can
/// offer several endpoints, so consumers key per-slot state on the whole
/// address.
/// `frozen, eq, hash` make it usable directly as a `dict` key, mirroring the
/// Rust `HashMap<ProducerRef, _>` idiom. `from_py_object` lets it be extracted
/// as a call argument.
#[pyclass(name = "ProducerRef", frozen, eq, hash, from_py_object)]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PyProducerRef {
    pub(crate) inner: ProducerRef,
}

#[pymethods]
impl PyProducerRef {
    /// `endpoint` is an `EndpointRef` or the text of one, and `None` for the
    /// address of an instance alone.
    #[new]
    #[pyo3(signature = (core_node, instance_id, endpoint=None))]
    fn new(
        core_node: String,
        instance_id: String,
        endpoint: Option<EndpointArg>,
    ) -> PyResult<Self> {
        let endpoint = endpoint.map(EndpointArg::parse).transpose()?;
        Ok(Self {
            inner: ProducerRef::new(core_node, instance_id).with_endpoint(endpoint),
        })
    }

    #[getter]
    fn core_node(&self) -> &str {
        &self.inner.core_node
    }

    #[getter]
    fn instance_id(&self) -> &str {
        &self.inner.instance_id
    }

    /// The endpoint that the address names, or `None` for the address of an
    /// instance alone.
    #[getter]
    fn endpoint(&self) -> Option<PyEndpointRef> {
        self.inner.endpoint.clone().map(PyEndpointRef::from)
    }

    /// The address without its core node, as a launcher writes the target of a
    /// link: `<instance_id>`, with `/<slot>` or `/<slot>/<endpoint>` for an
    /// endpoint.
    fn link_target(&self) -> String {
        self.inner.link_target()
    }

    fn __repr__(&self) -> String {
        super::repr_producer(&self.inner)
    }
}

impl PyProducerRef {
    pub(crate) fn into_inner(self) -> ProducerRef {
        self.inner
    }

    pub(crate) fn as_inner(&self) -> &ProducerRef {
        &self.inner
    }
}

impl From<ProducerRef> for PyProducerRef {
    fn from(inner: ProducerRef) -> Self {
        Self { inner }
    }
}
