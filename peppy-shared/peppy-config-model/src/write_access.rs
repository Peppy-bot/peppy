//! The links between the endpoints of contracts and their consumers, and who
//! writes the consumer-emitted topics of an endpoint.
//!
//! The daemon that runs the device of an endpoint is the only authority on it:
//! whether the device offers it, which consumers are linked to it, and which
//! one of them has the turn to write. The model is shared by that daemon, the
//! device, the writers, the readers and the wire.

use crate::error::ParsingError;
use crate::internal::node::WriteAccess;
use crate::internal::runtime::{EndpointRef, Name, ProducerRef};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::num::NonZeroU64;

/// A contract by its name and tag.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContractKey {
    pub name: String,
    pub tag: String,
}

impl ContractKey {
    pub fn new(name: impl Into<String>, tag: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            tag: tag.into(),
        }
    }
}

impl fmt::Display for ContractKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.name, self.tag)
    }
}

/// One endpoint at which one instance, the device, implements a contract.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContractEndpoint {
    /// The address of the endpoint, which names it.
    device: ProducerRef,
    contract: ContractKey,
}

impl ContractEndpoint {
    /// The endpoint `name` of the instance that `instance` addresses.
    pub fn new(instance: ProducerRef, name: EndpointRef, contract: ContractKey) -> Self {
        Self {
            device: instance.at(name),
            contract,
        }
    }

    /// The endpoint that `device` addresses, as the member of a contract slot.
    pub fn at(device: ProducerRef, contract: ContractKey) -> Result<Self, ParsingError> {
        if device.endpoint.is_none() {
            return Err(ParsingError::AddressNamesNoEndpoint(device.to_string()));
        }
        Ok(Self { device, contract })
    }

    /// The instance with the endpoint of it.
    pub fn device(&self) -> &ProducerRef {
        &self.device
    }

    pub fn contract(&self) -> &ContractKey {
        &self.contract
    }

    /// The endpoint on its instance.
    pub fn name(&self) -> &EndpointRef {
        self.device
            .endpoint
            .as_ref()
            .expect("both constructors take an address with its endpoint")
    }
}

impl fmt::Display for ContractEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}` (`{}`)", self.device.link_target(), self.contract)
    }
}

/// What the link of a consumer allows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkAccess {
    /// To read the topics of the endpoint and to call it. Any number of these
    /// links live beside each other and beside each writer.
    Read,
    /// To write its consumer-emitted topics too, in a turn.
    Write(WriteAccess),
}

impl LinkAccess {
    /// Whether a link with this access keeps one with `other` out.
    pub fn excludes(self, other: Self) -> bool {
        match (self, other) {
            (Self::Write(held), Self::Write(wanted)) => held.excludes(wanted),
            _ => false,
        }
    }

    /// How a writer gets its turns, or `None` for a reader.
    pub fn write(self) -> Option<WriteAccess> {
        match self {
            Self::Read => None,
            Self::Write(access) => Some(access),
        }
    }
}

impl From<Option<WriteAccess>> for LinkAccess {
    fn from(access: Option<WriteAccess>) -> Self {
        access.map_or(Self::Read, Self::Write)
    }
}

/// One start of an instance, as the daemon that runs it counts them. A second
/// start under the same instance id has another one.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct ProcessId(pub u64);

impl ProcessId {
    /// Whether no daemon counted the start: the process has no contract slot,
    /// or runs without a daemon.
    pub fn is_uncounted(&self) -> bool {
        self.0 == 0
    }
}

/// A contract slot of one process.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConsumerRef {
    pub instance: ProducerRef,
    pub link_id: String,
    pub process: ProcessId,
}

/// A consumer that writes.
pub type WriterRef = ConsumerRef;

impl ConsumerRef {
    /// Whether `other` is the same slot of the same instance, in this process
    /// or in another one.
    pub fn is_same_slot(&self, other: &Self) -> bool {
        self.instance == other.instance && self.link_id == other.link_id
    }
}

impl fmt::Display for ConsumerRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "`{}/{}` on core node `{}`",
            self.instance.instance_id, self.link_id, self.instance.core_node
        )
    }
}

/// The identity of one turn of a writer on an endpoint. A daemon gives each
/// turn a larger one than every turn before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TurnId(NonZeroU64);

impl TurnId {
    /// The turn `raw` names, or `None` for `0`, which names no turn.
    pub const fn new(raw: u64) -> Option<Self> {
        match NonZeroU64::new(raw) {
            Some(raw) => Some(Self(raw)),
            None => None,
        }
    }

    pub const fn get(self) -> u64 {
        self.0.get()
    }

    /// The raw identity of `turn`, with `0` for no turn.
    pub const fn raw(turn: Option<Self>) -> u64 {
        match turn {
            Some(turn) => turn.get(),
            None => 0,
        }
    }
}

impl fmt::Display for TurnId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// The exclusive write access of one writer to an endpoint, from its grant to
/// its end.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WriteTurn {
    pub id: TurnId,
    pub writer: WriterRef,
    pub access: WriteAccess,
}

/// Whether the device offers an endpoint that a link names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum Standing {
    /// Not yet: the device does not run, or the robot copy that the endpoint
    /// belongs to is not attached to it.
    #[default]
    Waiting,
    Offered,
    /// The device offers the robot copy of the endpoint, or the copy of no
    /// robot, without this part.
    Missing {
        /// The parts that the device offers at the slot for that copy.
        offered: Vec<Name>,
    },
}

impl Standing {
    /// Why a link to `endpoint` is not ready, or `None` when the device offers
    /// the endpoint.
    pub fn why_not_ready(&self, endpoint: &ContractEndpoint) -> Option<String> {
        let instance = &endpoint.device().instance_id;
        let name = endpoint.name();
        match (self, name.member()) {
            (Self::Offered, _) => None,
            (Self::Waiting, None) => Some(format!("`{instance}` does not run yet")),
            (Self::Waiting, Some(member)) => Some(match member.copy() {
                Some(copy) => format!("`{copy}` is not attached to `{instance}` yet"),
                None => format!("`{instance}` does not offer `{name}` yet"),
            }),
            (Self::Missing { offered }, _) => {
                let of_copy = name.copy().map_or_default(|copy| format!(" for `{copy}`"));
                let parts = if offered.is_empty() {
                    "it offers none".to_owned()
                } else {
                    let parts: Vec<_> = offered.iter().map(|part| format!("`{part}`")).collect();
                    format!("it offers {}", parts.join(", "))
                };
                Some(format!(
                    "`{instance}` offers no `{}` at `{}`{of_copy}: {parts}",
                    name.member().map_or(name.slot(), |member| member.part()),
                    name.slot(),
                ))
            }
        }
    }
}

/// What is true of an endpoint, as the daemon of the device states it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EndpointState {
    /// The start of the daemon that states it. Two states of one epoch are
    /// ordered by their sequence; two states of two epochs are not ordered.
    pub epoch: u64,
    pub sequence: u64,
    /// The group of endpoints of the device that the state is about, counted
    /// from 1 in each process of the device; 0 for the endpoint of a slot that
    /// offers one, and for one that no group offers.
    pub group: u64,
    pub standing: Standing,
    /// Whether a consumer that can be reached is linked to the endpoint.
    pub linked: bool,
    /// The turn that holds the endpoint, or `None` when no writer does.
    pub turn: Option<WriteTurn>,
}

impl EndpointState {
    /// The id of the turn that holds the endpoint.
    pub fn turn_id(&self) -> Option<TurnId> {
        self.turn.as_ref().map(|turn| turn.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_names_no_turn() {
        assert_eq!(TurnId::new(0), None);
        let turn = TurnId::new(7).expect("a turn");
        assert_eq!(TurnId::raw(Some(turn)), 7);
        assert_eq!(TurnId::raw(None), 0);
        assert_eq!(TurnId::new(TurnId::raw(Some(turn))), Some(turn));
    }

    #[test]
    fn a_writer_keeps_its_slot_across_its_processes() {
        let writer = |link_id: &str, process| WriterRef {
            instance: ProducerRef::new("cn-robot", "commander"),
            link_id: link_id.to_owned(),
            process: ProcessId(process),
        };
        assert!(writer("base", 1).is_same_slot(&writer("base", 2)));
        assert_ne!(writer("base", 1), writer("base", 2));
        assert!(!writer("base", 1).is_same_slot(&writer("arm", 1)));
        assert_eq!(
            writer("base", 1).to_string(),
            "`commander/base` on core node `cn-robot`"
        );
    }

    #[test]
    fn an_endpoint_prints_as_a_link_names_it() {
        let endpoint = ContractEndpoint::new(
            ProducerRef::new("cn-robot", "simulation_inst"),
            "rgb_cameras/alpha.wrist_left".parse().unwrap(),
            ContractKey::new("sim_rgb_camera_link", "v1"),
        );
        assert_eq!(
            endpoint.to_string(),
            "`simulation_inst/rgb_cameras/alpha.wrist_left` (`sim_rgb_camera_link:v1`)"
        );
        assert_eq!(endpoint.name().to_string(), "rgb_cameras/alpha.wrist_left");
        assert_eq!(
            ContractEndpoint::at(endpoint.device().clone(), endpoint.contract().clone()).unwrap(),
            endpoint
        );
        ContractEndpoint::at(endpoint.device().instance(), endpoint.contract().clone())
            .expect_err("the address of an instance names no endpoint");
    }

    #[test]
    fn a_link_that_is_not_ready_says_what_it_waits_for() {
        let at = |name: &str| {
            ContractEndpoint::new(
                ProducerRef::new("cn-sim", "simulation_inst"),
                name.parse().unwrap(),
                ContractKey::new("sim_rgb_camera_link", "v1"),
            )
        };
        let missing = |parts: &[&str]| Standing::Missing {
            offered: parts.iter().map(|part| Name::new(*part).unwrap()).collect(),
        };
        let cases = [
            (Standing::Offered, "rgb_cameras/alpha.wrist", None),
            (
                Standing::Waiting,
                "arm",
                Some("`simulation_inst` does not run yet"),
            ),
            (
                Standing::Waiting,
                "rgb_cameras/alpha.wrist",
                Some("`alpha` is not attached to `simulation_inst` yet"),
            ),
            (
                Standing::Waiting,
                "rgb_cameras/wrist",
                Some("`simulation_inst` does not offer `rgb_cameras/wrist` yet"),
            ),
            (
                missing(&["chest", "wrist_left"]),
                "rgb_cameras/alpha.wrist",
                Some(
                    "`simulation_inst` offers no `wrist` at `rgb_cameras` for `alpha`: it offers \
                     `chest`, `wrist_left`",
                ),
            ),
            (
                missing(&[]),
                "rgb_cameras/wrist",
                Some("`simulation_inst` offers no `wrist` at `rgb_cameras`: it offers none"),
            ),
        ];
        for (standing, name, reason) in cases {
            assert_eq!(standing.why_not_ready(&at(name)).as_deref(), reason);
        }
    }

    #[test]
    fn a_reader_excludes_nobody_and_nobody_excludes_a_reader() {
        let writers = [WriteAccess::WhileLinked, WriteAccess::OnDemand].map(LinkAccess::Write);
        for writer in writers {
            assert!(!LinkAccess::Read.excludes(writer));
            assert!(!writer.excludes(LinkAccess::Read));
        }
        assert!(!LinkAccess::Read.excludes(LinkAccess::Read));
        for held in [WriteAccess::WhileLinked, WriteAccess::OnDemand] {
            for wanted in [WriteAccess::WhileLinked, WriteAccess::OnDemand] {
                assert_eq!(
                    LinkAccess::Write(held).excludes(LinkAccess::Write(wanted)),
                    held.excludes(wanted)
                );
            }
        }
    }
}
