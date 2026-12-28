//! Encoding types for the write access to the consumer-emitted topics of a
//! contract. See `schemas/write_access.capnp` for who sends each message and
//! which daemon is the authority on what.

use capnp::message::Builder;
use config::node::WriteAccess;
use config::runtime::{CoreNodeName, Name, ProducerRef};
use config::write_access::{
    ContractKey, ProcessId, TurnId, WriteEndpoint, WriteState, WriteTurn, WriterRef,
};

use super::{capnp_list_len, decode_message, encode_message, required_text};
use crate::write_access_capnp as wire;
use crate::{Error, Payload, Result};

fn write_contract(mut builder: wire::contract::Builder<'_>, contract: &ContractKey) {
    builder.set_name(&contract.name);
    builder.set_tag(&contract.tag);
}

fn read_contract(reader: wire::contract::Reader<'_>) -> Result<ContractKey> {
    Ok(ContractKey::new(
        required_text(reader.get_name()?.to_str()?, "contract name")?,
        required_text(reader.get_tag()?.to_str()?, "contract tag")?,
    ))
}

/// An instance address, whose two halves are names.
fn read_instance(core_node: &str, instance_id: &str) -> Result<ProducerRef> {
    let name = |e: config::ParsingError| Error::Decoding(e.to_string());
    CoreNodeName::new(core_node).map_err(|e| Error::Decoding(e.to_string()))?;
    Name::new(instance_id).map_err(name)?;
    Ok(ProducerRef::new(core_node, instance_id))
}

fn write_endpoint(mut builder: wire::endpoint::Builder<'_>, endpoint: &WriteEndpoint) {
    builder.set_core_node(&endpoint.device.core_node);
    builder.set_instance_id(&endpoint.device.instance_id);
    write_contract(builder.init_contract(), &endpoint.contract);
}

fn read_endpoint(reader: wire::endpoint::Reader<'_>) -> Result<WriteEndpoint> {
    Ok(WriteEndpoint {
        device: read_instance(
            reader.get_core_node()?.to_str()?,
            reader.get_instance_id()?.to_str()?,
        )?,
        contract: read_contract(reader.get_contract()?)?,
    })
}

fn write_writer(mut builder: wire::writer::Builder<'_>, writer: &WriterRef) {
    builder.set_core_node(&writer.instance.core_node);
    builder.set_instance_id(&writer.instance.instance_id);
    builder.set_link_id(&writer.link_id);
    builder.set_process(writer.process.0);
}

fn read_writer(reader: wire::writer::Reader<'_>) -> Result<WriterRef> {
    Ok(WriterRef {
        instance: read_instance(
            reader.get_core_node()?.to_str()?,
            reader.get_instance_id()?.to_str()?,
        )?,
        link_id: required_text(reader.get_link_id()?.to_str()?, "link_id")?,
        process: ProcessId(reader.get_process()),
    })
}

fn access_to_wire(access: WriteAccess) -> wire::Access {
    match access {
        WriteAccess::WhileLinked => wire::Access::WhileLinked,
        WriteAccess::OnDemand => wire::Access::OnDemand,
    }
}

fn access_from_wire(access: wire::Access) -> WriteAccess {
    match access {
        wire::Access::WhileLinked => WriteAccess::WhileLinked,
        wire::Access::OnDemand => WriteAccess::OnDemand,
    }
}

fn read_turn_id(raw: u64) -> Result<TurnId> {
    TurnId::new(raw).ok_or_else(|| Error::Decoding("a turn has the id 0".to_owned()))
}

fn write_state(mut builder: wire::state::Builder<'_>, state: &WriteState) {
    builder.set_epoch(state.epoch);
    builder.set_sequence(state.sequence);
    let Some(turn) = &state.turn else {
        builder.set_no_writer(());
        return;
    };
    let mut wire_turn = builder.init_turn();
    wire_turn.set_id(turn.id.get());
    wire_turn.set_access(access_to_wire(turn.access));
    write_writer(wire_turn.init_writer(), &turn.writer);
}

fn read_state(reader: wire::state::Reader<'_>) -> Result<WriteState> {
    let turn = match reader.which()? {
        wire::state::Which::NoWriter(()) => None,
        wire::state::Which::Turn(turn) => {
            let turn = turn?;
            Some(WriteTurn {
                id: read_turn_id(turn.get_id())?,
                writer: read_writer(turn.get_writer()?)?,
                access: access_from_wire(turn.get_access()?),
            })
        }
    };
    Ok(WriteState {
        epoch: reader.get_epoch(),
        sequence: reader.get_sequence(),
        turn,
    })
}

/// Declares a request that names an endpoint, and the fields it adds.
macro_rules! endpoint_message {
    (
        $(#[$doc:meta])*
        $name:ident => $module:ident {
            $($(#[$field_doc:meta])* $field:ident: $type:ty = ($set:expr, $get:expr)),* $(,)?
        }
    ) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub struct $name {
            pub endpoint: WriteEndpoint,
            $($(#[$field_doc])* pub $field: $type,)*
        }

        impl $name {
            pub fn encode(&self) -> Result<Payload> {
                let mut builder = Builder::new_default();
                {
                    let mut root = builder.init_root::<wire::$module::Builder<'_>>();
                    write_endpoint(root.reborrow().init_endpoint(), &self.endpoint);
                    $(($set)(&mut root, &self.$field);)*
                }
                encode_message(&builder)
            }

            pub fn decode(data: &[u8]) -> Result<Self> {
                let reader = decode_message(data)?;
                let root = reader.get_root::<wire::$module::Reader<'_>>()?;
                Ok(Self {
                    endpoint: read_endpoint(root.get_endpoint()?)?,
                    $($field: ($get)(&root)?,)*
                })
            }
        }

        impl super::Wire for $name {
            type Root = wire::$module::Owned;
        }
    };
}

endpoint_message! {
    /// Links a writer to an endpoint.
    WriteLinkRequest => write_link_request {
        writer: WriterRef = (
            |root: &mut wire::write_link_request::Builder<'_>, writer| {
                write_writer(root.reborrow().init_writer(), writer);
            },
            |root: &wire::write_link_request::Reader<'_>| read_writer(root.get_writer()?)
        ),
        access: WriteAccess = (
            |root: &mut wire::write_link_request::Builder<'_>, access: &WriteAccess| {
                root.set_access(access_to_wire(*access));
            },
            |root: &wire::write_link_request::Reader<'_>| -> Result<WriteAccess> {
                Ok(access_from_wire(root.get_access()?))
            }
        ),
    }
}

endpoint_message! {
    /// Removes the link of a writer and ends its turn.
    WriteUnlinkRequest => write_unlink_request {
        writer: WriterRef = (
            |root: &mut wire::write_unlink_request::Builder<'_>, writer| {
                write_writer(root.reborrow().init_writer(), writer);
            },
            |root: &wire::write_unlink_request::Reader<'_>| read_writer(root.get_writer()?)
        ),
    }
}

endpoint_message! {
    /// Asks for a turn on an endpoint.
    WriteAcquireRequest => write_acquire_request {
        writer: WriterRef = (
            |root: &mut wire::write_acquire_request::Builder<'_>, writer| {
                write_writer(root.reborrow().init_writer(), writer);
            },
            |root: &wire::write_acquire_request::Reader<'_>| read_writer(root.get_writer()?)
        ),
        /// Which attempt of this process on this endpoint this is.
        attempt: u64 = (
            |root: &mut wire::write_acquire_request::Builder<'_>, attempt: &u64| {
                root.set_attempt(*attempt);
            },
            |root: &wire::write_acquire_request::Reader<'_>| -> Result<u64> {
                Ok(root.get_attempt())
            }
        ),
    }
}

endpoint_message! {
    /// Ends the turn of an attempt and of every attempt before it.
    WriteReleaseRequest => write_release_request {
        writer: WriterRef = (
            |root: &mut wire::write_release_request::Builder<'_>, writer| {
                write_writer(root.reborrow().init_writer(), writer);
            },
            |root: &wire::write_release_request::Reader<'_>| read_writer(root.get_writer()?)
        ),
        attempt: u64 = (
            |root: &mut wire::write_release_request::Builder<'_>, attempt: &u64| {
                root.set_attempt(*attempt);
            },
            |root: &wire::write_release_request::Reader<'_>| -> Result<u64> {
                Ok(root.get_attempt())
            }
        ),
    }
}

endpoint_message! {
    /// Asks who writes to an endpoint.
    WriteStateRequest => write_state_request {}
}

endpoint_message! {
    /// One change of the state of one endpoint, as the `write_turns` topic
    /// carries it.
    WriteStateChange => write_state_change {
        state: WriteState = (
            |root: &mut wire::write_state_change::Builder<'_>, state| {
                write_state(root.reborrow().init_state(), state);
            },
            |root: &wire::write_state_change::Reader<'_>| read_state(root.get_state()?)
        ),
    }
}

endpoint_message! {
    /// Asks the daemon of a writer whether the process runs and is bound to
    /// the endpoint.
    WriterLinkedRequest => writer_linked_request {
        writer: WriterRef = (
            |root: &mut wire::writer_linked_request::Builder<'_>, writer| {
                write_writer(root.reborrow().init_writer(), writer);
            },
            |root: &wire::writer_linked_request::Reader<'_>| read_writer(root.get_writer()?)
        ),
    }
}

/// The success of a request that answers with nothing. A refusal is an error
/// reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteAck;

impl WriteAck {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        builder.init_root::<wire::write_ack::Builder<'_>>();
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        decode_message(data)?.get_root::<wire::write_ack::Reader<'_>>()?;
        Ok(Self)
    }
}

/// The answer to one attempt to acquire an endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteAcquireResponse {
    /// The state of the endpoint with the turn of the writer.
    Granted(WriteState),
    /// Another writer holds the endpoint.
    Held(WriterRef),
    /// The writer has no turn, for this reason.
    Refused(String),
}

impl WriteAcquireResponse {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut root = builder.init_root::<wire::write_acquire_response::Builder<'_>>();
            match self {
                Self::Granted(state) => write_state(root.init_granted(), state),
                Self::Held(writer) => write_writer(root.init_held(), writer),
                Self::Refused(reason) => root.set_refused(reason),
            }
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        use wire::write_acquire_response::Which;

        let reader = decode_message(data)?;
        let root = reader.get_root::<wire::write_acquire_response::Reader<'_>>()?;
        Ok(match root.which()? {
            Which::Granted(state) => Self::Granted(read_state(state?)?),
            Which::Held(writer) => Self::Held(read_writer(writer?)?),
            Which::Refused(reason) => Self::Refused(required_text(reason?.to_str()?, "refused")?),
        })
    }
}

/// Who writes to the endpoint a [`WriteStateRequest`] names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteStateResponse(pub WriteState);

impl WriteStateResponse {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        write_state(builder.init_root::<wire::state::Builder<'_>>(), &self.0);
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        read_state(reader.get_root::<wire::state::Reader<'_>>()?).map(Self)
    }
}

/// Removes the holder and the unreachable writers of the endpoints of an
/// instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteFreeRequest {
    pub instance_id: Name,
    /// One implementation slot, or `None` for each slot of the instance.
    pub link_id: Option<String>,
}

impl WriteFreeRequest {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut root = builder.init_root::<wire::write_free_request::Builder<'_>>();
            root.set_instance_id(self.instance_id.as_str());
            root.set_link_id(self.link_id.as_deref().unwrap_or_default());
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let root = reader.get_root::<wire::write_free_request::Reader<'_>>()?;
        Ok(Self {
            instance_id: super::read_name(root.get_instance_id()?.to_str()?, "instance_id")?,
            link_id: super::optional_text(root.get_link_id()?.to_str()?),
        })
    }
}

/// A writer that an operator removed from an endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreedWriter {
    /// The contract of the endpoint.
    pub contract: ContractKey,
    pub writer: WriterRef,
    /// Whether the writer had the turn of the endpoint.
    pub held: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteFreeResponse {
    pub freed: Vec<FreedWriter>,
}

impl WriteFreeResponse {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let root = builder.init_root::<wire::write_free_response::Builder<'_>>();
            let mut list = root.init_freed(capnp_list_len(self.freed.len(), "freed")?);
            for (index, freed) in (0_u32..).zip(&self.freed) {
                let mut entry = list.reborrow().get(index);
                entry.set_held(freed.held);
                write_contract(entry.reborrow().init_contract(), &freed.contract);
                write_writer(entry.init_writer(), &freed.writer);
            }
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let root = reader.get_root::<wire::write_free_response::Reader<'_>>()?;
        let freed = root
            .get_freed()?
            .iter()
            .map(|entry| {
                Ok(FreedWriter {
                    contract: read_contract(entry.get_contract()?)?,
                    writer: read_writer(entry.get_writer()?)?,
                    held: entry.get_held(),
                })
            })
            .collect::<Result<_>>()?;
        Ok(Self { freed })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriterLinkedResponse {
    pub linked: bool,
}

impl WriterLinkedResponse {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        builder
            .init_root::<wire::writer_linked_response::Builder<'_>>()
            .set_linked(self.linked);
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let root = reader.get_root::<wire::writer_linked_response::Reader<'_>>()?;
        Ok(Self {
            linked: root.get_linked(),
        })
    }
}

/// Asks a device whether it takes a writer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteAdmissionRequest {
    pub contract: ContractKey,
    pub writer: WriterRef,
    pub access: WriteAccess,
}

impl WriteAdmissionRequest {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut root = builder.init_root::<wire::write_admission_request::Builder<'_>>();
            write_contract(root.reborrow().init_contract(), &self.contract);
            write_writer(root.reborrow().init_writer(), &self.writer);
            root.set_access(access_to_wire(self.access));
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let root = reader.get_root::<wire::write_admission_request::Reader<'_>>()?;
        Ok(Self {
            contract: read_contract(root.get_contract()?)?,
            writer: read_writer(root.get_writer()?)?,
            access: access_from_wire(root.get_access()?),
        })
    }
}

/// Whether the device takes the writer, or why it does not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteAdmissionResponse(pub std::result::Result<(), String>);

impl WriteAdmissionResponse {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut root = builder.init_root::<wire::write_admission_response::Builder<'_>>();
            match &self.0 {
                Ok(()) => root.set_accepted(()),
                Err(reason) => root.set_refused(reason),
            }
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        use wire::write_admission_response::Which;

        let reader = decode_message(data)?;
        let root = reader.get_root::<wire::write_admission_response::Reader<'_>>()?;
        Ok(Self(match root.which()? {
            Which::Accepted(()) => Ok(()),
            Which::Refused(reason) => Err(reason?.to_str()?.to_owned()),
        }))
    }
}

/// Replaces the turn of one endpoint of a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteTurnUpdateRequest {
    pub contract: ContractKey,
    pub state: WriteState,
}

impl WriteTurnUpdateRequest {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut root = builder.init_root::<wire::write_turn_update_request::Builder<'_>>();
            write_contract(root.reborrow().init_contract(), &self.contract);
            write_state(root.reborrow().init_state(), &self.state);
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let root = reader.get_root::<wire::write_turn_update_request::Reader<'_>>()?;
        Ok(Self {
            contract: read_contract(root.get_contract()?)?,
            state: read_state(root.get_state()?)?,
        })
    }
}

impl super::Wire for WriteAck {
    type Root = wire::write_ack::Owned;
}
impl super::Wire for WriteAcquireResponse {
    type Root = wire::write_acquire_response::Owned;
}
impl super::Wire for WriteStateResponse {
    type Root = wire::state::Owned;
}
impl super::Wire for WriteFreeRequest {
    type Root = wire::write_free_request::Owned;
}
impl super::Wire for WriteFreeResponse {
    type Root = wire::write_free_response::Owned;
}
impl super::Wire for WriterLinkedResponse {
    type Root = wire::writer_linked_response::Owned;
}
impl super::Wire for WriteAdmissionRequest {
    type Root = wire::write_admission_request::Owned;
}
impl super::Wire for WriteAdmissionResponse {
    type Root = wire::write_admission_response::Owned;
}
impl super::Wire for WriteTurnUpdateRequest {
    type Root = wire::write_turn_update_request::Owned;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding::decoding_error;

    fn endpoint() -> WriteEndpoint {
        WriteEndpoint {
            device: ProducerRef::new("cn-robot", "backbone_inst"),
            contract: ContractKey::new("drive_link", "v1"),
        }
    }

    fn writer() -> WriterRef {
        WriterRef {
            instance: ProducerRef::new("cn-desk", "headset_inst"),
            link_id: "base".to_owned(),
            process: ProcessId(1_766_880_000_001),
        }
    }

    fn turn(id: u64) -> TurnId {
        TurnId::new(id).expect("a turn")
    }

    fn state(turn: Option<WriteTurn>) -> WriteState {
        WriteState {
            epoch: 4,
            sequence: 9,
            turn,
        }
    }

    fn held_state(access: WriteAccess) -> WriteState {
        state(Some(WriteTurn {
            id: turn(12),
            writer: writer(),
            access,
        }))
    }

    macro_rules! assert_round_trips {
        ($($message:expr),* $(,)?) => {
            $({
                let message = $message;
                let bytes = message.encode().expect("encode");
                assert_eq!(decode_as(&message, &bytes), message);
            })*
        };
    }

    trait RoundTrip: Sized {
        fn read(data: &[u8]) -> Result<Self>;
    }

    macro_rules! round_trip {
        ($($name:ident),* $(,)?) => {
            $(impl RoundTrip for $name {
                fn read(data: &[u8]) -> Result<Self> {
                    Self::decode(data)
                }
            })*
        };
    }

    round_trip!(
        WriteLinkRequest,
        WriteUnlinkRequest,
        WriteAcquireRequest,
        WriteAcquireResponse,
        WriteReleaseRequest,
        WriteStateRequest,
        WriteStateResponse,
        WriteStateChange,
        WriteFreeRequest,
        WriteFreeResponse,
        WriterLinkedRequest,
        WriterLinkedResponse,
        WriteAdmissionRequest,
        WriteAdmissionResponse,
        WriteTurnUpdateRequest,
        WriteAck,
    );

    fn decode_as<T: RoundTrip>(_: &T, bytes: &[u8]) -> T {
        T::read(bytes).expect("decode")
    }

    #[test]
    fn every_message_round_trips() {
        assert_round_trips!(
            WriteAck,
            WriteUnlinkRequest {
                endpoint: endpoint(),
                writer: writer(),
            },
            WriteAcquireRequest {
                endpoint: endpoint(),
                writer: writer(),
                attempt: 3,
            },
            WriteAcquireResponse::Granted(held_state(WriteAccess::OnDemand)),
            WriteAcquireResponse::Held(writer()),
            WriteAcquireResponse::Refused("the base did not stop".to_owned()),
            WriteReleaseRequest {
                endpoint: endpoint(),
                writer: writer(),
                attempt: 3,
            },
            WriteStateRequest {
                endpoint: endpoint(),
            },
            WriteStateResponse(state(None)),
            WriteStateChange {
                endpoint: endpoint(),
                state: held_state(WriteAccess::OnDemand),
            },
            WriteFreeRequest {
                instance_id: Name::new("backbone_inst").unwrap(),
                link_id: None,
            },
            WriteFreeRequest {
                instance_id: Name::new("backbone_inst").unwrap(),
                link_id: Some("base".to_owned()),
            },
            WriteFreeResponse { freed: Vec::new() },
            WriteFreeResponse {
                freed: vec![FreedWriter {
                    contract: endpoint().contract,
                    writer: writer(),
                    held: true,
                }],
            },
            WriterLinkedRequest {
                endpoint: endpoint(),
                writer: writer(),
            },
            WriterLinkedResponse { linked: true },
            WriterLinkedResponse { linked: false },
            WriteAdmissionResponse(Ok(())),
            WriteAdmissionResponse(Err("the base charges".to_owned())),
            WriteTurnUpdateRequest {
                contract: endpoint().contract,
                state: state(None),
            },
        );
        for access in [WriteAccess::WhileLinked, WriteAccess::OnDemand] {
            assert_round_trips!(
                WriteLinkRequest {
                    endpoint: endpoint(),
                    writer: writer(),
                    access,
                },
                WriteStateResponse(held_state(access)),
                WriteAdmissionRequest {
                    contract: endpoint().contract,
                    writer: writer(),
                    access,
                },
            );
        }
    }

    #[test]
    fn a_message_that_names_no_device_or_no_turn_is_refused() {
        let nameless = WriteStateRequest {
            endpoint: WriteEndpoint {
                device: ProducerRef::new("cn-robot", ""),
                ..endpoint()
            },
        };
        WriteStateRequest::decode(&nameless.encode().unwrap()).expect_err("no instance id");

        let mut builder = Builder::new_default();
        builder
            .init_root::<wire::write_acquire_response::Builder<'_>>()
            .init_granted()
            .init_turn();
        let bytes = encode_message(&builder).unwrap();
        let error = decoding_error(WriteAcquireResponse::decode(&bytes));
        assert!(error.contains("id 0"), "{error}");
    }
}
