//! The links to the endpoints of a contract, and the write access to its
//! consumer-emitted topics.
//!
//! An endpoint is one name at which one instance, the device, implements a
//! contract. Any number of consumers is linked to it, and its commands come
//! from the writer that holds its turn, and from no other:
//!
//! - [`WriteAuthority`] runs in the daemon of the device. It holds the links,
//!   grants one turn at a time and ends it, and tells the device whether
//!   anything is linked.
//! - [`DeviceEndpoint`] is the endpoint in the device: one for each slot, or
//!   one for each member of an [`EndpointGroup`] at a slot that offers several.
//! - [`WriteGate`] runs in the device. It drops a command without the active
//!   turn when it arrives, and gives each other command to the device code
//!   with its [`Turn`], which is checked again when the command is applied.
//! - [`WriteFollow`] runs in the writers and the readers. It keeps the state
//!   of an endpoint, as the daemon of the device states it.
//!
//! Turns keep cooperating nodes from commanding one device at the same time.
//! They are no defence against a process that forges the messages of another
//! one: a turn travels in clear beside each command, and the sender of a topic
//! message is not verified.

use crate::error::Result;
use config::runtime::ProducerRef;

mod authority;
mod book;
mod calls;
mod daemon;
mod device;
mod follow;
mod gate;
mod group;
mod hub;
#[cfg(test)]
mod tests;
mod watch;
mod writer;

pub use authority::{ConsumerStanding, Freed, RefusedLink, WriteAuthority, WritePorts};
pub use book::{EndpointGroupOffer, ProcessCounter, WriteEpoch};
pub use calls::{DeviceCalls, StateNews};
pub use config::node::WriteAccess;
pub use config::write_access::{
    ConsumerRef, ContractEndpoint, ContractKey, LinkAccess, Standing, TurnId, WriterRef,
};
pub(crate) use daemon::OwnDaemon;
pub use device::DeviceEndpoint;
pub(crate) use device::DeviceEndpoints;
pub use follow::WriteFollow;
pub use gate::{Turn, TurnPermit, WriteGate};
pub use group::EndpointGroup;
pub(crate) use hub::WriteHub;
pub use watch::{LinkWatch, WriterWatch};
pub use writer::{EndpointWriter, WriteGrant};

/// The endpoint of `contract` that `device`, the address of a bound producer,
/// names.
pub(crate) fn endpoint_of(
    device: &ProducerRef,
    contract: &ContractKey,
) -> Result<ContractEndpoint> {
    ContractEndpoint::at(device.clone(), contract.clone())
        .map_err(|_| pmi::PeppyMessagingInterfaceError::ContractNamesNoEndpoint.into())
}
