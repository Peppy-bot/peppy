use super::lifetime::LimitedPublisher;
use super::{Lifetime, MessengerHandle, ProducerRef};
use crate::error::{Error, Result};
use crate::types::{Message, Payload};
use config::node::{QoSProfile, TopicRetention};
use config::runtime::EndpointRef;
use pmi::{MessengerPublisher, SenderTarget, TopicBuffer, TopicWireReceiver, TopicWireSender};

use std::sync::Arc;

/// A consumer-side topic subscription. Producer selection happens entirely
/// on the wire: a dep-slot subscription pins the bound producer's full
/// `(core_node, instance_id)` pair in the keyexpr, and infra subscriptions
/// deliberately wildcard it. So every message the wire delivers surfaces to
/// user code; there is no in-process producer filtering.
#[derive(Debug)]
pub struct Subscription {
    inner: pmi::Subscription,
}

impl Subscription {
    pub(crate) fn new(inner: pmi::Subscription) -> Self {
        Self { inner }
    }

    pub async fn on_next_message(&mut self) -> Option<Message> {
        let raw = self.inner.rx.recv_async().await.ok()?;
        Some(Message::from(raw))
    }

    pub(crate) fn try_on_next_message(
        &mut self,
    ) -> std::result::Result<Message, crate::types::TryRecvError> {
        match self.inner.rx.try_recv() {
            Ok(raw) => Ok(Message::from(raw)),
            Err(err) => Err(crate::types::TryRecvError::from(err)),
        }
    }

    /// The underlying wire receiver, which a pinned slot's reader polls beside
    /// its other members' (see `crate::runtime::slot_stream`).
    pub(crate) fn wire_receiver(&self) -> &flume::Receiver<pmi::TopicMessage> {
        &self.inner.rx
    }
}

#[derive(Debug)]
pub struct TopicMessenger;

impl TopicMessenger {
    /// Subscribe to a topic published by a specific target. `from_target`
    /// filters on the publisher's identity: consumer dep slots always
    /// know the producer's node / interface target; a stream with no
    /// target to consult is an infra topic and goes through
    /// [`Self::subscribe_target_scoped`].
    /// `from_producer` is one producer: its full `(core_node, instance_id)`
    /// pair is pinned on the wire, with its endpoint for a topic of a contract,
    /// so only that producer's publishes ever reach this subscription. There is
    /// no separate `core_node` parameter: producer identity always travels as
    /// a whole. Generated
    /// consumed topics never splice this: they go through
    /// [`crate::runtime::subscribe_bound_set`], which follows the slot's
    /// complete bound set for every cardinality.
    ///
    /// `retention` is the topic's declared policy. With
    /// [`TopicRetention::Latest`] the subscription also yields the messages
    /// the producer retains, in the order it published them.
    ///
    /// `buffer` holds the messages the subscription's reader has not taken
    /// yet: [`TopicBuffer::Backpressure`] for a reader that consumes the
    /// stream, such as a node, and [`TopicBuffer::KeepLatest`] for a reader
    /// that can leave messages unread, such as a test that observes a node.
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the segments of the wire address and the options of the call"
    )]
    pub async fn subscribe(
        messenger: &MessengerHandle,
        as_core_node: &str,
        as_instance_id: &str,
        from_target: SenderTarget,
        to_topic: &str,
        from_producer: &ProducerRef,
        qos: QoSProfile,
        retention: TopicRetention,
        buffer: TopicBuffer,
    ) -> Result<Subscription> {
        if from_target.is_contract() && from_producer.endpoint.is_none() {
            return Err(pmi::PeppyMessagingInterfaceError::ContractNamesNoEndpoint.into());
        }
        let endpoint = from_producer
            .endpoint
            .as_ref()
            .map(EndpointRef::to_wire_segment);
        let recv = TopicWireReceiver::new(
            as_core_node,
            as_instance_id,
            Some(from_producer.core_node.as_str()),
            Some(from_producer.instance_id.as_str()),
            Some(from_target),
            endpoint.as_deref(),
            to_topic,
        )?;
        let subscription = messenger
            .subscribe_to_topic(&recv, qos, retention, buffer)
            .await?;
        Ok(Subscription::new(subscription))
    }

    /// Subscribe to a framework infra topic, scoped by the publisher's
    /// target identity alone while its per-boot `(core_node, instance_id)`
    /// pair stays wildcarded on the wire. Used for streams whose producer
    /// identity is unknowable or deliberately open: a node following its
    /// daemon's `clock` / `daemon_heartbeat` (a daemon's node name IS its
    /// `core_node` name, so the target pins which daemon matches), the
    /// daemon's own name-collision watch (the point is to hear foreign
    /// publishers), and an external simulator's clock. Deliberately
    /// separate from [`Self::subscribe`]: consumer
    /// dep slots only ever receive from explicitly bound producers, while
    /// infra topics have no binding to consult.
    pub async fn subscribe_target_scoped(
        messenger: &MessengerHandle,
        as_core_node: &str,
        as_instance_id: &str,
        from_target: SenderTarget,
        to_topic: &str,
        qos: QoSProfile,
    ) -> Result<Subscription> {
        Self::subscribe_target_scoped_with_link_id(
            messenger,
            as_core_node,
            as_instance_id,
            from_target,
            None,
            to_topic,
            qos,
            TopicBuffer::Backpressure,
        )
        .await
    }

    /// [`Self::subscribe_target_scoped`] for an infra topic whose publisher
    /// claims one producer-side `link_id`: the segment is a literal, while the
    /// publisher's `(core_node, instance_id)` pair stays wildcarded.
    ///
    /// A daemon publishes `clock` and `daemon_heartbeat` under the reserved
    /// default segment ([`pmi::DEFAULT_LINK_ID`]), and a clock domain hosted on
    /// the same machine publishes on the same topic and target under the
    /// domain's own `link_id`. Naming the segment is what keeps the two streams
    /// apart for a subscriber that cannot know the daemon's per-boot
    /// `instance_id`. `buffer` is as in [`Self::subscribe`].
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the segments of the wire address and the options of the call"
    )]
    pub(crate) async fn subscribe_target_scoped_with_link_id(
        messenger: &MessengerHandle,
        as_core_node: &str,
        as_instance_id: &str,
        from_target: SenderTarget,
        from_link_id: Option<&str>,
        to_topic: &str,
        qos: QoSProfile,
        buffer: TopicBuffer,
    ) -> Result<Subscription> {
        let recv = TopicWireReceiver::new(
            as_core_node,
            as_instance_id,
            None,
            None,
            Some(from_target),
            from_link_id,
            to_topic,
        )?;
        let subscription = messenger
            .subscribe_to_topic(&recv, qos, TopicRetention::LiveOnly, buffer)
            .await?;
        Ok(Subscription::new(subscription))
    }

    /// Subscribe to one topic pinned to the exact publisher that emits it:
    /// its `(core_node, instance_id)` plus the producer-side `link_id`
    /// segment, on a target the caller names.
    ///
    /// This is how a node follows one clock domain. A domain's ticks ride the
    /// ordinary `clock` topic of the machine hosting the domain, under the
    /// domain's own `link_id`, so they share that topic with the daemon's wall
    /// ticks, which ride the reserved default segment. Every subscriber names
    /// the segment it reads: a domain's here, the daemon's through
    /// [`Self::subscribe_target_scoped_with_link_id`], so each stream carries
    /// one publisher's ticks. Pinning every slot is also what makes a stale
    /// lifetime's ticks unreachable: they carry a different `link_id`.
    ///
    /// Distinct from [`Self::subscribe_target_scoped`], which leaves the
    /// publisher's identity and `link_id` wildcarded. `buffer` is as in
    /// [`Self::subscribe`].
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the segments of the wire address and the options of the call"
    )]
    pub(crate) async fn subscribe_publisher_pinned(
        messenger: &MessengerHandle,
        as_core_node: &str,
        as_instance_id: &str,
        from: &ProducerRef,
        from_target: SenderTarget,
        from_link_id: &str,
        to_topic: &str,
        qos: QoSProfile,
        buffer: TopicBuffer,
    ) -> Result<Subscription> {
        let recv = TopicWireReceiver::new(
            as_core_node,
            as_instance_id,
            Some(from.core_node.as_str()),
            Some(from.instance_id.as_str()),
            Some(from_target),
            Some(from_link_id),
            to_topic,
        )?;
        let subscription = messenger
            .subscribe_to_topic(&recv, qos, TopicRetention::LiveOnly, buffer)
            .await?;
        Ok(Subscription::new(subscription))
    }

    /// Subscribe to what the consumers of `contract` emit on `to_topic` to
    /// `device`: whichever writer sent it, with or without a turn. The device
    /// itself and each reader filter the messages by their turn. The topic is
    /// live only, because a command has no meaning after its turn. `buffer` is
    /// as in [`Self::subscribe`].
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the segments of the wire address and the options of the call"
    )]
    pub(crate) async fn subscribe_written_to(
        messenger: &MessengerHandle,
        as_core_node: &str,
        as_instance_id: &str,
        contract: SenderTarget,
        device: &ProducerRef,
        to_topic: &str,
        qos: QoSProfile,
        buffer: TopicBuffer,
    ) -> Result<Subscription> {
        let recv = TopicWireReceiver::written_to(
            as_core_node,
            as_instance_id,
            contract,
            device,
            to_topic,
        )?;
        let subscription = messenger
            .subscribe_to_topic(&recv, qos, TopicRetention::LiveOnly, buffer)
            .await?;
        Ok(Subscription::new(subscription))
    }

    /// Declares the publisher of what this node, a consumer of `contract`,
    /// emits on `as_topic_name` to `device`.
    pub(crate) async fn declare_device_publisher(
        messenger: &MessengerHandle,
        as_core_node: &str,
        as_instance_id: &str,
        contract: SenderTarget,
        as_topic_name: &str,
        device: &ProducerRef,
        qos: QoSProfile,
    ) -> Result<MessengerPublisher> {
        let sender = TopicWireSender::to_device(
            as_core_node,
            as_instance_id,
            contract,
            as_topic_name,
            device,
        )?;
        messenger
            .declare_topic_publisher(&sender, qos.into(), TopicRetention::LiveOnly)
            .await
    }

    /// Whether a subscriber of what this node, a consumer of `contract`, emits
    /// on `as_topic_name` to `device` is visible, within `timeout`.
    #[cfg(feature = "testing")]
    pub async fn wait_for_device_subscriber(
        messenger: &MessengerHandle,
        as_core_node: &str,
        as_instance_id: &str,
        contract: SenderTarget,
        as_topic_name: &str,
        device: &ProducerRef,
        timeout: std::time::Duration,
    ) -> Result<bool> {
        let sender = TopicWireSender::to_device(
            as_core_node,
            as_instance_id,
            contract,
            as_topic_name,
            device,
        )?;
        messenger
            .wait_for_matching_subscriber(&sender, timeout)
            .await
    }

    /// Waits until a subscriber for this topic is known to the publisher's
    /// session, or `timeout` elapses; returns whether a match was observed.
    ///
    /// In peer mode a freshly-connected publisher learns about existing
    /// subscribers through gossip, which is not instantaneous, so its first
    /// publish can be dropped before discovery propagates. Call
    /// this first when the very first publish must reach an already-running
    /// subscriber; it returns as soon as a match is observed (no fixed sleep).
    /// A `false` return means no subscriber appeared within `timeout`.
    pub async fn wait_for_subscriber(
        messenger: &MessengerHandle,
        as_core_node: &str,
        as_instance_id: &str,
        as_target: SenderTarget,
        as_topic_name: &str,
        timeout: std::time::Duration,
    ) -> Result<bool> {
        Self::wait_for_subscriber_with_link_id(
            messenger,
            as_core_node,
            as_instance_id,
            as_target,
            None,
            as_topic_name,
            timeout,
        )
        .await
    }

    /// [`Self::wait_for_subscriber`] for a publisher bound under a concrete
    /// producer-side `link_id`: the match is checked against the same keyexpr
    /// the publisher will emit on, `link_id` segment included.
    pub async fn wait_for_subscriber_with_link_id(
        messenger: &MessengerHandle,
        as_core_node: &str,
        as_instance_id: &str,
        as_target: SenderTarget,
        link_id: Option<&str>,
        as_topic_name: &str,
        timeout: std::time::Duration,
    ) -> Result<bool> {
        let sender = TopicWireSender::new(
            as_core_node,
            as_instance_id,
            as_target,
            link_id,
            as_topic_name,
        )?;
        messenger
            .wait_for_matching_subscriber(&sender, timeout)
            .await
    }

    /// Declares a topic publisher bound under a single producer-side `link_id`,
    /// bypassing the central `Messenger` mutex on every subsequent publish.
    /// `link_id` `None` falls back to the reserved default `_` segment.
    ///
    /// This is the only topic-publish path: declare a publisher once, then
    /// call [`TopicPublisher::publish`] per message. The publisher always tags
    /// its publishes as primary on the wire.
    ///
    /// `retention` is the topic's declared policy. With
    /// [`TopicRetention::Latest`] the node's session keeps the topic's newest
    /// messages until the node stops, for subscribers that join later, and
    /// every declaration of the topic states the same retention and QoS.
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the segments of the wire address and the options of the call"
    )]
    pub async fn declare_publisher(
        messenger: &MessengerHandle,
        as_core_node: &str,
        as_instance_id: &str,
        as_target: SenderTarget,
        link_id: Option<&str>,
        as_topic_name: &str,
        qos: QoSProfile,
        retention: TopicRetention,
    ) -> Result<TopicPublisher> {
        let sender = TopicWireSender::new(
            as_core_node,
            as_instance_id,
            as_target,
            link_id,
            as_topic_name,
        )?;
        let inner = messenger
            .declare_topic_publisher(&sender, qos.into(), retention)
            .await?;
        Ok(TopicPublisher::new(Arc::new(inner)))
    }

    /// Declares the publisher of one topic of the contract `contract`, which
    /// the instance publishes at `endpoint`. The publisher ends with
    /// `lifetime`.
    #[expect(
        clippy::too_many_arguments,
        reason = "the arguments are the segments of the wire address and the options of the call"
    )]
    pub(crate) async fn declare_endpoint_publisher(
        messenger: &MessengerHandle,
        producer: &ProducerRef,
        contract: SenderTarget,
        endpoint: &EndpointRef,
        as_topic_name: &str,
        qos: QoSProfile,
        retention: TopicRetention,
        lifetime: Option<&Lifetime>,
    ) -> Result<TopicPublisher> {
        let sender = TopicWireSender::new(
            &producer.core_node,
            &producer.instance_id,
            contract,
            Some(&endpoint.to_wire_segment()),
            as_topic_name,
        )?;
        let publisher = messenger
            .declare_topic_publisher(&sender, qos.into(), retention)
            .await?;
        let Some(lifetime) = lifetime else {
            return Ok(TopicPublisher::new(Arc::new(publisher)));
        };
        Ok(TopicPublisher {
            route: PublisherRoute::Limited(lifetime.own(messenger, sender, publisher)),
        })
    }
}

/// Lock-free per-topic publisher returned by
/// [`TopicMessenger::declare_publisher`]. Wraps a [`pmi::MessengerPublisher`]
/// so `publish` skips the central `Arc<Mutex<Messenger>>` lock, and callers in
/// a publish loop do not contend with all other messenger operations.
///
/// Cloneable so action handlers (e.g. feedback streams) can hand the same
/// publisher to multiple background tasks; clones share the same underlying
/// adapter handle (`Arc<honez::Session>` or mock `Arc<Mutex<HashMap>>`).
#[derive(Debug, Clone)]
pub struct TopicPublisher {
    route: PublisherRoute,
}

#[derive(Debug, Clone)]
enum PublisherRoute {
    /// One wire publisher, whose key is fixed when it is declared.
    Fixed(Arc<MessengerPublisher>),
    /// The same for a topic of an endpoint that can be withdrawn.
    Limited(LimitedPublisher),
}

impl TopicPublisher {
    pub(crate) fn new(inner: Arc<MessengerPublisher>) -> Self {
        Self {
            route: PublisherRoute::Fixed(inner),
        }
    }

    pub async fn publish(&self, payload: Payload) -> Result<()> {
        match &self.route {
            PublisherRoute::Fixed(inner) => inner
                .publish(payload.into_inner())
                .await
                .map_err(Error::PeppyMessagingInterface),
            PublisherRoute::Limited(publisher) => publisher.publish(payload).await,
        }
    }
}
