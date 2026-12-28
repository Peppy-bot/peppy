//! The `call_links` read: which instances the instances of one daemon call.

use capnp::message::Builder;
use config::runtime::ProducerRef;

use crate::encoding::node::{read_instance_address, write_instance_address};
use crate::encoding::{Wire, capnp_list_len, decode_message, encode_message, required_text};
use crate::node_capnp::{call_link, call_links_request, call_links_response};
use crate::{Payload, Result};

/// Asks a daemon for the links over which its instances call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallLinksRequest;

impl CallLinksRequest {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        builder.init_root::<call_links_request::Builder<'_>>();
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        decode_message(data)?.get_root::<call_links_request::Reader<'_>>()?;
        Ok(Self)
    }
}

impl Wire for CallLinksRequest {
    type Root = call_links_request::Owned;
}

/// A link over which `caller` calls services or runs actions of `callee`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CallLink {
    pub caller: ProducerRef,
    /// The slot of the caller.
    pub link_id: String,
    pub callee: ProducerRef,
}

/// The call links of the instances of a daemon that run, start or restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallLinksResponse {
    pub links: Vec<CallLink>,
}

impl CallLinksResponse {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        let response = builder.init_root::<call_links_response::Builder<'_>>();
        let mut links =
            response.init_links(capnp_list_len(self.links.len(), "CallLinksResponse.links")?);
        for (index, link) in (0_u32..).zip(&self.links) {
            let mut wire = links.reborrow().get(index);
            write_instance_address(wire.reborrow().init_caller(), &link.caller);
            wire.set_link_id(&link.link_id);
            write_instance_address(wire.init_callee(), &link.callee);
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let response = reader.get_root::<call_links_response::Reader<'_>>()?;
        let read = |link: call_link::Reader<'_>| {
            Ok(CallLink {
                caller: read_instance_address(link.get_caller()?, "CallLink caller")?,
                link_id: required_text(link.get_link_id()?.to_str()?, "linkId")?,
                callee: read_instance_address(link.get_callee()?, "CallLink callee")?,
            })
        };
        Ok(Self {
            links: response
                .get_links()?
                .iter()
                .map(read)
                .collect::<Result<_>>()?,
        })
    }
}

impl Wire for CallLinksResponse {
    type Root = call_links_response::Owned;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_and_the_links_round_trip() {
        CallLinksRequest::decode(&CallLinksRequest.encode().unwrap()).unwrap();
        let response = CallLinksResponse {
            links: vec![
                CallLink {
                    caller: ProducerRef::new("cn-robot", "planner_inst"),
                    link_id: "arm".into(),
                    callee: ProducerRef::new("cn-cloud", "sim_inst")
                        .at("arms/alpha.left_arm".parse().unwrap()),
                },
                CallLink {
                    caller: ProducerRef::new("cn-robot", "planner_inst"),
                    link_id: "driver".into(),
                    callee: ProducerRef::new("cn-robot", "driver_inst"),
                },
            ],
        };
        assert_eq!(
            CallLinksResponse::decode(&response.encode().unwrap()).unwrap(),
            response
        );
        let none = CallLinksResponse { links: Vec::new() };
        assert_eq!(
            CallLinksResponse::decode(&none.encode().unwrap()).unwrap(),
            none
        );
    }
}
