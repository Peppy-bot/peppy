//! Write access to the consumer-emitted topics of a contract.
//!
//! An endpoint is one contract of one instance, the device. Its commands come
//! from the writer that holds the endpoint's turn, and from no other:
//!
//! - [`WriteAuthority`] runs in the daemon of the device. It links writers,
//!   grants one turn at a time and ends it.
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

mod authority;
mod book;
mod calls;
mod daemon;
mod device;
mod follow;
mod gate;
mod hub;
#[cfg(test)]
mod tests;
mod watch;
mod writer;

pub use authority::{Freed, RefusedLink, WriteAuthority, WritePorts, WriterStanding};
pub use book::ProcessCounter;
pub use calls::{DeviceCalls, TurnNews};
pub use config::node::WriteAccess;
pub use config::write_access::{ContractKey, TurnId, WriteEndpoint, WriterRef};
pub use device::DeviceEndpoint;
pub(crate) use device::DeviceEndpoints;
pub use follow::WriteFollow;
pub use gate::{Turn, TurnPermit, WriteGate};
pub(crate) use hub::WriteHub;
pub use watch::WriterWatch;
pub use writer::{EndpointWriter, WriteGrant};
