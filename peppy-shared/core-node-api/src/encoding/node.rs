//! Cap'n Proto encoding utilities for node messages.
pub(super) mod add;
pub(super) mod builder;
pub(super) mod documents;
pub(super) mod info;
pub(super) mod init;
pub(super) mod publish;
pub(super) mod remove;
pub(super) mod run;
pub(super) mod stop;
pub(super) mod sync;

use crate::Result;
use crate::encoding::{read_optional_endpoint, required_text};
use crate::node_capnp;
use config::runtime::{EndpointRef, ObservedPeer, ProducerRef};

/// Writes `(key, value)` pairs into a `List(EnvVar)` builder that the caller
/// sized, because only the caller can name its goal's field in the error.
fn write_env_vars(
    mut list: capnp::struct_list::Builder<'_, node_capnp::env_var::Owned>,
    env_vars: &[(String, String)],
) {
    for (idx, (key, value)) in (0_u32..).zip(env_vars.iter()) {
        let mut env_var = list.reborrow().get(idx);
        env_var.set_key(key);
        env_var.set_value(value);
    }
}

/// Inverse of [`write_env_vars`].
fn read_env_vars(
    list: capnp::struct_list::Reader<'_, node_capnp::env_var::Owned>,
) -> Result<Vec<(String, String)>> {
    let mut env_vars = Vec::with_capacity(list.len() as usize);
    for idx in 0..list.len() {
        let env_var = list.get(idx);
        env_vars.push((
            env_var.get_key()?.to_str()?.to_owned(),
            env_var.get_value()?.to_str()?.to_owned(),
        ));
    }
    Ok(env_vars)
}

pub(super) fn write_instance_address(
    mut address: node_capnp::instance_address::Builder<'_>,
    producer: &ProducerRef,
) {
    address.set_core_node(&producer.core_node);
    address.set_instance_id(&producer.instance_id);
    address.set_endpoint(EndpointRef::to_wire(producer.endpoint.as_ref()));
}

/// A local endpoint carries its core-node name too.
pub(super) fn read_instance_address(
    address: node_capnp::instance_address::Reader<'_>,
    context: &str,
) -> Result<ProducerRef> {
    let core_node = address.get_core_node()?.to_str()?;
    if core_node.is_empty() {
        return Err(crate::Error::Decoding(format!(
            "{context} carries an empty core_node: placement must be explicit, \
             even when the target is on the receiving daemon"
        )));
    }
    let instance = ProducerRef::new(
        core_node,
        required_text(
            address.get_instance_id()?.to_str()?,
            &format!("{context} instance_id"),
        )?,
    );
    let endpoint = read_optional_endpoint(
        address.get_endpoint()?.to_str()?,
        &format!("{context} endpoint"),
    )?;
    Ok(instance.with_endpoint(endpoint))
}

pub(super) fn write_observed_peer(
    mut builder: node_capnp::observed_peer::Builder<'_>,
    peer: &ObservedPeer,
) {
    builder.set_link_id(&peer.peer_link_id);
    write_instance_address(builder.init_instance(), &peer.peer);
}

pub(super) fn read_observed_peer(
    reader: node_capnp::observed_peer::Reader<'_>,
    context: &str,
) -> Result<ObservedPeer> {
    Ok(ObservedPeer {
        peer: read_instance_address(reader.get_instance()?, &format!("{context} peer"))?,
        peer_link_id: required_text(
            reader.get_link_id()?.to_str()?,
            &format!("{context} peer link_id"),
        )?,
    })
}
