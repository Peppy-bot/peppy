use crate::Result;
use crate::services::federation::SliceOwnership;
use crate::services::node::ObservationCoordinator;
use crate::services::node::gate::StackBusy;
use crate::services::node::topic_watch::consumed_owner;
use crate::services::response::failure;
use config::failure_kind::PeppyFailureKind;
use config::node::{InterfaceKind as ConfigKind, NodeConfig};
use config::runtime::{ObservedPeer, ProducerRef};
use core_node_api::encoding::{
    InterfaceKind, ObservationTargets, PairingTopic, StackLink, StackLinksRequest,
    StackLinksResponse, TopicOwnerKind,
};
use core_node_api::{InstanceState, ServiceId, names};
use node_stack::{NodeStack, Pairing, TrackedNodeInstance, pairing_slot_view};
use peppylib::messaging::{SenderTarget, ServiceAnswer, ServiceRequestContext};
use peppylib::{MessengerHandle, ServiceMessenger};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::task::JoinHandle;
use tracing::debug;

pub(crate) async fn listen_for_stack_links(
    messenger: &MessengerHandle,
    core_node_name: &str,
    instance_id: &str,
    node_name: &str,
    node_stack: Arc<NodeStack>,
    observation: Arc<ObservationCoordinator>,
    ownership: Arc<SliceOwnership>,
) -> Result<JoinHandle<Result<()>>> {
    let mut endpoint = ServiceMessenger::listen(
        messenger,
        core_node_name,
        instance_id,
        SenderTarget::node(node_name, names::CORE_NODE_TAG)?,
        ServiceId::StackLinks.name(),
    )
    .await?;
    let core_node = core_node_name.to_owned();
    let instance_id = instance_id.to_owned();
    Ok(tokio::spawn(async move {
        endpoint
            .handle_requests(|context| {
                std::future::ready(answer(
                    &core_node,
                    &instance_id,
                    &node_stack,
                    &observation,
                    &ownership,
                    &context,
                ))
            })
            .await
            .map_err(Into::into)
    }))
}

fn answer(
    core_node: &str,
    instance_id: &str,
    node_stack: &NodeStack,
    observation: &ObservationCoordinator,
    ownership: &SliceOwnership,
    context: &ServiceRequestContext,
) -> ServiceAnswer {
    StackLinksRequest::decode(context.message().payload_bytes().as_ref())
        .map_err(|e| failure(PeppyFailureKind::Rejected, e))?;
    debug!(
        "Received `stack_links` request from {}",
        context.message().instance_id()
    );
    let links = ownership
        .stack
        .read_unchanged(|| stack_links(core_node, node_stack, observation))
        .map_err(StackBusy::failure)?;
    StackLinksResponse {
        core_node: core_node.to_owned(),
        instance_id: instance_id.to_owned(),
        links,
    }
    .encode()
    .map_err(|e| failure(PeppyFailureKind::AttemptFailed, e))
}

fn stack_links(
    core_node: &str,
    node_stack: &NodeStack,
    observation: &ObservationCoordinator,
) -> Vec<StackLink> {
    let pairs = node_stack.live_pairs();
    let observations = observation.snapshot();
    let empty = BTreeMap::new();
    let mut links = Vec::new();
    for handle in node_stack.snapshot() {
        let entity = handle.read();
        for instance in entity.instances() {
            let slots = observations
                .get(instance.instance_id().as_str())
                .unwrap_or(&empty);
            links.extend(instance_links(
                core_node,
                entity.config(),
                instance,
                &pairs,
                slots,
            ));
        }
    }
    links
}

fn instance_links(
    core_node: &str,
    config: &NodeConfig,
    instance: &TrackedNodeInstance,
    pairs: &[Pairing],
    observations: &BTreeMap<String, ObservationTargets>,
) -> Vec<StackLink> {
    let mut links = Vec::new();
    let manifest = &config.manifest;
    let Some(deps) = &manifest.depends_on else {
        return links;
    };
    if instance.state() != InstanceState::Running {
        return links;
    }
    let consumer = ProducerRef::new(core_node, instance.instance_id().as_str());
    let slots = pairing_slot_view(core_node, &consumer.instance_id, &deps.pairings, pairs);
    for (section, kind) in [
        (ConfigKind::Topic, InterfaceKind::Topic),
        (ConfigKind::Service, InterfaceKind::Service),
        (ConfigKind::Action, InterfaceKind::Action),
    ] {
        for (link_id, name, _) in config.interfaces.consumed(section) {
            let Some((owner_kind, owner_name, owner_tag)) = consumed_owner(manifest, link_id)
            else {
                continue;
            };
            let mut connect = |producer: &ProducerRef, pairing| {
                let (source, target) = match kind {
                    InterfaceKind::Topic => (producer, &consumer),
                    InterfaceKind::Service | InterfaceKind::Action => (&consumer, producer),
                };
                links.push(StackLink {
                    source: source.clone(),
                    target: target.clone(),
                    kind,
                    owner_kind,
                    owner_name: owner_name.to_owned(),
                    owner_tag: owner_tag.to_owned(),
                    name: name.trim().to_owned(),
                    link_id: link_id.to_owned(),
                    pairing,
                });
            };
            if owner_kind != TopicOwnerKind::Pairing {
                let Some(bound) = instance.slot_bindings().get(link_id) else {
                    continue;
                };
                for producer in bound.producers() {
                    connect(producer, None);
                }
                continue;
            }
            if let Some(slot) = slots.get(link_id) {
                for peer in &slot.peers {
                    connect(
                        &peer.peer,
                        Some(PairingTopic {
                            source_link_id: peer.peer_link_id.clone(),
                            peer: Some(ObservedPeer {
                                peer: consumer.clone(),
                                peer_link_id: link_id.to_owned(),
                            }),
                        }),
                    );
                }
            } else if let Some(targets) = observations.get(link_id) {
                for target in targets {
                    connect(
                        &target.source,
                        Some(PairingTopic {
                            source_link_id: target.source_link_id.clone(),
                            peer: target.peer.clone(),
                        }),
                    );
                }
            }
        }
    }
    links.extend(command_links(config, instance, &consumer));
    links
}

/// The links of the topics that `writer` emits to the devices of its writer
/// slots.
fn command_links(
    config: &NodeConfig,
    instance: &TrackedNodeInstance,
    writer: &ProducerRef,
) -> Vec<StackLink> {
    let contracts = config
        .manifest
        .depends_on
        .iter()
        .flat_map(|depends_on| &depends_on.contracts);
    contracts
        .flat_map(|slot| {
            let topics = config
                .interfaces
                .emitted_topics()
                .iter()
                .filter(|topic| topic.link_id() == Some(slot.link_id.as_str()));
            let devices = instance
                .slot_bindings()
                .get(&slot.link_id)
                .map_or_default(|bound| bound.producers().collect::<Vec<_>>());
            topics.flat_map(move |topic| {
                devices.clone().into_iter().map(move |device| StackLink {
                    source: writer.clone(),
                    target: device.clone(),
                    kind: InterfaceKind::Topic,
                    owner_kind: TopicOwnerKind::Contract,
                    owner_name: slot.name.as_str().to_owned(),
                    owner_tag: slot.tag.clone(),
                    name: topic.name().to_owned(),
                    link_id: slot.link_id.clone(),
                    pairing: None,
                })
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;
