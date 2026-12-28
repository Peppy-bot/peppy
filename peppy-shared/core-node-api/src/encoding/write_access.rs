//! Encoding types for the links to the endpoints of a contract and for the
//! write access to its consumer-emitted topics. See `schemas/write_access.capnp` for who sends each message and
//! which daemon is the authority on what.

use capnp::message::Builder;
use config::node::WriteAccess;
use config::runtime::{CoreNodeName, EndpointRef, Name, ProducerRef};
use config::write_access::{
    ConsumerRef, ContractEndpoint, ContractKey, EndpointState, LinkAccess, ProcessId, Standing,
    TurnId, WriteTurn, WriterRef,
};

use super::{
    capnp_list_len, decode_message, encode_message, read_endpoint_name, read_name_list,
    required_text, write_text_list,
};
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

fn write_endpoint(mut builder: wire::endpoint::Builder<'_>, endpoint: &ContractEndpoint) {
    builder.set_core_node(&endpoint.device().core_node);
    builder.set_instance_id(&endpoint.device().instance_id);
    builder.set_name(endpoint.name().to_string());
    write_contract(builder.init_contract(), endpoint.contract());
}

fn read_endpoint(reader: wire::endpoint::Reader<'_>) -> Result<ContractEndpoint> {
    Ok(ContractEndpoint::new(
        read_instance(
            reader.get_core_node()?.to_str()?,
            reader.get_instance_id()?.to_str()?,
        )?,
        read_endpoint_name(reader.get_name()?.to_str()?, "endpoint name")?,
        read_contract(reader.get_contract()?)?,
    ))
}

fn write_consumer(mut builder: wire::consumer::Builder<'_>, consumer: &ConsumerRef) {
    builder.set_core_node(&consumer.instance.core_node);
    builder.set_instance_id(&consumer.instance.instance_id);
    builder.set_link_id(&consumer.link_id);
    builder.set_process(consumer.process.0);
}

fn read_consumer(reader: wire::consumer::Reader<'_>) -> Result<ConsumerRef> {
    Ok(ConsumerRef {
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

fn write_link_access(mut builder: wire::link_access::Builder<'_>, access: LinkAccess) {
    match access {
        LinkAccess::Read => builder.set_read(()),
        LinkAccess::Write(access) => builder.set_write(access_to_wire(access)),
    }
}

fn read_link_access(reader: wire::link_access::Reader<'_>) -> Result<LinkAccess> {
    Ok(match reader.which()? {
        wire::link_access::Which::Read(()) => LinkAccess::Read,
        wire::link_access::Which::Write(access) => LinkAccess::Write(access_from_wire(access?)),
    })
}

fn read_turn_id(raw: u64) -> Result<TurnId> {
    TurnId::new(raw).ok_or_else(|| Error::Decoding("a turn has the id 0".to_owned()))
}

fn write_state(mut builder: wire::state::Builder<'_>, state: &EndpointState) -> Result<()> {
    builder.set_epoch(state.epoch);
    builder.set_sequence(state.sequence);
    builder.set_linked(state.linked);
    builder.set_group(state.group);
    let mut standing = builder.reborrow().init_standing();
    match &state.standing {
        Standing::Waiting => standing.set_waiting(()),
        Standing::Offered => standing.set_offered(()),
        Standing::Missing { offered } => {
            let count = capnp_list_len(offered.len(), "missing")?;
            write_text_list(
                standing.init_missing(count),
                offered.iter().map(Name::as_str),
            );
        }
    }
    let Some(turn) = &state.turn else {
        builder.set_no_writer(());
        return Ok(());
    };
    let mut wire_turn = builder.init_turn();
    wire_turn.set_id(turn.id.get());
    wire_turn.set_access(access_to_wire(turn.access));
    write_consumer(wire_turn.init_writer(), &turn.writer);
    Ok(())
}

fn read_state(reader: wire::state::Reader<'_>) -> Result<EndpointState> {
    let turn = match reader.which()? {
        wire::state::Which::NoWriter(()) => None,
        wire::state::Which::Turn(turn) => {
            let turn = turn?;
            Some(WriteTurn {
                id: read_turn_id(turn.get_id())?,
                writer: read_consumer(turn.get_writer()?)?,
                access: access_from_wire(turn.get_access()?),
            })
        }
    };
    let standing = match reader.get_standing().which()? {
        wire::state::standing::Which::Waiting(()) => Standing::Waiting,
        wire::state::standing::Which::Offered(()) => Standing::Offered,
        wire::state::standing::Which::Missing(offered) => Standing::Missing {
            offered: read_name_list(offered?, "missing")?,
        },
    };
    Ok(EndpointState {
        epoch: reader.get_epoch(),
        sequence: reader.get_sequence(),
        group: reader.get_group(),
        standing,
        linked: reader.get_linked(),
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
            pub endpoint: ContractEndpoint,
            $($(#[$field_doc])* pub $field: $type,)*
        }

        impl $name {
            pub fn encode(&self) -> Result<Payload> {
                let mut builder = Builder::new_default();
                {
                    let mut root = builder.init_root::<wire::$module::Builder<'_>>();
                    write_endpoint(root.reborrow().init_endpoint(), &self.endpoint);
                    $(($set)(&mut root, &self.$field)?;)*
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
    /// Links a consumer to an endpoint.
    ContractLinkRequest => contract_link_request {
        consumer: ConsumerRef = (
            |root: &mut wire::contract_link_request::Builder<'_>, consumer: &ConsumerRef| -> Result<()> {
                write_consumer(root.reborrow().init_consumer(), consumer);
                Ok(())
            },
            |root: &wire::contract_link_request::Reader<'_>| read_consumer(root.get_consumer()?)
        ),
        access: LinkAccess = (
            |root: &mut wire::contract_link_request::Builder<'_>, access: &LinkAccess| -> Result<()> {
                write_link_access(root.reborrow().init_access(), *access);
                Ok(())
            },
            |root: &wire::contract_link_request::Reader<'_>| read_link_access(root.get_access()?)
        ),
    }
}

endpoint_message! {
    /// Removes the link of a consumer and ends its turn.
    ContractUnlinkRequest => contract_unlink_request {
        consumer: ConsumerRef = (
            |root: &mut wire::contract_unlink_request::Builder<'_>, consumer: &ConsumerRef| -> Result<()> {
                write_consumer(root.reborrow().init_consumer(), consumer);
                Ok(())
            },
            |root: &wire::contract_unlink_request::Reader<'_>| read_consumer(root.get_consumer()?)
        ),
    }
}

endpoint_message! {
    /// Asks for a turn on an endpoint.
    WriteAcquireRequest => write_acquire_request {
        writer: WriterRef = (
            |root: &mut wire::write_acquire_request::Builder<'_>, writer: &WriterRef| -> Result<()> {
                write_consumer(root.reborrow().init_writer(), writer);
                Ok(())
            },
            |root: &wire::write_acquire_request::Reader<'_>| read_consumer(root.get_writer()?)
        ),
        /// Which attempt of this process on this endpoint this is.
        attempt: u64 = (
            |root: &mut wire::write_acquire_request::Builder<'_>, attempt: &u64| -> Result<()> {
                root.set_attempt(*attempt);
                Ok(())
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
            |root: &mut wire::write_release_request::Builder<'_>, writer: &WriterRef| -> Result<()> {
                write_consumer(root.reborrow().init_writer(), writer);
                Ok(())
            },
            |root: &wire::write_release_request::Reader<'_>| read_consumer(root.get_writer()?)
        ),
        attempt: u64 = (
            |root: &mut wire::write_release_request::Builder<'_>, attempt: &u64| -> Result<()> {
                root.set_attempt(*attempt);
                Ok(())
            },
            |root: &wire::write_release_request::Reader<'_>| -> Result<u64> {
                Ok(root.get_attempt())
            }
        ),
    }
}

endpoint_message! {
    /// Asks for the state of an endpoint.
    EndpointStateRequest => endpoint_state_request {}
}

endpoint_message! {
    /// One change of the state of one endpoint, as the `endpoint_states` topic
    /// carries it.
    EndpointStateChange => endpoint_state_change {
        state: EndpointState = (
            |root: &mut wire::endpoint_state_change::Builder<'_>, state: &EndpointState| {
                write_state(root.reborrow().init_state(), state)
            },
            |root: &wire::endpoint_state_change::Reader<'_>| read_state(root.get_state()?)
        ),
    }
}

endpoint_message! {
    /// Asks the daemon of a consumer whether the process runs and is bound to
    /// the endpoint.
    ConsumerLinkedRequest => consumer_linked_request {
        consumer: ConsumerRef = (
            |root: &mut wire::consumer_linked_request::Builder<'_>, consumer: &ConsumerRef| -> Result<()> {
                write_consumer(root.reborrow().init_consumer(), consumer);
                Ok(())
            },
            |root: &wire::consumer_linked_request::Reader<'_>| read_consumer(root.get_consumer()?)
        ),
    }
}

/// The success of a request that answers with nothing. A refusal is an error
/// reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkAck;

impl LinkAck {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        builder.init_root::<wire::link_ack::Builder<'_>>();
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        decode_message(data)?.get_root::<wire::link_ack::Reader<'_>>()?;
        Ok(Self)
    }
}

/// The answer to one attempt to acquire an endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteAcquireResponse {
    /// The state of the endpoint with the turn of the writer.
    Granted(EndpointState),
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
                Self::Granted(state) => write_state(root.init_granted(), state)?,
                Self::Held(writer) => write_consumer(root.init_held(), writer),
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
            Which::Held(writer) => Self::Held(read_consumer(writer?)?),
            Which::Refused(reason) => Self::Refused(required_text(reason?.to_str()?, "refused")?),
        })
    }
}

/// The state of the endpoint that an [`EndpointStateRequest`] names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointStateResponse(pub EndpointState);

impl EndpointStateResponse {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        write_state(builder.init_root::<wire::state::Builder<'_>>(), &self.0)?;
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
    /// One endpoint, or `None` for each of the instance. A slot that offers
    /// several endpoints stands for all of them.
    pub endpoint: Option<EndpointRef>,
}

impl WriteFreeRequest {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut root = builder.init_root::<wire::write_free_request::Builder<'_>>();
            root.set_instance_id(self.instance_id.as_str());
            root.set_endpoint(EndpointRef::to_wire(self.endpoint.as_ref()));
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let root = reader.get_root::<wire::write_free_request::Reader<'_>>()?;
        Ok(Self {
            instance_id: super::read_name(root.get_instance_id()?.to_str()?, "instance_id")?,
            endpoint: super::read_optional_endpoint(root.get_endpoint()?.to_str()?, "endpoint")?,
        })
    }
}

/// A writer that an operator removed from an endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreedWriter {
    /// The endpoint, by its name on the instance.
    pub endpoint: EndpointRef,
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
                entry.set_endpoint(freed.endpoint.to_string());
                write_consumer(entry.init_writer(), &freed.writer);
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
                    endpoint: read_endpoint_name(
                        entry.get_endpoint()?.to_str()?,
                        "freed.endpoint",
                    )?,
                    writer: read_consumer(entry.get_writer()?)?,
                    held: entry.get_held(),
                })
            })
            .collect::<Result<_>>()?;
        Ok(Self { freed })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConsumerLinkedResponse {
    pub linked: bool,
}

impl ConsumerLinkedResponse {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        builder
            .init_root::<wire::consumer_linked_response::Builder<'_>>()
            .set_linked(self.linked);
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let root = reader.get_root::<wire::consumer_linked_response::Reader<'_>>()?;
        Ok(Self {
            linked: root.get_linked(),
        })
    }
}

/// Asks a device whether it takes a writer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteAdmissionRequest {
    /// The endpoint, by its name on the device.
    pub endpoint: EndpointRef,
    pub writer: WriterRef,
    pub access: WriteAccess,
}

impl WriteAdmissionRequest {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut root = builder.init_root::<wire::write_admission_request::Builder<'_>>();
            root.set_endpoint(self.endpoint.to_string());
            write_consumer(root.reborrow().init_writer(), &self.writer);
            root.set_access(access_to_wire(self.access));
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let root = reader.get_root::<wire::write_admission_request::Reader<'_>>()?;
        Ok(Self {
            endpoint: read_endpoint_name(root.get_endpoint()?.to_str()?, "endpoint")?,
            writer: read_consumer(root.get_writer()?)?,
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

/// Replaces the state of one endpoint of a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointUpdateRequest {
    /// The endpoint, by its name on the device.
    pub endpoint: EndpointRef,
    pub state: EndpointState,
}

impl EndpointUpdateRequest {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut root = builder.init_root::<wire::endpoint_update_request::Builder<'_>>();
            root.set_endpoint(self.endpoint.to_string());
            write_state(root.reborrow().init_state(), &self.state)?;
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let root = reader.get_root::<wire::endpoint_update_request::Reader<'_>>()?;
        Ok(Self {
            endpoint: read_endpoint_name(root.get_endpoint()?.to_str()?, "endpoint")?,
            state: read_state(root.get_state()?)?,
        })
    }
}

/// The endpoints of one implementation slot that a device offers in one group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferedSlot {
    pub slot: Name,
    pub parts: Vec<Name>,
}

/// Offers a group of endpoints of the calling device: those of one robot copy,
/// or those of no copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointOfferRequest {
    /// Which group of the process this is, counted from 1.
    pub group: u64,
    pub copy: Option<Name>,
    pub slots: Vec<OfferedSlot>,
}

impl EndpointOfferRequest {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut root = builder.init_root::<wire::endpoint_offer_request::Builder<'_>>();
            root.set_group(self.group);
            root.set_copy(copy_to_wire(self.copy.as_ref()));
            let mut slots = root.init_slots(capnp_list_len(self.slots.len(), "slots")?);
            for (index, offered) in (0_u32..).zip(&self.slots) {
                let mut entry = slots.reborrow().get(index);
                entry.set_slot(offered.slot.as_str());
                let count = capnp_list_len(offered.parts.len(), "slots.parts")?;
                write_text_list(
                    entry.init_parts(count),
                    offered.parts.iter().map(Name::as_str),
                );
            }
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let root = reader.get_root::<wire::endpoint_offer_request::Reader<'_>>()?;
        let slots = root
            .get_slots()?
            .iter()
            .map(|entry| {
                Ok(OfferedSlot {
                    slot: super::read_name(entry.get_slot()?.to_str()?, "slots.slot")?,
                    parts: read_name_list(entry.get_parts()?, "slots.parts")?,
                })
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            group: root.get_group(),
            copy: super::read_optional_copy(root.get_copy()?.to_str()?, "copy")?,
            slots,
        })
    }
}

/// Withdraws the group of endpoints that the calling device offers for `copy`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointWithdrawRequest {
    pub group: u64,
    pub copy: Option<Name>,
}

impl EndpointWithdrawRequest {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut root = builder.init_root::<wire::endpoint_withdraw_request::Builder<'_>>();
            root.set_group(self.group);
            root.set_copy(copy_to_wire(self.copy.as_ref()));
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let root = reader.get_root::<wire::endpoint_withdraw_request::Reader<'_>>()?;
        Ok(Self {
            group: root.get_group(),
            copy: super::read_optional_copy(root.get_copy()?.to_str()?, "copy")?,
        })
    }
}

fn copy_to_wire(copy: Option<&Name>) -> &str {
    copy.map_or("", Name::as_str)
}

impl super::Wire for EndpointOfferRequest {
    type Root = wire::endpoint_offer_request::Owned;
}
impl super::Wire for EndpointWithdrawRequest {
    type Root = wire::endpoint_withdraw_request::Owned;
}
impl super::Wire for LinkAck {
    type Root = wire::link_ack::Owned;
}
impl super::Wire for WriteAcquireResponse {
    type Root = wire::write_acquire_response::Owned;
}
impl super::Wire for EndpointStateResponse {
    type Root = wire::state::Owned;
}
impl super::Wire for WriteFreeRequest {
    type Root = wire::write_free_request::Owned;
}
impl super::Wire for WriteFreeResponse {
    type Root = wire::write_free_response::Owned;
}
impl super::Wire for ConsumerLinkedResponse {
    type Root = wire::consumer_linked_response::Owned;
}
impl super::Wire for WriteAdmissionRequest {
    type Root = wire::write_admission_request::Owned;
}
impl super::Wire for WriteAdmissionResponse {
    type Root = wire::write_admission_response::Owned;
}
impl super::Wire for EndpointUpdateRequest {
    type Root = wire::endpoint_update_request::Owned;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding::decoding_error;

    fn endpoint() -> ContractEndpoint {
        ContractEndpoint::new(
            ProducerRef::new("cn-robot", "backbone_inst"),
            endpoint_name("drive"),
            ContractKey::new("drive_link", "v1"),
        )
    }

    fn endpoint_name(text: &str) -> EndpointRef {
        text.parse().expect("an endpoint name")
    }

    fn name(text: &str) -> Name {
        Name::new(text).expect("a name")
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

    fn state(turn: Option<WriteTurn>) -> EndpointState {
        EndpointState {
            epoch: 4,
            sequence: 9,
            group: 3,
            standing: Standing::Offered,
            linked: true,
            turn,
        }
    }

    fn held_state(access: WriteAccess) -> EndpointState {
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
        ContractLinkRequest,
        ContractUnlinkRequest,
        WriteAcquireRequest,
        WriteAcquireResponse,
        WriteReleaseRequest,
        EndpointStateRequest,
        EndpointStateResponse,
        EndpointStateChange,
        WriteFreeRequest,
        WriteFreeResponse,
        ConsumerLinkedRequest,
        ConsumerLinkedResponse,
        WriteAdmissionRequest,
        WriteAdmissionResponse,
        EndpointUpdateRequest,
        EndpointOfferRequest,
        EndpointWithdrawRequest,
        LinkAck,
    );

    fn decode_as<T: RoundTrip>(_: &T, bytes: &[u8]) -> T {
        T::read(bytes).expect("decode")
    }

    #[test]
    fn every_message_round_trips() {
        assert_round_trips!(
            LinkAck,
            ContractUnlinkRequest {
                endpoint: endpoint(),
                consumer: writer(),
            },
            ContractLinkRequest {
                endpoint: ContractEndpoint::new(
                    endpoint().device().instance(),
                    endpoint_name("rgb_cameras/alpha.wrist_left"),
                    endpoint().contract().clone(),
                ),
                consumer: writer(),
                access: LinkAccess::Read,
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
            EndpointStateRequest {
                endpoint: endpoint(),
            },
            EndpointStateResponse(state(None)),
            EndpointStateChange {
                endpoint: endpoint(),
                state: held_state(WriteAccess::OnDemand),
            },
            WriteFreeRequest {
                instance_id: Name::new("backbone_inst").unwrap(),
                endpoint: None,
            },
            WriteFreeRequest {
                instance_id: Name::new("backbone_inst").unwrap(),
                endpoint: Some(endpoint_name("rgb_cameras/alpha.wrist_left")),
            },
            WriteFreeResponse { freed: Vec::new() },
            WriteFreeResponse {
                freed: vec![FreedWriter {
                    endpoint: endpoint_name("drive"),
                    writer: writer(),
                    held: true,
                }],
            },
            ConsumerLinkedRequest {
                endpoint: endpoint(),
                consumer: writer(),
            },
            ConsumerLinkedResponse { linked: true },
            ConsumerLinkedResponse { linked: false },
            WriteAdmissionResponse(Ok(())),
            WriteAdmissionResponse(Err("the base charges".to_owned())),
            EndpointUpdateRequest {
                endpoint: endpoint_name("rgb_cameras/wrist_left"),
                state: state(None),
            },
            EndpointWithdrawRequest {
                group: 1,
                copy: None,
            },
            EndpointWithdrawRequest {
                group: 2,
                copy: Some(name("alpha")),
            },
        );
        for copy in [None, Some(name("alpha"))] {
            assert_round_trips!(EndpointOfferRequest {
                group: 7,
                copy,
                slots: vec![
                    OfferedSlot {
                        slot: name("rgb_cameras"),
                        parts: vec![name("wrist_left"), name("wrist_right")],
                    },
                    OfferedSlot {
                        slot: name("lidars"),
                        parts: Vec::new(),
                    },
                ],
            });
        }
        for standing in [
            Standing::Waiting,
            Standing::Offered,
            Standing::Missing {
                offered: vec![name("wrist_left")],
            },
            Standing::Missing {
                offered: Vec::new(),
            },
        ] {
            for linked in [false, true] {
                assert_round_trips!(EndpointStateResponse(EndpointState {
                    standing: standing.clone(),
                    linked,
                    ..state(None)
                }));
            }
        }
        for access in [WriteAccess::WhileLinked, WriteAccess::OnDemand] {
            assert_round_trips!(
                ContractLinkRequest {
                    endpoint: endpoint(),
                    consumer: writer(),
                    access: LinkAccess::Write(access),
                },
                EndpointStateResponse(held_state(access)),
                WriteAdmissionRequest {
                    endpoint: endpoint_name("drive"),
                    writer: writer(),
                    access,
                },
            );
        }
    }

    #[test]
    fn a_message_that_names_no_device_or_no_turn_is_refused() {
        let nameless = EndpointStateRequest {
            endpoint: ContractEndpoint::new(
                ProducerRef::new("cn-robot", ""),
                endpoint_name("drive"),
                endpoint().contract().clone(),
            ),
        };
        EndpointStateRequest::decode(&nameless.encode().unwrap()).expect_err("no instance id");

        let mut builder = Builder::new_default();
        {
            let mut address = builder
                .init_root::<wire::endpoint_state_request::Builder<'_>>()
                .init_endpoint();
            address.set_core_node("cn-robot");
            address.set_instance_id("backbone_inst");
            write_contract(address.init_contract(), endpoint().contract());
        }
        let bytes = encode_message(&builder).unwrap();
        let error = decoding_error(EndpointStateRequest::decode(&bytes));
        assert!(error.contains("endpoint name"), "{error}");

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
