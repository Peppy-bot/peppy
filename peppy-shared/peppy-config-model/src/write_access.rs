//! Who writes the consumer-emitted topics of a contract, and when.
//!
//! An endpoint is one contract that one instance implements. At most one
//! writer has a turn on it at a time, and the daemon that runs the instance is
//! the only authority on that turn. The model is shared by that daemon, the
//! device, the writers, the readers and the wire.

use crate::internal::node::WriteAccess;
use crate::internal::runtime::ProducerRef;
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

/// One contract that one instance, the device, implements.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WriteEndpoint {
    pub device: ProducerRef,
    pub contract: ContractKey,
}

impl fmt::Display for WriteEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}` of `{}`", self.contract, self.device.instance_id)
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
    /// Whether no daemon counted the start: the process has no writer slot, or
    /// runs without a daemon.
    pub fn is_uncounted(&self) -> bool {
        self.0 == 0
    }
}

/// A writer slot of one process.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WriterRef {
    pub instance: ProducerRef,
    pub link_id: String,
    pub process: ProcessId,
}

impl WriterRef {
    /// Whether `other` is the same slot of the same instance, in this process
    /// or in another one.
    pub fn is_same_slot(&self, other: &Self) -> bool {
        self.instance == other.instance && self.link_id == other.link_id
    }
}

impl fmt::Display for WriterRef {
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

/// Who writes to an endpoint, as the daemon of the device states it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WriteState {
    /// The start of the daemon that states it. Two states of one epoch are
    /// ordered by their sequence; two states of two epochs are not ordered.
    pub epoch: u64,
    pub sequence: u64,
    /// The turn that holds the endpoint, or `None` when no writer does.
    pub turn: Option<WriteTurn>,
}

impl WriteState {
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
}
