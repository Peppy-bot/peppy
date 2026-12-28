//! The `stack_links` read. Each daemon reports the bindings of its running
//! consumers, including sources on other daemons and silent publishers.

use capnp::message::Builder;
use config::runtime::{ObservedPeer, ProducerRef};

use crate::encoding::node::{
    read_instance_address, read_observed_peer, write_instance_address, write_observed_peer,
};
use crate::encoding::{
    InterfaceKind, TopicOwnerKind, Wire, capnp_list_len, decode_message, encode_message,
    required_text,
};
use crate::node_capnp::{stack_link, stack_links_request, stack_links_response};
use crate::{Error, Payload, Result};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StackLinksRequest;

impl StackLinksRequest {
    pub fn new() -> Self {
        Self
    }

    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        builder.init_root::<stack_links_request::Builder<'_>>();
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        decode_message(data)?.get_root::<stack_links_request::Reader<'_>>()?;
        Ok(Self)
    }
}

impl Wire for StackLinksRequest {
    type Root = stack_links_request::Owned;
}

/// Query each expected participant once. Check the response's `core_node`
/// and daemon `instance_id` against its presence identity. Combine the
/// replies only for the same membership. A missing, failed or mismatched
/// reply leaves the graph incomplete. Retry a `busy` reply once the stack
/// change ends. If membership changes, read the new set of participants.
/// An empty graph requires a successful empty reply from every participant.
/// If no participant answers successfully, the graph is unavailable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackLinksResponse {
    pub core_node: String,
    pub instance_id: String,
    pub links: Vec<StackLink>,
}

/// A topic runs from publisher to subscriber. A service or action runs
/// from caller to server. The consumer owns `link_id` in all three cases,
/// also when it emits the topic: the writer of a device has the device as its
/// target. A node that reads the commands of a device has the device as its
/// source, whichever writer publishes them.
///
/// For a topic, match `source` and the owner kind, name, tag and topic
/// name to the publisher in [`StackTopicsResponse`](crate::encoding::StackTopicsResponse).
/// For a pairing, parse the publisher's `keyexpr` with `pmi::TopicPublishKey::parse`.
/// Match the key's `link_id` to [`PairingTopic::source_link_id`].
/// If [`PairingTopic::peer`] is `None`, include every recipient of that slot.
/// Otherwise, match the key's `to_peer` to the selected recipient by core
/// node, instance ID and slot.
///
/// At `target`, read `rate_hz` from each subscription source with that
/// `keyexpr`. A missing rate is distinct from a measured zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackLink {
    pub source: ProducerRef,
    pub target: ProducerRef,
    pub kind: InterfaceKind,
    pub owner_kind: TopicOwnerKind,
    pub owner_name: String,
    pub owner_tag: String,
    pub name: String,
    pub link_id: String,
    pub pairing: Option<PairingTopic>,
}

/// A participant receives publications addressed to its own slot. An
/// observer follows one such peer or every peer of the source slot (`None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingTopic {
    pub source_link_id: String,
    pub peer: Option<ObservedPeer>,
}

impl StackLink {
    fn write(&self, mut link: stack_link::Builder<'_>) {
        write_instance_address(link.reborrow().init_source(), &self.source);
        write_instance_address(link.reborrow().init_target(), &self.target);
        link.set_kind(match self.kind {
            InterfaceKind::Topic => stack_link::Kind::Topic,
            InterfaceKind::Service => stack_link::Kind::Service,
            InterfaceKind::Action => stack_link::Kind::Action,
        });
        link.set_owner_kind(match self.owner_kind {
            TopicOwnerKind::Node => stack_link::OwnerKind::Node,
            TopicOwnerKind::Contract => stack_link::OwnerKind::Contract,
            TopicOwnerKind::Pairing => stack_link::OwnerKind::Pairing,
        });
        link.set_owner_name(&self.owner_name);
        link.set_owner_tag(&self.owner_tag);
        link.set_name(&self.name);
        link.set_link_id(&self.link_id);
        if let Some(pairing) = &self.pairing {
            let mut wire = link.init_pairing();
            wire.set_source_link_id(&pairing.source_link_id);
            if let Some(peer) = &pairing.peer {
                write_observed_peer(wire.init_peer(), peer);
            }
        }
    }

    fn read(link: stack_link::Reader<'_>) -> Result<Self> {
        let kind = match link.get_kind()? {
            stack_link::Kind::Topic => InterfaceKind::Topic,
            stack_link::Kind::Service => InterfaceKind::Service,
            stack_link::Kind::Action => InterfaceKind::Action,
        };
        let owner_kind = match link.get_owner_kind()? {
            stack_link::OwnerKind::Node => TopicOwnerKind::Node,
            stack_link::OwnerKind::Contract => TopicOwnerKind::Contract,
            stack_link::OwnerKind::Pairing => TopicOwnerKind::Pairing,
        };
        let pairing = match (owner_kind, kind, link.has_pairing()) {
            (TopicOwnerKind::Pairing, InterfaceKind::Topic, true) => {
                let wire = link.get_pairing()?;
                Some(PairingTopic {
                    source_link_id: required_text(
                        wire.get_source_link_id()?.to_str()?,
                        "sourceLinkId",
                    )?,
                    peer: wire
                        .has_peer()
                        .then(|| read_observed_peer(wire.get_peer()?, "StackLink"))
                        .transpose()?,
                })
            }
            (TopicOwnerKind::Pairing, _, _) | (_, _, true) => {
                return Err(Error::Decoding(
                    "only pairing topics must carry a source slot".into(),
                ));
            }
            _ => None,
        };
        Ok(Self {
            source: read_instance_address(link.get_source()?, "StackLink source")?,
            target: read_instance_address(link.get_target()?, "StackLink target")?,
            kind,
            owner_kind,
            owner_name: required_text(link.get_owner_name()?.to_str()?, "ownerName")?,
            owner_tag: required_text(link.get_owner_tag()?.to_str()?, "ownerTag")?,
            name: required_text(link.get_name()?.to_str()?, "name")?,
            link_id: required_text(link.get_link_id()?.to_str()?, "linkId")?,
            pairing,
        })
    }
}

impl StackLinksResponse {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        let mut response = builder.init_root::<stack_links_response::Builder<'_>>();
        response.set_core_node(&self.core_node);
        response.set_instance_id(&self.instance_id);
        let mut links = response.init_links(capnp_list_len(
            self.links.len(),
            "StackLinksResponse.links",
        )?);
        for (index, link) in (0_u32..).zip(&self.links) {
            link.write(links.reborrow().get(index));
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let response = reader.get_root::<stack_links_response::Reader<'_>>()?;
        if !response.has_links() {
            return Err(Error::Decoding(
                "StackLinksResponse is missing links".into(),
            ));
        }
        Ok(Self {
            core_node: required_text(response.get_core_node()?.to_str()?, "coreNode")?,
            instance_id: required_text(response.get_instance_id()?.to_str()?, "instanceId")?,
            links: response
                .get_links()?
                .iter()
                .map(StackLink::read)
                .collect::<Result<_>>()?,
        })
    }
}

impl Wire for StackLinksResponse {
    type Root = stack_links_response::Owned;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_list_is_distinct_from_an_empty_graph() {
        let empty = StackLinksResponse {
            core_node: "alpha".into(),
            instance_id: "daemon".into(),
            links: Vec::new(),
        };
        assert_eq!(
            StackLinksResponse::decode(&empty.encode().unwrap()).unwrap(),
            empty
        );
        let mut builder = Builder::new_default();
        let mut response = builder.init_root::<stack_links_response::Builder<'_>>();
        response.set_core_node(&empty.core_node);
        response.set_instance_id(&empty.instance_id);
        StackLinksResponse::decode(&encode_message(&builder).unwrap()).unwrap_err();
    }

    #[test]
    fn links_preserve_the_call_direction_and_pairing_recipient() {
        let source = ProducerRef::new("alpha", "arm");
        let target = ProducerRef::new("bravo", "arm");
        let link = StackLink {
            source,
            target,
            kind: InterfaceKind::Topic,
            owner_kind: TopicOwnerKind::Pairing,
            owner_name: "joint_link".into(),
            owner_tag: "v1".into(),
            name: "command".into(),
            link_id: "watch".into(),
            pairing: Some(PairingTopic {
                source_link_id: "leader".into(),
                peer: Some(ObservedPeer {
                    peer: ProducerRef::new("bravo", "motor"),
                    peer_link_id: "control".into(),
                }),
            }),
        };
        let call = |kind| StackLink {
            source: link.target.clone(),
            target: link.source.clone(),
            kind,
            owner_kind: TopicOwnerKind::Contract,
            owner_name: "motion".into(),
            owner_tag: "v2".into(),
            name: "move_arm".into(),
            link_id: "arm".into(),
            pairing: None,
        };
        let mut response = StackLinksResponse {
            core_node: "bravo".into(),
            instance_id: "daemon".into(),
            links: vec![
                call(InterfaceKind::Service),
                call(InterfaceKind::Action),
                link,
            ],
        };
        assert_eq!(
            StackLinksResponse::decode(&response.encode().unwrap()).unwrap(),
            response
        );
        response.links.last_mut().unwrap().pairing = None;
        StackLinksResponse::decode(&response.encode().unwrap()).unwrap_err();
    }
}
