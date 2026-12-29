use super::target::{PyProducerRef, PySenderTarget};
use super::{PyMessengerHandle, duration_from_secs_f64, future_into_py_unit, to_py_err};
use crate::config::{PyQoSProfile, PyTopicRetention};
use config::node::TopicRetention;
use peppylib::messaging::{ProducerRef, Subscription, TopicBuffer, TopicMessenger, TopicPublisher};
use peppylib::runtime::BoundSetSubscription;
use peppylib::types::{Message, Payload};
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use std::sync::Arc;
use tokio::sync::Mutex;

/// Python wrapper for `TopicMessage`
///
/// Keeps the received [`Message`] whole instead of destructuring it into owned
/// fields. The message already owns every string the getters return and its
/// payload is a refcounted handle on the transport buffer, so building this
/// wrapper copies nothing. Python pays a single copy of the wire bytes, in the
/// [`payload`](Self::payload) getter, and that one is unavoidable: `PyBytes`
/// owns its buffer and needs the GIL, while reception runs without it.
#[derive(Debug)]
#[pyclass(name = "TopicMessage")]
pub struct PyTopicMessage {
    inner: Message,
}

#[pymethods]
impl PyTopicMessage {
    #[getter]
    fn payload<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, self.inner.payload_bytes().as_ref())
    }

    #[getter]
    fn instance_id(&self) -> &str {
        self.inner.instance_id()
    }

    #[getter]
    fn core_node(&self) -> &str {
        self.inner.core_node()
    }

    /// The producer's bound `link_id`, parsed from the inbound topic keyexpr.
    /// On a pairing subscription this is the peer's own slot `link_id`, which is
    /// what the Rust forwarding path re-checks against the slot's pin; exposing
    /// it here lets a Python node make the same check. Empty for messages that
    /// arrived via a non-topic path, where the keyexpr encodes no `link_id`.
    #[getter]
    fn link_id(&self) -> &str {
        self.inner.link_id()
    }

    /// The instance that published the message, as a structured
    /// [`PyProducerRef`] with no endpoint. A subscription of a consumer slot
    /// yields the full address of the bound producer beside the message.
    #[getter]
    fn producer(&self) -> PyProducerRef {
        PyProducerRef::from(ProducerRef::new(
            self.inner.core_node(),
            self.inner.instance_id(),
        ))
    }
}

impl From<Message> for PyTopicMessage {
    fn from(inner: Message) -> Self {
        Self { inner }
    }
}

/// Python wrapper for Subscription
#[derive(Debug)]
#[pyclass(name = "Subscription")]
pub struct PySubscription {
    inner: Arc<Mutex<Subscription>>,
}

#[pymethods]
impl PySubscription {
    /// Wait for and receive the next message.
    fn on_next_message<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(&self.inner);
        crate::py_future::future_into_py(py, async move {
            let mut subscription = inner.lock().await;
            match subscription.on_next_message().await {
                Some(message) => Ok(Some(PyTopicMessage::from(message))),
                None => Ok(None),
            }
        })
    }
}

/// Python wrapper for a consumer slot's bound-set subscription, vended by
/// `node_runner.subscribe_bound_set(...)`: one producer-pinned wire
/// subscription per producer currently bound to the slot, merged behind a
/// single `on_next_message` that yields `(producer, message)` tuples. See
/// [`BoundSetSubscription`] for the merge semantics (per-producer order, fair
/// polling, drain-before-shutdown, empty-set pending, producers joining and
/// leaving the set).
#[derive(Debug)]
#[pyclass(name = "BoundSetSubscription")]
pub struct PyBoundSetSubscription {
    pub(crate) inner: Arc<Mutex<BoundSetSubscription>>,
}

#[pymethods]
impl PyBoundSetSubscription {
    /// Wait for the next message from any bound producer. Returns a
    /// `(ProducerRef, TopicMessage)` tuple, or `None` once the node is
    /// shutting down and no queued message remains.
    fn on_next_message<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(&self.inner);
        crate::py_future::future_into_py(py, async move {
            let mut subscription = inner.lock().await;
            match subscription.on_next_message().await {
                Some((producer, message)) => Ok(Some((
                    PyProducerRef::from(producer),
                    PyTopicMessage::from(message),
                ))),
                None => Ok(None),
            }
        })
    }
}

/// How a topic subscription holds the messages its reader has not taken yet.
///
/// Exposes `peppylib::messaging::TopicBuffer` to Python. `Backpressure` waits
/// for room: the transport waits with the subscription, which holds up every
/// message that arrives over the same connection, not only the topic's.
/// `KeepLatest` keeps the newest messages and drops the oldest unread one when
/// the queue is full, so the transport never waits for the reader.
#[pyclass(name = "TopicBuffer", eq, eq_int, from_py_object)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PyTopicBuffer {
    Backpressure,
    KeepLatest,
}

impl From<PyTopicBuffer> for TopicBuffer {
    fn from(buffer: PyTopicBuffer) -> Self {
        match buffer {
            PyTopicBuffer::Backpressure => Self::Backpressure,
            PyTopicBuffer::KeepLatest => Self::KeepLatest,
        }
    }
}

/// Python wrapper for `TopicMessenger`
#[derive(Debug)]
#[pyclass(name = "TopicMessenger")]
pub struct PyTopicMessenger;

#[pymethods]
impl PyTopicMessenger {
    /// Subscribe to a topic from one producer. Pass
    /// `SenderTarget.node(name, tag)` or `SenderTarget.contract(name, tag)`
    /// to match the publisher's target. `from_producer` is a full
    /// [`ProducerRef`](peppylib::messaging::ProducerRef) identity pinned
    /// on the wire: only that producer's publishes reach the
    /// subscription. Generated consumed topics never splice this: they go
    /// through `node_runner.subscribe_bound_set(...)`, which follows the
    /// slot's complete bound set for every cardinality.
    ///
    /// `retention` is the topic's declared policy. `buffer` holds the
    /// messages the reader has not taken yet: `TopicBuffer.Backpressure` for
    /// a reader that consumes the stream, `TopicBuffer.KeepLatest` for a
    /// reader that can leave messages unread, such as a test that observes a
    /// node.
    #[staticmethod]
    #[pyo3(signature = (messenger, as_core_node, as_instance_id, from_target, to_topic, from_producer, qos, retention, buffer))]
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the parameters of the Python method"
    )]
    fn subscribe<'py>(
        py: Python<'py>,
        messenger: &PyMessengerHandle,
        as_core_node: String,
        as_instance_id: String,
        from_target: PySenderTarget,
        to_topic: String,
        from_producer: PyProducerRef,
        qos: PyQoSProfile,
        retention: PyTopicRetention,
        buffer: PyTopicBuffer,
    ) -> PyResult<Bound<'py, PyAny>> {
        let handle = messenger.inner.clone();
        let from_target = from_target.into_inner();
        let retention = TopicRetention::from(retention);
        crate::py_future::future_into_py(py, async move {
            let subscription = TopicMessenger::subscribe(
                &handle,
                &as_core_node,
                &as_instance_id,
                from_target,
                &to_topic,
                &from_producer.into_inner(),
                qos.into(),
                retention,
                buffer.into(),
            )
            .await
            .map_err(to_py_err)?;

            Ok(PySubscription {
                inner: Arc::new(Mutex::new(subscription)),
            })
        })
    }

    /// [`wait_for_subscriber`](Self::wait_for_subscriber) for a pairing
    /// publisher from this node's slot `link_id` to `peer`: the match is
    /// checked against the keyexpr that publisher emits on, both ends of
    /// the pair included.
    #[staticmethod]
    #[pyo3(signature = (messenger, as_core_node, as_instance_id, pairing_target, link_id, as_topic_name, peer, timeout_secs))]
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the parameters of the Python method"
    )]
    fn wait_for_pairing_subscriber<'py>(
        py: Python<'py>,
        messenger: &PyMessengerHandle,
        as_core_node: String,
        as_instance_id: String,
        pairing_target: PySenderTarget,
        link_id: String,
        as_topic_name: String,
        peer: &super::PyPeerInfo,
        timeout_secs: f64,
    ) -> PyResult<Bound<'py, PyAny>> {
        let timeout = duration_from_secs_f64("timeout_secs", timeout_secs)?;
        let handle = messenger.inner.clone();
        let pairing_target = pairing_target.into_inner();
        let peer = peer.inner.clone();
        crate::py_future::future_into_py(py, async move {
            let matched = TopicMessenger::wait_for_pairing_subscriber(
                &handle,
                &as_core_node,
                &as_instance_id,
                pairing_target,
                &link_id,
                &as_topic_name,
                &peer,
                timeout,
            )
            .await
            .map_err(to_py_err)?;
            Ok(matched)
        })
    }

    /// Waits until a subscriber of what this identity, a consumer of
    /// `contract`, emits on `as_topic_name` to `device` is visible. Answers
    /// whether one was within `timeout_secs`.
    #[staticmethod]
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the parameters of the Python method"
    )]
    fn wait_for_device_subscriber<'py>(
        py: Python<'py>,
        messenger: &PyMessengerHandle,
        as_core_node: String,
        as_instance_id: String,
        contract: PySenderTarget,
        as_topic_name: String,
        device: PyProducerRef,
        timeout_secs: f64,
    ) -> PyResult<Bound<'py, PyAny>> {
        let timeout = duration_from_secs_f64("timeout_secs", timeout_secs)?;
        let handle = messenger.inner.clone();
        crate::py_future::future_into_py(py, async move {
            TopicMessenger::wait_for_device_subscriber(
                &handle,
                &as_core_node,
                &as_instance_id,
                contract.into_inner(),
                &as_topic_name,
                device.as_inner(),
                timeout,
            )
            .await
            .map_err(to_py_err)
        })
    }

    /// Declares a pairing publisher from the mock's slot `link_id` to `peer`
    /// (the node under test, on its slot): the wire shape a pairing emission
    /// has, for a mock playing the other end of a pair.
    #[staticmethod]
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the parameters of the Python method"
    )]
    fn declare_pairing_publisher<'py>(
        py: Python<'py>,
        messenger: &PyMessengerHandle,
        as_core_node: String,
        as_instance_id: String,
        pairing_target: PySenderTarget,
        link_id: String,
        as_topic_name: String,
        qos: PyQoSProfile,
        peer: &super::PyPeerInfo,
    ) -> PyResult<Bound<'py, PyAny>> {
        let handle = messenger.inner.clone();
        let pairing_target = pairing_target.into_inner();
        let peer = peer.inner.clone();
        crate::py_future::future_into_py(py, async move {
            let publisher = TopicMessenger::declare_pairing_publisher(
                &handle,
                &as_core_node,
                &as_instance_id,
                pairing_target,
                &link_id,
                &as_topic_name,
                qos.into(),
                &peer,
            )
            .await
            .map_err(to_py_err)?;
            Ok(PyTopicPublisher { inner: publisher })
        })
    }

    /// A statically pinned peer-topic subscription: producer, pairing
    /// target, producer-side `link_id` and the mock's own slot `as_link_id`
    /// all pinned, the exact wire shape of a paired peer's subscription,
    /// without the pin-following machinery (a test mock's pin never
    /// changes). Test-support seam (`peppylib::testing`); generated pairing
    /// mocks use it to receive the topics the node under test emits to them.
    /// The subscription keeps the newest messages, so a test can leave it
    /// unread without holding up the mock's session.
    #[staticmethod]
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the parameters of the Python method"
    )]
    fn subscribe_peer_pinned<'py>(
        py: Python<'py>,
        messenger: &PyMessengerHandle,
        as_core_node: String,
        as_instance_id: String,
        as_link_id: String,
        pairing_target: PySenderTarget,
        peer: PyProducerRef,
        peer_link_id: String,
        to_topic: String,
        qos: PyQoSProfile,
    ) -> PyResult<Bound<'py, PyAny>> {
        let handle = messenger.inner.clone();
        let pairing_target = pairing_target.into_inner();
        crate::py_future::future_into_py(py, async move {
            let subscription = peppylib::testing::subscribe_peer_pinned(
                &handle,
                &as_core_node,
                &as_instance_id,
                &as_link_id,
                pairing_target,
                &peer.into_inner(),
                &peer_link_id,
                &to_topic,
                qos.into(),
            )
            .await
            .map_err(to_py_err)?;

            Ok(PySubscription {
                inner: Arc::new(Mutex::new(subscription)),
            })
        })
    }

    /// Wait until a subscriber for this topic is known to the publisher's
    /// session, or `timeout_secs` elapses; returns whether a match was
    /// observed.
    ///
    /// In peer mode a freshly-connected publisher learns about existing
    /// subscribers through gossip, which is not instantaneous, so its first
    /// publish can be dropped before discovery propagates. Call this first
    /// when the very first publish must reach an already-running subscriber;
    /// it returns as soon as a match is observed (no fixed sleep). Mirrors
    /// the Rust `TopicMessenger::wait_for_subscriber`.
    #[staticmethod]
    #[pyo3(signature = (messenger, as_core_node, as_instance_id, as_target, as_topic_name, timeout_secs))]
    fn wait_for_subscriber<'py>(
        py: Python<'py>,
        messenger: &PyMessengerHandle,
        as_core_node: String,
        as_instance_id: String,
        as_target: PySenderTarget,
        as_topic_name: String,
        timeout_secs: f64,
    ) -> PyResult<Bound<'py, PyAny>> {
        Self::wait_for_subscriber_with_link_id(
            py,
            messenger,
            as_core_node,
            as_instance_id,
            as_target,
            as_topic_name,
            timeout_secs,
            None,
        )
    }

    /// [`wait_for_subscriber`](Self::wait_for_subscriber) for a publisher
    /// bound under a concrete producer-side `link_id` (a pairing slot
    /// publisher): the match is checked against the same keyexpr the
    /// publisher will emit on, `link_id` segment included. `link_id` of `None`
    /// matches the reserved default `_` segment.
    #[staticmethod]
    #[pyo3(signature = (messenger, as_core_node, as_instance_id, as_target, as_topic_name, timeout_secs, link_id=None))]
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the parameters of the Python method"
    )]
    fn wait_for_subscriber_with_link_id<'py>(
        py: Python<'py>,
        messenger: &PyMessengerHandle,
        as_core_node: String,
        as_instance_id: String,
        as_target: PySenderTarget,
        as_topic_name: String,
        timeout_secs: f64,
        link_id: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let timeout = duration_from_secs_f64("timeout_secs", timeout_secs)?;
        let handle = messenger.inner.clone();
        let as_target = as_target.into_inner();
        crate::py_future::future_into_py(py, async move {
            let matched = TopicMessenger::wait_for_subscriber_with_link_id(
                &handle,
                &as_core_node,
                &as_instance_id,
                as_target,
                link_id.as_deref(),
                &as_topic_name,
                timeout,
            )
            .await
            .map_err(to_py_err)?;
            Ok(matched)
        })
    }

    /// Declare a reusable publisher for a topic and return a [`PyTopicPublisher`].
    ///
    /// This is the only topic-publish path. The central messenger lock is taken
    /// ONCE here, at declaration; every subsequent `publisher.publish(...)` is
    /// lock-free. Declare once, then publish per message (a camera streaming
    /// frames, a sensor at rate).
    ///
    /// `link_id` binds the publisher under a concrete producer-side `link_id`
    /// wire segment: the slot of a pairing publisher, or the endpoint of a
    /// contract publisher, whose segment is `<slot>` or `<slot>.<endpoint>`.
    /// `None` is the reserved default `_` segment of a node's own topic.
    ///
    /// `retention` is the topic's declared policy.
    /// With `TopicRetention.latest(depth)` the node's session keeps the
    /// topic's newest messages until the node stops, for subscribers that
    /// join later.
    #[staticmethod]
    #[pyo3(signature = (messenger, as_core_node, as_instance_id, as_target, as_topic_name, qos, retention, link_id=None))]
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the parameters of the Python method"
    )]
    fn declare_publisher<'py>(
        py: Python<'py>,
        messenger: &PyMessengerHandle,
        as_core_node: String,
        as_instance_id: String,
        as_target: PySenderTarget,
        as_topic_name: String,
        qos: PyQoSProfile,
        retention: PyTopicRetention,
        link_id: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let handle = messenger.inner.clone();
        let as_target = as_target.into_inner();
        let retention = TopicRetention::from(retention);
        crate::py_future::future_into_py(py, async move {
            let publisher = TopicMessenger::declare_publisher(
                &handle,
                &as_core_node,
                &as_instance_id,
                as_target,
                link_id.as_deref(),
                &as_topic_name,
                qos.into(),
                retention,
            )
            .await
            .map_err(to_py_err)?;
            Ok(PyTopicPublisher { inner: publisher })
        })
    }
}

impl From<TopicPublisher> for PyTopicPublisher {
    fn from(inner: TopicPublisher) -> Self {
        Self { inner }
    }
}

/// Python wrapper for a lock-free per-topic publisher, vended by
/// [`PyTopicMessenger::declare_publisher`]. Holds the topic binding so each
/// `publish` skips the central messenger lock; clone-cheap (an `Arc` bump).
#[derive(Debug)]
#[pyclass(name = "TopicPublisher")]
pub struct PyTopicPublisher {
    pub(crate) inner: TopicPublisher,
}

#[pymethods]
impl PyTopicPublisher {
    /// Publish a payload on the declared topic. Lock-free on the hot path.
    fn publish<'py>(&self, py: Python<'py>, payload: Vec<u8>) -> PyResult<Bound<'py, PyAny>> {
        let publisher = self.inner.clone();
        future_into_py_unit(py, async move {
            publisher
                .publish(Payload::from(payload))
                .await
                .map_err(to_py_err)?;
            Ok(())
        })
    }
}
