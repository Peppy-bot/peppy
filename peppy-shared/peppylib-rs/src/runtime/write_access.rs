//! The consumer-emitted topics of a contract, for the code of a node.
//!
//! - A device, which implements the contract, reads the commands of its writer
//!   with a [`CommandSubscription`].
//! - A writer publishes them with a [`GrantedPublisher`] or a
//!   [`LinkedPublisher`], after its slot's `write_access`.
//! - A reader sees the commands that each device takes with a
//!   [`WrittenSubscription`].

use super::binding::BoundFollow;
use super::recipients::RecipientPublishers;
use super::slot_stream::{FollowedSlot, SlotStream, StreamWiring, start_slot_stream};
use super::{CancellationToken, NodeRunner, watch_bound_set};
use crate::error::{Error, Result};
use crate::messaging::{
    BoundSetState, Lifetime, MessengerHandle, ProducerRef, SenderTarget, Subscription, TopicBuffer,
    TopicMessenger,
};
use crate::types::{Message, Payload};
use crate::write_access::{
    DeviceEndpoint, EndpointWriter, Turn, WriteFollow, WriteGate, WriteGrant, WriteHub, endpoint_of,
};
use config::node::QoSProfile;
use config::write_access::{ContractEndpoint, ContractKey, TurnId};
use pmi::MessengerPublisher;
use std::sync::Arc;
use tokio::sync::watch;

/// The commands that this node, a device, takes on one topic.
#[derive(Debug)]
pub struct CommandSubscription {
    subscription: Subscription,
    gate: WriteGate,
    lifetime: Option<Lifetime>,
    shutdown: CancellationToken,
}

impl CommandSubscription {
    /// Subscribes to the commands that `endpoint`, implemented by the instance
    /// `device` in this process, takes on `topic`.
    pub(crate) async fn declare(
        messenger: &MessengerHandle,
        device: &ProducerRef,
        endpoint: &DeviceEndpoint,
        topic: &str,
        qos: QoSProfile,
        buffer: TopicBuffer,
        shutdown: &CancellationToken,
    ) -> Result<Self> {
        let contract = endpoint.contract();
        let subscription = TopicMessenger::subscribe_written_to(
            messenger,
            &device.core_node,
            &device.instance_id,
            SenderTarget::contract(&contract.name, &contract.tag)?,
            &device.clone().at(endpoint.name().clone()),
            topic,
            qos,
            buffer,
        )
        .await?;
        Ok(Self {
            subscription,
            gate: endpoint.gate().clone(),
            lifetime: endpoint.lifetime().cloned(),
            shutdown: shutdown.clone(),
        })
    }

    /// The next command of the writer that has the turn, with that turn. A
    /// command of any other writer never surfaces. Keep the turn with the
    /// command and check it again when the command is applied: the turn can end
    /// in between. `None` once the endpoint is withdrawn or the node is shutting
    /// down.
    pub async fn on_next_message(&mut self) -> Option<(Turn, Message)> {
        loop {
            if self.lifetime.as_ref().is_some_and(Lifetime::has_ended) {
                return None;
            }
            let message = tokio::select! {
                biased;
                message = self.subscription.on_next_message() => message?,
                () = ended(self.lifetime.as_ref()) => return None,
                () = self.shutdown.cancelled() => return None,
            };
            if let Some(turn) = self.gate.take(message.turn()) {
                return Some((turn, message));
            }
        }
    }
}

async fn ended(lifetime: Option<&Lifetime>) {
    match lifetime {
        Some(lifetime) => lifetime.ended().await,
        None => std::future::pending().await,
    }
}

/// Subscribes to one consumer-emitted topic of the contract that this node
/// implements at `endpoint`.
pub async fn subscribe_commands(
    node_runner: &NodeRunner,
    endpoint: &DeviceEndpoint,
    topic: &str,
    qos: QoSProfile,
) -> Result<CommandSubscription> {
    CommandSubscription::declare(
        node_runner.messenger(),
        &node_runner.producer(),
        endpoint,
        topic,
        qos,
        TopicBuffer::Backpressure,
        node_runner.cancellation_token(),
    )
    .await
}

/// One consumer-emitted topic of a contract slot, to each device that the slot
/// is bound to.
#[derive(Debug)]
struct DevicePublishers {
    messenger: MessengerHandle,
    as_core_node: String,
    as_instance_id: String,
    link_id: String,
    contract: SenderTarget,
    topic: String,
    qos: QoSProfile,
    bound: watch::Receiver<BoundSetState>,
    declared: RecipientPublishers<ProducerRef, Arc<MessengerPublisher>>,
}

impl DevicePublishers {
    fn new(node_runner: &NodeRunner, link_id: &str, topic: &str, qos: QoSProfile) -> Result<Self> {
        let processor = node_runner.processor();
        let contract = processor.contract_at(link_id)?;
        Ok(Self {
            messenger: node_runner.messenger().clone(),
            as_core_node: processor.bound_core_node().to_owned(),
            as_instance_id: processor.bound_instance_id().to_owned(),
            link_id: link_id.to_owned(),
            contract: SenderTarget::contract(&contract.name, &contract.tag)?,
            topic: topic.to_owned(),
            qos,
            bound: watch_bound_set(node_runner, link_id)?,
            declared: RecipientPublishers::default(),
        })
    }

    async fn publish(&self, device: &ProducerRef, turn: TurnId, payload: Payload) -> Result<()> {
        let publisher = self
            .declared
            .publisher_for(
                |declared| {
                    let bound = self.bound.borrow();
                    declared.retain(|(known, _)| bound.producers.contains(known));
                    bound.producers.contains(device).then(|| device.clone())
                },
                async |device| {
                    TopicMessenger::declare_device_publisher(
                        &self.messenger,
                        &self.as_core_node,
                        &self.as_instance_id,
                        self.contract.clone(),
                        &self.topic,
                        &device,
                        self.qos.clone(),
                    )
                    .await
                    .map(Arc::new)
                },
            )
            .await?
            .ok_or_else(|| Error::TargetNotBound {
                link_id: self.link_id.clone(),
                core_node: device.core_node.clone(),
                target: device.link_target(),
            })?;
        publisher
            .publish_in_turn(payload.into_inner(), Some(turn))
            .await
            .map_err(Error::PeppyMessagingInterface)
    }
}

/// Publishes one topic of an `on_demand` writer slot. Each message goes to the
/// device of the grant it is published with.
#[derive(Debug)]
pub struct GrantedPublisher {
    devices: DevicePublishers,
}

impl GrantedPublisher {
    /// Publishes `payload` to the device of `grant`. A grant that ended is
    /// refused with [`Error::NoWriteAccess`].
    pub async fn publish(&self, grant: &WriteGrant, payload: Payload) -> Result<()> {
        if grant.link_id() != self.devices.link_id || !grant.is_active() {
            return Err(no_write_access(grant.endpoint()));
        }
        self.devices
            .publish(grant.device(), grant.turn(), payload)
            .await
    }
}

/// Declares the publisher of one topic of the `on_demand` writer slot at
/// `link_id`.
pub fn declare_granted_publisher(
    node_runner: &NodeRunner,
    link_id: &str,
    topic: &str,
    qos: QoSProfile,
) -> Result<GrantedPublisher> {
    Ok(GrantedPublisher {
        devices: DevicePublishers::new(node_runner, link_id, topic, qos)?,
    })
}

/// Publishes one topic of a `while_linked` writer slot.
#[derive(Debug)]
pub struct LinkedPublisher {
    devices: DevicePublishers,
    contract: ContractKey,
    hub: WriteHub,
    writers: tokio::sync::Mutex<Vec<EndpointWriter>>,
}

impl LinkedPublisher {
    /// Publishes `payload` to `device`, one of the devices of the slot. Refused
    /// with [`Error::NoWriteAccess`] while the link to it has no turn: before
    /// the daemon made it, while the device does not run, and after an operator
    /// freed the device. The first publish to a device waits for the answer of
    /// its daemon.
    pub async fn publish(&self, device: &ProducerRef, payload: Payload) -> Result<()> {
        let writer = self.writer_to(device).await?;
        writer.wait_asked().await;
        let turn = writer
            .linked_turn()
            .ok_or_else(|| no_write_access(writer.endpoint()))?;
        self.devices.publish(device, turn, payload).await
    }

    async fn writer_to(&self, device: &ProducerRef) -> Result<EndpointWriter> {
        let mut writers = self.writers.lock().await;
        if let Some(writer) = writers
            .iter()
            .find(|writer| writer.endpoint().device() == device)
        {
            return Ok(writer.clone());
        }
        {
            let bound = self.devices.bound.borrow();
            writers.retain(|writer| bound.producers.contains(writer.endpoint().device()));
        }
        let endpoint = endpoint_of(device, &self.contract)?;
        let writer = self.hub.writer(&self.devices.link_id, &endpoint).await?;
        writers.push(writer.clone());
        Ok(writer)
    }
}

/// Declares the publisher of one topic of the `while_linked` writer slot at
/// `link_id`.
pub fn declare_linked_publisher(
    node_runner: &NodeRunner,
    link_id: &str,
    topic: &str,
    qos: QoSProfile,
) -> Result<LinkedPublisher> {
    Ok(LinkedPublisher {
        devices: DevicePublishers::new(node_runner, link_id, topic, qos)?,
        contract: node_runner.processor().contract_at(link_id)?.clone(),
        hub: node_runner.write_hub().clone(),
        writers: tokio::sync::Mutex::default(),
    })
}

fn no_write_access(endpoint: &ContractEndpoint) -> Error {
    Error::NoWriteAccess {
        endpoint: endpoint.to_string(),
    }
}

/// The slot kind of a [`WrittenSubscription`]: one pin per bound device, whose
/// subscription matches what any writer sends to it.
struct WrittenFollow;

impl FollowedSlot for WrittenFollow {
    type State = BoundSetState;
    type Pin = ProducerRef;
    /// The target of the contract.
    type Wire = SenderTarget;

    fn desired(state: &BoundSetState) -> Vec<ProducerRef> {
        BoundFollow::desired(state)
    }

    fn is_followed(state: &BoundSetState, pin: &ProducerRef) -> bool {
        BoundFollow::is_followed(state, pin)
    }

    fn producer(pin: &ProducerRef) -> &ProducerRef {
        pin
    }

    async fn subscribe(wiring: &StreamWiring<Self>, pin: &ProducerRef) -> Result<Subscription> {
        TopicMessenger::subscribe_written_to(
            &wiring.messenger,
            &wiring.as_core_node,
            &wiring.as_instance_id,
            wiring.wire.clone(),
            pin,
            &wiring.topic,
            wiring.qos.clone(),
            TopicBuffer::Backpressure,
        )
        .await
    }

    /// The writer sent the message, so its sender says nothing about the pin.
    /// The turn of the message does.
    fn published_by(_pin: &ProducerRef, _message: &Message) -> bool {
        true
    }
}

/// The commands that the devices of a contract slot take on one topic, for a
/// node that reads them.
#[derive(Debug)]
pub struct WrittenSubscription {
    stream: SlotStream<WrittenFollow>,
    contract: ContractKey,
    hub: WriteHub,
    follows: Vec<WriteFollow>,
    /// The message whose turn is being asked about. It stays here when the
    /// caller drops the call that waits for the answer.
    waiting: Option<(Arc<ProducerRef>, Message)>,
    shutdown: CancellationToken,
}

impl WrittenSubscription {
    /// The next command that a device of the slot takes, with that device. A
    /// command without the turn of its device never surfaces. `None` once the
    /// node is shutting down.
    pub async fn on_next_message(&mut self) -> Option<(ProducerRef, Message)> {
        let shutdown = self.shutdown.clone();
        tokio::select! {
            biased;
            next = self.next_taken() => next,
            () = shutdown.cancelled() => None,
        }
    }

    async fn next_taken(&mut self) -> Option<(ProducerRef, Message)> {
        loop {
            if self.waiting.is_none() {
                self.waiting = Some(self.stream.next().await?);
            }
            let (device, turn) = self
                .waiting
                .as_ref()
                .map(|(device, message)| (Arc::clone(device), message.turn()))?;
            let taken = match turn {
                Some(turn) => self.takes(&device, turn).await,
                None => false,
            };
            let (_, message) = self.waiting.take()?;
            if taken {
                return Some(((*device).clone(), message));
            }
        }
    }

    async fn follow(&self, device: &ProducerRef) -> Result<WriteFollow> {
        let endpoint = endpoint_of(device, &self.contract)?;
        self.hub.follow(&endpoint).await
    }

    async fn takes(&mut self, device: &ProducerRef, turn: TurnId) -> bool {
        let known = self
            .follows
            .iter()
            .position(|follow| follow.endpoint().device() == device);
        let at = if let Some(at) = known {
            at
        } else {
            match self.follow(device).await {
                Ok(follow) => self.follows.push(follow),
                Err(error) => {
                    tracing::warn!("dropped a command to {}: {error}", device.link_target());
                    return false;
                }
            }
            self.follows.len() - 1
        };
        self.follows[at].takes(turn).await
    }
}

/// Subscribes to what the devices of the contract slot at `link_id` take on one
/// consumer-emitted topic.
pub async fn subscribe_written(
    node_runner: &NodeRunner,
    link_id: &str,
    topic: &str,
    qos: QoSProfile,
) -> Result<WrittenSubscription> {
    let processor = node_runner.processor();
    let contract = processor.contract_at(link_id)?.clone();
    let wiring = StreamWiring {
        messenger: node_runner.messenger().clone(),
        as_core_node: processor.bound_core_node().to_owned(),
        as_instance_id: processor.bound_instance_id().to_owned(),
        wire: SenderTarget::contract(&contract.name, &contract.tag)?,
        topic: topic.to_owned(),
        qos,
    };
    Ok(WrittenSubscription {
        stream: start_slot_stream::<WrittenFollow>(wiring, watch_bound_set(node_runner, link_id)?)
            .await?,
        contract,
        hub: node_runner.write_hub().clone(),
        follows: Vec::new(),
        waiting: None,
        shutdown: node_runner.cancellation_token().clone(),
    })
}
