//! Cap'n Proto codec for the framework `binding_update` service
//! (producer-binding delivery). See `schemas/binding_update.capnp` for the wire
//! contract.

use crate::binding_update_capnp;
use crate::error::{Error, Result};
use crate::types::Payload;
use config::runtime::{BoundMember, BoundProducers, CopyTag, EndpointRef};
use core_node_api::encoding::capnp_list_len;

/// Absolute producer-binding state pushed by the daemon: the consumer slot's
/// complete ordered member set. Field-for-field mirror of the capnp
/// `BindingUpdateRequest`, with each wire `BoundMember` decoding into the
/// [`BoundMember`] the slot's watch channel holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingUpdateRequest {
    pub link_id: String,
    pub sequence: u64,
    pub producers: BoundProducers,
}

impl BindingUpdateRequest {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = ::capnp::message::Builder::new_default();
        {
            let mut root =
                builder.init_root::<binding_update_capnp::binding_update_request::Builder<'_>>();
            root.set_link_id(&self.link_id);
            root.set_sequence(self.sequence);
            let members = self.producers.as_slice();
            let member_count = capnp_list_len(members.len(), "producers")?;
            let mut wire = root.init_producers(member_count);
            for (idx, member) in (0_u32..).zip(members.iter()) {
                let mut entry = wire.reborrow().get(idx);
                entry.set_core_node(&member.producer.core_node);
                entry.set_instance_id(&member.producer.instance_id);
                entry.set_endpoint(EndpointRef::to_wire(member.producer.endpoint.as_ref()));
                let (copy, instance_id_in_copy) = CopyTag::to_wire(member.copy.as_ref());
                entry.set_copy(copy);
                entry.set_instance_id_in_copy(instance_id_in_copy);
            }
        }
        super::encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = super::decode_message(data)?;
        let root = reader
            .get_root::<binding_update_capnp::binding_update_request::Reader<'_>>()
            .map_err(|e| Error::Deserialization(e.to_string()))?;
        let link_id = super::read_text(root.get_link_id(), "binding_update", "linkId")?;
        let wire = root
            .get_producers()
            .map_err(|e| Error::Deserialization(e.to_string()))?;
        let members = wire
            .iter()
            .map(|entry| {
                let producer = super::read_producer(
                    entry.get_core_node(),
                    entry.get_instance_id(),
                    "binding_update",
                    ("coreNode", "instanceId"),
                )?;
                let endpoint =
                    super::read_text(entry.get_endpoint(), "binding_update", "endpoint")?;
                let producer = producer.with_endpoint(
                    EndpointRef::from_wire(&endpoint)
                        .map_err(|e| super::field_error("binding_update", "endpoint", e))?,
                );
                let copy = super::read_text(entry.get_copy(), "binding_update", "copy")?;
                let instance_id_in_copy = super::read_text(
                    entry.get_instance_id_in_copy(),
                    "binding_update",
                    "instanceIdInCopy",
                )?;
                let copy = CopyTag::from_wire(&copy, &instance_id_in_copy).map_err(|error| {
                    Error::Deserialization(format!(
                        "binding_update for slot `{link_id}`: member `{producer}`: {error}"
                    ))
                })?;
                Ok(BoundMember { producer, copy })
            })
            .collect::<Result<Vec<_>>>()?;
        // A slot binds each producer once, so a repeated one refuses the
        // delivery whole, the rule the boot config's parse holds too.
        let producers = BoundProducers::try_from(members).map_err(|error| {
            Error::Deserialization(format!("binding_update for slot `{link_id}`: {error}"))
        })?;
        Ok(Self {
            link_id,
            sequence: root.get_sequence(),
            producers,
        })
    }
}

/// Node-side reply to a delivery that the node did not refuse.
/// `stale_sequence = true` means the request's sequence was strictly older
/// than the slot's current one (a delayed retry): the daemon treats that as
/// already superseded, not as a failure to revert. A refused delivery is an
/// error reply with the failure kind `rejected`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingUpdateResponse {
    pub stale_sequence: bool,
}

impl BindingUpdateResponse {
    /// The slot holds the delivered state from now on.
    pub fn taken() -> Self {
        Self {
            stale_sequence: false,
        }
    }

    /// The slot already holds a later delivery and kept it.
    pub fn stale() -> Self {
        Self {
            stale_sequence: true,
        }
    }

    pub fn encode(&self) -> Result<Payload> {
        let mut builder = ::capnp::message::Builder::new_default();
        {
            let mut root =
                builder.init_root::<binding_update_capnp::binding_update_response::Builder<'_>>();
            root.set_stale_sequence(self.stale_sequence);
        }
        super::encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = super::decode_message(data)?;
        let root = reader
            .get_root::<binding_update_capnp::binding_update_response::Reader<'_>>()
            .map_err(|e| Error::Deserialization(e.to_string()))?;
        Ok(Self {
            stale_sequence: root.get_stale_sequence(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::runtime::{Name, ProducerRef};

    /// A member of `copy`, named inside it as a launch names it: the copy
    /// and the id its fragment wrote.
    fn member(core_node: &str, instance_id: &str, copy: Option<(&str, &str)>) -> BoundMember {
        BoundMember {
            producer: ProducerRef::new(core_node, instance_id),
            copy: copy.map(|(name, instance_id)| CopyTag {
                name: Name::new(name).expect("a valid copy name"),
                instance_id: Name::new(instance_id).expect("a valid instance id"),
            }),
        }
    }

    /// A member that is one of the endpoints of `instance_id`.
    fn endpoint(instance_id: &str, endpoint: &str, copy: (&str, &str)) -> BoundMember {
        let member = member("core_a", instance_id, Some(copy));
        BoundMember {
            producer: member.producer.at(endpoint.parse().expect("an endpoint")),
            copy: member.copy,
        }
    }

    #[test]
    fn a_response_round_trips() {
        for response in [
            BindingUpdateResponse::taken(),
            BindingUpdateResponse::stale(),
        ] {
            let decoded =
                BindingUpdateResponse::decode(&response.encode().unwrap().into_inner()).unwrap();
            assert_eq!(decoded, response);
        }
    }

    fn request(members: Vec<BoundMember>) -> BindingUpdateRequest {
        BindingUpdateRequest {
            link_id: "cameras".to_string(),
            sequence: 7,
            producers: BoundProducers::try_from(members).expect("distinct producers"),
        }
    }

    #[test]
    fn a_member_set_round_trips_in_plan_order_with_each_copy() {
        for members in [
            Vec::new(),
            vec![member("core_a", "rear", None)],
            vec![
                member("core_a", "rear", None),
                member("core_b", "alpha_front", Some(("alpha", "front"))),
                member("core_a", "bravo_front", Some(("bravo", "front"))),
            ],
            vec![
                endpoint("sim", "rgb_cameras/alpha.front", ("alpha", "front")),
                endpoint("sim", "rgb_cameras/bravo.front", ("bravo", "front")),
            ],
        ] {
            let sent = request(members);
            let received =
                BindingUpdateRequest::decode(&sent.encode().unwrap().into_inner()).unwrap();
            assert_eq!(received, sent);
        }
    }

    /// An address no subscription can declare refuses the delivery: an empty
    /// core node, and an instance id holding a wire separator or a sentinel.
    #[test]
    fn an_address_the_wire_cannot_carry_refuses_the_delivery() {
        for (core_node, instance_id) in [("", "front"), ("core_a", "a/b"), ("core_a", "*")] {
            let mut builder = ::capnp::message::Builder::new_default();
            {
                let mut root = builder
                    .init_root::<binding_update_capnp::binding_update_request::Builder<'_>>();
                root.set_link_id("cameras");
                root.set_sequence(1);
                let mut entry = root.init_producers(1).get(0);
                entry.set_core_node(core_node);
                entry.set_instance_id(instance_id);
            }
            let payload = super::super::encode_message(&builder).unwrap();
            let error = BindingUpdateRequest::decode(&payload.into_inner()).unwrap_err();
            assert!(
                error.to_string().contains("binding_update field"),
                "`{core_node}`/`{instance_id}`: {error}"
            );
        }
    }

    /// The wire refuses a producer named twice, whatever copies name it, a
    /// copy that is not a valid name, and half a copy tag: a copy with no id
    /// inside it, and an id inside no copy.
    #[test]
    fn a_repeated_producer_or_a_bad_copy_tag_refuses_the_delivery() {
        let payload = |tags: [(&str, &str); 2]| {
            let mut builder = ::capnp::message::Builder::new_default();
            {
                let mut root = builder
                    .init_root::<binding_update_capnp::binding_update_request::Builder<'_>>();
                root.set_link_id("cameras");
                root.set_sequence(1);
                let mut wire = root.init_producers(2);
                for (idx, (copy, instance_id_in_copy)) in (0_u32..).zip(tags) {
                    let mut entry = wire.reborrow().get(idx);
                    entry.set_core_node("core_a");
                    entry.set_instance_id("front");
                    entry.set_copy(copy);
                    entry.set_instance_id_in_copy(instance_id_in_copy);
                }
            }
            super::super::encode_message(&builder).unwrap()
        };
        for (tags, expected) in [
            (
                [("alpha", "front"), ("bravo", "front")],
                "Duplicate producer",
            ),
            (
                [("alpha", "front"), ("not a name", "front")],
                "Invalid name",
            ),
            ([("alpha", "front"), ("bravo", "")], "Copy tag"),
            ([("alpha", "front"), ("", "front")], "Copy tag"),
        ] {
            let error = BindingUpdateRequest::decode(&payload(tags).into_inner()).unwrap_err();
            let message = error.to_string();
            assert!(
                message.contains("cameras") && message.contains(expected),
                "{message}"
            );
        }
    }
}
