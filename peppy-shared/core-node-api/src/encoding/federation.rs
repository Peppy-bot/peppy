//! Encoding types for the daemon-to-daemon federated-launch messages.
//!
//! See `schemas/federation.capnp` for why the reservation exchange and the
//! relationship notifications have deliberately different guarantees: the
//! former is coordinator-driven and must be exact, the latter is best-effort
//! and idempotent.

use capnp::message::Builder;
use config::runtime::{
    BoundMember, BoundProducers, CopyTag, EndpointRef, Name, ProducerRef, first_duplicate,
};

use crate::federation_capnp;
use crate::{Payload, Result};

use crate::encoding::{
    capnp_list_len, decode_message, encode_message, read_name, read_name_list,
    read_optional_endpoint, read_text_list, required_text, required_text_list, write_text_list,
};

/// Reserves one participant for one launch, carrying the pins for every
/// deployment placed on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticipantReserveRequest {
    pub launch_id: String,
    /// The coordinator driving the launch. The participant watches this core
    /// node's presence for as long as it holds the reservation.
    pub coordinator_core_node: String,
    /// JSON5-encoded `DeploymentPins`, one per deployment placed on this
    /// participant: the root node's pin plus the pin of every transitive
    /// node dependency and every contract document in its
    /// closure. Opaque here: the pin model lives in peppy, whose serde
    /// decoding is the validation, and this crate has no business
    /// re-deriving it.
    pub deployment_pins_json5: Vec<String>,
    /// The OCI repository of a `peppy stack build --publish`, which the
    /// participant checks that it can push to with its own credentials
    /// before any build. `None` for any other launch.
    pub publish_repository: Option<crate::encoding::OciRepository>,
}

impl ParticipantReserveRequest {
    pub fn new(launch_id: impl Into<String>, coordinator_core_node: impl Into<String>) -> Self {
        Self {
            launch_id: launch_id.into(),
            coordinator_core_node: coordinator_core_node.into(),
            deployment_pins_json5: Vec::new(),
            publish_repository: None,
        }
    }

    #[must_use]
    pub fn with_deployment_pins(mut self, pins: Vec<String>) -> Self {
        self.deployment_pins_json5 = pins;
        self
    }

    #[must_use]
    pub fn with_publish_repository(
        mut self,
        repository: Option<crate::encoding::OciRepository>,
    ) -> Self {
        self.publish_repository = repository;
        self
    }

    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut request =
                builder.init_root::<federation_capnp::participant_reserve_request::Builder<'_>>();
            request.set_launch_id(&self.launch_id);
            request.set_coordinator_core_node(&self.coordinator_core_node);
            let count = capnp_list_len(
                self.deployment_pins_json5.len(),
                "ParticipantReserveRequest.deployment_pins_json5",
            )?;
            write_text_list(
                request.reborrow().init_deployment_pins_json5(count),
                &self.deployment_pins_json5,
            );
            if let Some(repository) = &self.publish_repository {
                request.set_publish_repository(repository.to_string());
            }
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let request =
            reader.get_root::<federation_capnp::participant_reserve_request::Reader<'_>>()?;

        Ok(Self {
            launch_id: required_text(request.get_launch_id()?.to_str()?, "launch_id")?,
            coordinator_core_node: required_text(
                request.get_coordinator_core_node()?.to_str()?,
                "coordinator_core_node",
            )?,
            deployment_pins_json5: read_text_list(request.get_deployment_pins_json5()?)?,
            publish_repository: match request.get_publish_repository()?.to_str()? {
                "" => None,
                url => Some(
                    crate::encoding::OciRepository::parse(url)
                        .map_err(|e| crate::Error::Decoding(e.to_string()))?,
                ),
            },
        })
    }
}

/// The reply of a participant that took the reservation. A participant that
/// refuses gives an error reply, with a failure kind and a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticipantReserveResponse {
    /// The participant's peppy version, so a mixed-version federation is
    /// refused before any stack is touched. Same string the info service
    /// reports: one source of truth for "what version is that daemon".
    pub peppy_version: String,
    /// The participant's root entity instance id, folded into the
    /// coordinator's global instance-id uniqueness check.
    pub root_instance_id: String,
}

impl ParticipantReserveResponse {
    pub fn new(peppy_version: impl Into<String>, root_instance_id: impl Into<String>) -> Self {
        Self {
            peppy_version: peppy_version.into(),
            root_instance_id: root_instance_id.into(),
        }
    }

    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut response =
                builder.init_root::<federation_capnp::participant_reserve_response::Builder<'_>>();
            response.set_peppy_version(&self.peppy_version);
            response.set_root_instance_id(&self.root_instance_id);
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let response =
            reader.get_root::<federation_capnp::participant_reserve_response::Reader<'_>>()?;

        Ok(Self {
            peppy_version: response.get_peppy_version()?.to_str()?.to_owned(),
            root_instance_id: response.get_root_instance_id()?.to_str()?.to_owned(),
        })
    }
}

/// Commits a reserved participant to replacing its stack slice, and hands it
/// the container bind sources that slice will need.
///
/// The destructive half of the exchange, deliberately split from the
/// reservation: reserving happens before the coordinator knows whether every
/// participant will accept, so folding a teardown into it would replace a
/// stack on one machine for a launch another is about to refuse.
///
/// [`Self::mount_sources`] rides along because this is the one moment the
/// participant's slice is empty; see the schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticipantSliceBeginRequest {
    pub launch_id: String,
    pub mount_sources: Vec<String>,
    /// `true` adds to a slice of the same launch the participant already
    /// holds; `false` replaces whatever slice it holds.
    pub append: bool,
}

impl ParticipantSliceBeginRequest {
    pub fn new(launch_id: impl Into<String>, mount_sources: Vec<String>) -> Self {
        Self {
            launch_id: launch_id.into(),
            mount_sources,
            append: false,
        }
    }

    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut request = builder
                .init_root::<federation_capnp::participant_slice_begin_request::Builder<'_>>();
            request.set_launch_id(&self.launch_id);
            request.set_append(self.append);
            let count = capnp_list_len(
                self.mount_sources.len(),
                "ParticipantSliceBeginRequest.mount_sources",
            )?;
            write_text_list(request.init_mount_sources(count), &self.mount_sources);
        }
        encode_message(&builder)
    }

    /// An empty launch id is refused: the exchange acts on exactly one launch,
    /// and a defaulted id names none. An empty mount source is refused one
    /// level down, for the same reason: it names no host path, and the
    /// participant would resolve it against its own working directory.
    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let request =
            reader.get_root::<federation_capnp::participant_slice_begin_request::Reader<'_>>()?;
        Ok(Self {
            launch_id: required_text(request.get_launch_id()?.to_str()?, "launch_id")?,
            mount_sources: required_text_list(
                read_text_list(request.get_mount_sources()?)?,
                "mount_sources",
            )?,
            append: request.get_append(),
        })
    }
}

/// The reply of a participant that began its slice: the bind sources it had
/// to create to honour it. A participant that refuses gives an error reply,
/// with a failure kind and a message.
///
/// [`Self::auto_created_mount_sources`] is what the coordinator turns back into
/// the warning an operator would have seen had the instance run on their own
/// machine; see the schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticipantSliceBeginResponse {
    pub auto_created_mount_sources: Vec<String>,
}

impl ParticipantSliceBeginResponse {
    pub fn new(auto_created_mount_sources: Vec<String>) -> Self {
        Self {
            auto_created_mount_sources,
        }
    }

    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut response = builder
                .init_root::<federation_capnp::participant_slice_begin_response::Builder<'_>>();
            let count = capnp_list_len(
                self.auto_created_mount_sources.len(),
                "ParticipantSliceBeginResponse.auto_created_mount_sources",
            )?;
            write_text_list(
                response.reborrow().init_auto_created_mount_sources(count),
                &self.auto_created_mount_sources,
            );
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let response =
            reader.get_root::<federation_capnp::participant_slice_begin_response::Reader<'_>>()?;
        Ok(Self {
            auto_created_mount_sources: required_text_list(
                read_text_list(response.get_auto_created_mount_sources()?)?,
                "auto_created_mount_sources",
            )?,
        })
    }
}

/// The instances one removal names: at least one, each once, in the order
/// they started. The receiver stops them the last first, and skips an id it
/// no longer holds, so a removal that stopped part of them can be sent
/// again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedInstances(Vec<Name>);

impl RemovedInstances {
    pub fn as_slice(&self) -> &[Name] {
        &self.0
    }
}

/// Why a list of instance ids is not a removal.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RemovedInstancesError {
    #[error("a removal names at least one instance")]
    Empty,
    #[error("a removal names `{0}` twice")]
    Repeated(Name),
}

/// The single construction gate: an empty or repeating list cannot exist,
/// decoded or built.
impl TryFrom<Vec<Name>> for RemovedInstances {
    type Error = RemovedInstancesError;

    fn try_from(ids: Vec<Name>) -> std::result::Result<Self, RemovedInstancesError> {
        if ids.is_empty() {
            return Err(RemovedInstancesError::Empty);
        }
        if let Some(repeated) = first_duplicate(&ids) {
            return Err(RemovedInstancesError::Repeated(repeated.clone()));
        }
        Ok(Self(ids))
    }
}

/// Idempotent instance cleanup, authorized by both the reservation and slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticipantInstancesRemoveRequest {
    pub launch_id: String,
    pub instance_ids: RemovedInstances,
}

impl ParticipantInstancesRemoveRequest {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        let mut request = builder
            .init_root::<federation_capnp::participant_instances_remove_request::Builder<'_>>();
        request.set_launch_id(&self.launch_id);
        let instance_ids = self.instance_ids.as_slice();
        let count = capnp_list_len(instance_ids.len(), "instance_ids")?;
        write_text_list(request.init_instance_ids(count), instance_ids);
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let request = reader
            .get_root::<federation_capnp::participant_instances_remove_request::Reader<'_>>()?;
        Ok(Self {
            launch_id: required_text(request.get_launch_id()?.to_str()?, "launch_id")?,
            instance_ids: RemovedInstances::try_from(read_name_list(
                request.get_instance_ids()?,
                "instance_ids",
            )?)
            .map_err(|error| crate::Error::Decoding(format!("`instance_ids`: {error}")))?,
        })
    }
}

impl crate::encoding::Wire for ParticipantInstancesRemoveRequest {
    type Root = federation_capnp::participant_instances_remove_request::Owned;
}

/// Replaces set slots of instances a participant runs in a reserved launch's
/// slice, each with the whole member set it holds from now on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticipantSetsUpdateRequest {
    pub launch_id: String,
    pub sets: Vec<SlotSet>,
}

/// One instance's slot and the set it holds from now on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotSet {
    pub instance_id: Name,
    pub link_id: String,
    /// The slot's members, in plan order.
    pub producers: BoundProducers,
}

impl ParticipantSetsUpdateRequest {
    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut request = builder
                .init_root::<federation_capnp::participant_sets_update_request::Builder<'_>>();
            request.set_launch_id(&self.launch_id);
            let mut sets = request.init_sets(capnp_list_len(self.sets.len(), "sets")?);
            for (index, set) in (0_u32..).zip(self.sets.iter()) {
                write_slot_set(sets.reborrow().get(index), set)?;
            }
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let request =
            reader.get_root::<federation_capnp::participant_sets_update_request::Reader<'_>>()?;
        let sets = request
            .get_sets()?
            .iter()
            .map(read_slot_set)
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            launch_id: required_text(request.get_launch_id()?.to_str()?, "launch_id")?,
            sets,
        })
    }
}

impl crate::encoding::Wire for ParticipantSetsUpdateRequest {
    type Root = federation_capnp::participant_sets_update_request::Owned;
}

/// Writes one set slot and its members into an initialized `SlotSet` builder.
fn write_slot_set(mut wire: federation_capnp::slot_set::Builder<'_>, set: &SlotSet) -> Result<()> {
    wire.set_instance_id(set.instance_id.as_str());
    wire.set_link_id(&set.link_id);
    let mut list = wire.init_producers(capnp_list_len(set.producers.len(), "producers")?);
    for (index, member) in (0_u32..).zip(set.producers.iter()) {
        write_bound_member(list.reborrow().get(index), member);
    }
    Ok(())
}

/// Inverse of [`write_slot_set`]. A set that repeats a member is refused.
fn read_slot_set(wire: federation_capnp::slot_set::Reader<'_>) -> Result<SlotSet> {
    let link_id = required_text(wire.get_link_id()?.to_str()?, "sets.link_id")?;
    let members = wire
        .get_producers()?
        .iter()
        .map(read_bound_member)
        .collect::<Result<Vec<_>>>()?;
    let producers = BoundProducers::try_from(members)
        .map_err(|error| crate::Error::Decoding(format!("slot `{link_id}`: {error}")))?;
    Ok(SlotSet {
        instance_id: read_name(wire.get_instance_id()?.to_str()?, "sets.instance_id")?,
        link_id,
        producers,
    })
}

/// The reply of a federation exchange that the receiver did:
/// `participant_release`, `participant_instances_remove` and
/// `participant_sets_update`. Carries no fields: delivery of the reply is the
/// acknowledgement. A receiver that does not do it gives an error reply, with
/// a failure kind and a message; see the schema for what each kind tells the
/// sender.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FederationAck;

impl FederationAck {
    pub fn new() -> Self {
        Self
    }

    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        builder.init_root::<federation_capnp::federation_ack::Builder<'_>>();
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        reader.get_root::<federation_capnp::federation_ack::Reader<'_>>()?;
        Ok(Self)
    }
}

/// Writes a [`ProducerRef`] into an initialized `InstanceAddress` builder.
///
/// The federation twin of `node::run`'s helper of the same name: the two
/// schemas declare the struct separately because each `.capnp` is compiled on
/// its own, but both decode to one [`ProducerRef`].
fn write_instance_address(
    mut address: federation_capnp::instance_address::Builder<'_>,
    producer: &ProducerRef,
) {
    address.set_core_node(&producer.core_node);
    address.set_instance_id(&producer.instance_id);
    address.set_endpoint(EndpointRef::to_wire(producer.endpoint.as_ref()));
}

/// Writes one member of a producer-binding slot into an initialized
/// `BoundMember` builder; a member outside any copy writes an empty copy and
/// an empty id in it.
fn write_bound_member(
    mut member: federation_capnp::bound_member::Builder<'_>,
    bound: &BoundMember,
) {
    write_instance_address(member.reborrow().init_producer(), &bound.producer);
    let (copy, instance_id_in_copy) = CopyTag::to_wire(bound.copy.as_ref());
    member.set_copy(copy);
    member.set_instance_id_in_copy(instance_id_in_copy);
}

/// Inverse of [`write_bound_member`]. Two empty texts are a member outside
/// any copy, and half a tag is refused.
fn read_bound_member(member: federation_capnp::bound_member::Reader<'_>) -> Result<BoundMember> {
    Ok(BoundMember {
        producer: read_instance_address(member.get_producer()?, "sets.producers")?,
        copy: CopyTag::from_wire(
            member.get_copy()?.to_str()?,
            member.get_instance_id_in_copy()?.to_str()?,
        )
        .map_err(|e| crate::Error::Decoding(format!("`sets.producers.copy`: {e}")))?,
    })
}

/// Inverse of [`write_instance_address`]. The core node and the instance id are
/// required: an address missing either one names no instance in particular.
fn read_instance_address(
    address: federation_capnp::instance_address::Reader<'_>,
    field: &str,
) -> Result<ProducerRef> {
    let instance = ProducerRef::new(
        required_text(
            address.get_core_node()?.to_str()?,
            &format!("{field}.core_node"),
        )?,
        required_text(
            address.get_instance_id()?.to_str()?,
            &format!("{field}.instance_id"),
        )?,
    );
    let endpoint = read_optional_endpoint(
        address.get_endpoint()?.to_str()?,
        &format!("{field}.endpoint"),
    )?;
    Ok(instance.with_endpoint(endpoint))
}

/// Releases a reservation. Idempotent: releasing one that is not held
/// succeeds, because a coordinator unwinding a failed preflight cannot always
/// know which participants actually acked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticipantReleaseRequest {
    pub launch_id: String,
}

impl ParticipantReleaseRequest {
    pub fn new(launch_id: impl Into<String>) -> Self {
        Self {
            launch_id: launch_id.into(),
        }
    }

    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            builder
                .init_root::<federation_capnp::launch_scoped_request::Builder<'_>>()
                .set_launch_id(&self.launch_id);
        }
        encode_message(&builder)
    }

    /// An empty launch id is refused: the exchange acts on exactly one launch,
    /// and a defaulted id names none.
    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        let request = reader.get_root::<federation_capnp::launch_scoped_request::Reader<'_>>()?;
        Ok(Self {
            launch_id: required_text(request.get_launch_id()?.to_str()?, "launch_id")?,
        })
    }
}

/// What happened to an instance, as reported by the daemon that owns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelationshipEvent {
    /// A process of it reached Running.
    ReachedRunning,
    /// Its process ended: it exited on its own, or it was stopped on purpose.
    Ended,
}

/// Best-effort, idempotent notification from the daemon that owns an instance
/// to a daemon that watches it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationshipNotification {
    /// The instance whose lifecycle moved, and the daemon that owns it. Two
    /// daemons can host same-named instances, so the pair is the identity.
    pub instance: ProducerRef,
    pub event: RelationshipEvent,
}

impl RelationshipNotification {
    pub fn new(
        instance_id: impl Into<String>,
        core_node: impl Into<String>,
        event: RelationshipEvent,
    ) -> Self {
        Self {
            instance: ProducerRef::new(core_node, instance_id),
            event,
        }
    }

    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            let mut notification =
                builder.init_root::<federation_capnp::relationship_notification::Builder<'_>>();
            let mut event = notification.reborrow().init_event();
            match self.event {
                RelationshipEvent::ReachedRunning => event.set_reached_running(()),
                RelationshipEvent::Ended => event.set_ended(()),
            }
            write_instance_address(notification.init_instance(), &self.instance);
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        use federation_capnp::relationship_notification::event::Which;

        let reader = decode_message(data)?;
        let notification =
            reader.get_root::<federation_capnp::relationship_notification::Reader<'_>>()?;

        let event = match notification.get_event().which()? {
            Which::ReachedRunning(()) => RelationshipEvent::ReachedRunning,
            Which::Ended(()) => RelationshipEvent::Ended,
        };

        Ok(Self {
            instance: read_instance_address(notification.get_instance()?, "instance")?,
            event,
        })
    }
}

/// Carries no fields: the notification is best-effort and the receiver simply
/// converges on what it is told, so a well-formed reply is itself the ack,
/// the same contract [`HealthRequest`](crate::encoding::HealthRequest) uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RelationshipNotificationAck;

impl RelationshipNotificationAck {
    pub fn new() -> Self {
        Self
    }

    pub fn encode(&self) -> Result<Payload> {
        let mut builder = Builder::new_default();
        {
            builder.init_root::<federation_capnp::relationship_notification_ack::Builder<'_>>();
        }
        encode_message(&builder)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let reader = decode_message(data)?;
        // Validate the framing decodes as the ack; the struct is empty, so
        // there is nothing else to read back.
        reader.get_root::<federation_capnp::relationship_notification_ack::Reader<'_>>()?;
        Ok(Self)
    }
}

impl crate::encoding::Wire for ParticipantReserveRequest {
    type Root = federation_capnp::participant_reserve_request::Owned;
}

impl crate::encoding::Wire for ParticipantReserveResponse {
    type Root = federation_capnp::participant_reserve_response::Owned;
}

impl crate::encoding::Wire for ParticipantSliceBeginRequest {
    type Root = federation_capnp::participant_slice_begin_request::Owned;
}

impl crate::encoding::Wire for ParticipantSliceBeginResponse {
    type Root = federation_capnp::participant_slice_begin_response::Owned;
}

impl crate::encoding::Wire for ParticipantReleaseRequest {
    type Root = federation_capnp::launch_scoped_request::Owned;
}

impl crate::encoding::Wire for FederationAck {
    type Root = federation_capnp::federation_ack::Owned;
}

impl crate::encoding::Wire for RelationshipNotification {
    type Root = federation_capnp::relationship_notification::Owned;
}

impl crate::encoding::Wire for RelationshipNotificationAck {
    type Root = federation_capnp::relationship_notification_ack::Owned;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tag a launch stamps on an instance of a copy: the copy's name and
    /// the id its fragment wrote.
    fn copy_tag(name: &str, instance_id: &str) -> CopyTag {
        CopyTag {
            name: Name::new(name).expect("a copy name"),
            instance_id: Name::new(instance_id).expect("an instance id"),
        }
    }

    #[test]
    fn sets_update_round_trips_sets_in_plan_order() {
        let request = ParticipantSetsUpdateRequest {
            launch_id: "launch-abc123".into(),
            sets: vec![
                SlotSet {
                    instance_id: Name::new("planner_inst").unwrap(),
                    link_id: "robots".into(),
                    producers: BoundProducers::try_from(vec![
                        BoundMember {
                            producer: ProducerRef::new("cn-robot", "bravo_arm_inst"),
                            copy: Some(copy_tag("bravo", "arm_inst")),
                        },
                        BoundMember {
                            producer: ProducerRef::new("cn-cloud", "alpha_arm_inst")
                                .at("arms/alpha.left".parse().unwrap()),
                            copy: Some(copy_tag("alpha", "arm_inst")),
                        },
                        BoundMember::from(ProducerRef::new("cn-robot", "fixed_arm_inst")),
                    ])
                    .unwrap(),
                },
                // What removing the last copy delivers to a `zero_or_more`
                // consumer slot.
                SlotSet {
                    instance_id: Name::new("planner_inst").unwrap(),
                    link_id: "cameras".into(),
                    producers: BoundProducers::default(),
                },
            ],
        };
        assert_eq!(
            ParticipantSetsUpdateRequest::decode(&request.encode().unwrap()).unwrap(),
            request
        );
    }

    /// Half a copy tag never leaves an encoder, so the decoder is the only
    /// gate: a copy with no id inside it, and an id inside no copy.
    #[test]
    fn sets_update_refuses_half_a_copy_tag() {
        for (copy, instance_id_in_copy) in [("alpha", ""), ("", "arm_inst")] {
            let mut builder = Builder::new_default();
            {
                let mut request = builder
                    .init_root::<federation_capnp::participant_sets_update_request::Builder<'_>>();
                request.set_launch_id("launch-abc123");
                let mut set = request.init_sets(1).get(0);
                set.set_instance_id("planner_inst");
                set.set_link_id("robots");
                let mut member = set.init_producers(1).get(0);
                member.set_copy(copy);
                member.set_instance_id_in_copy(instance_id_in_copy);
                let mut address = member.init_producer();
                address.set_core_node("cn-robot");
                address.set_instance_id("alpha_arm_inst");
            }
            let error = ParticipantSetsUpdateRequest::decode(&encode_message(&builder).unwrap())
                .expect_err("half a copy tag is refused");
            assert!(
                error.to_string().contains("Copy tag"),
                "copy `{copy}`, id in copy `{instance_id_in_copy}`: {error}"
            );
        }
    }

    #[test]
    fn sets_update_refuses_a_repeated_producer_and_an_unplaced_member() {
        for (core_node, repeated) in [("cn-robot", true), ("", false)] {
            let mut builder = Builder::new_default();
            {
                let mut request = builder
                    .init_root::<federation_capnp::participant_sets_update_request::Builder<'_>>();
                request.set_launch_id("launch-abc123");
                let mut set = request.init_sets(1).get(0);
                set.set_instance_id("planner_inst");
                set.set_link_id("robots");
                let count = if repeated { 2 } else { 1 };
                let mut list = set.init_producers(count);
                for index in 0..count {
                    let mut address = list.reborrow().get(index).init_producer();
                    address.set_core_node(core_node);
                    address.set_instance_id("alpha_arm_inst");
                }
            }
            assert!(
                ParticipantSetsUpdateRequest::decode(&encode_message(&builder).unwrap()).is_err(),
                "core_node `{core_node}`, repeated {repeated}"
            );
        }
    }

    #[test]
    fn reserve_request_round_trips() {
        let request = ParticipantReserveRequest::new("launch-abc123", "cn-robot-7")
            .with_deployment_pins(vec![
                r#"{root:{kind:"node",name:"deliberative_planner",tag:"v1"},closure:[]}"#
                    .to_owned(),
                r#"{root:{kind:"node",name:"episode_recorder",tag:"v1"},closure:[]}"#.to_owned(),
            ]);
        let payload = request.encode().expect("encode");
        assert_eq!(
            ParticipantReserveRequest::decode(payload.as_ref()).expect("decode"),
            request
        );
    }

    #[test]
    fn reserve_request_round_trips_its_publish_repository() {
        let repository =
            crate::encoding::OciRepository::parse("oci://ghcr.io/acme/peppy-nodes").unwrap();
        let request = ParticipantReserveRequest::new("launch-abc123", "cn-robot-7")
            .with_publish_repository(Some(repository.clone()));
        let decoded =
            ParticipantReserveRequest::decode(&request.encode().expect("encode")).expect("decode");
        assert_eq!(decoded.publish_repository, Some(repository));
        assert_eq!(decoded, request);
        let plain = ParticipantReserveRequest::new("launch-abc123", "cn-robot-7");
        let decoded =
            ParticipantReserveRequest::decode(&plain.encode().expect("encode")).expect("decode");
        assert_eq!(decoded.publish_repository, None);
    }

    #[test]
    fn reserve_request_round_trips_with_no_deployments() {
        let request = ParticipantReserveRequest::new("launch-abc123", "cn-robot-7");
        let payload = request.encode().expect("encode");
        let decoded = ParticipantReserveRequest::decode(payload.as_ref()).expect("decode");
        assert_eq!(decoded, request);
        assert!(decoded.deployment_pins_json5.is_empty());
    }

    #[test]
    fn reserve_request_decode_rejects_missing_identity() {
        for (launch_id, coordinator, expected) in [
            ("", "cn-robot-7", "launch_id"),
            ("launch-abc123", "", "coordinator_core_node"),
        ] {
            let request = ParticipantReserveRequest::new(launch_id, coordinator);
            let payload = request.encode().expect("encode");
            let error = ParticipantReserveRequest::decode(payload.as_ref())
                .expect_err("missing identity must fail");
            assert!(error.to_string().contains(expected), "got: {error}");
        }
    }

    #[test]
    fn reserve_response_round_trips() {
        let response = ParticipantReserveResponse::new("v0.20.0-3-g8c7cbaa7", "core_node_gen_1");
        let payload = response.encode().expect("encode");
        let decoded = ParticipantReserveResponse::decode(payload.as_ref()).expect("decode");
        assert_eq!(decoded, response);
        assert_eq!(decoded.peppy_version, "v0.20.0-3-g8c7cbaa7");
        assert_eq!(decoded.root_instance_id, "core_node_gen_1");
    }

    #[test]
    fn release_round_trips() {
        let request = ParticipantReleaseRequest::new("launch-abc123");
        let payload = request.encode().expect("encode");
        assert_eq!(
            ParticipantReleaseRequest::decode(payload.as_ref()).expect("decode"),
            request
        );
    }

    #[test]
    fn slice_begin_round_trips_with_mount_sources() {
        let request = ParticipantSliceBeginRequest::new(
            "launch-abc123",
            vec![
                "/tmp/video_reconstruction".to_owned(),
                "/data/episodes".to_owned(),
            ],
        );
        let payload = request.encode().expect("encode");
        let decoded = ParticipantSliceBeginRequest::decode(payload.as_ref()).expect("decode");
        assert_eq!(decoded, request);
        assert_eq!(decoded.mount_sources.len(), 2);
        assert_eq!(decoded.mount_sources[1], "/data/episodes");
    }

    /// A slice with no container node binds nothing, which is not the same
    /// shape of message as one that failed to say what it binds.
    #[test]
    fn slice_begin_round_trips_with_no_mount_sources() {
        let request = ParticipantSliceBeginRequest::new("launch-abc123", Vec::new());
        let payload = request.encode().expect("encode");
        let decoded = ParticipantSliceBeginRequest::decode(payload.as_ref()).expect("decode");
        assert_eq!(decoded, request);
        assert!(decoded.mount_sources.is_empty());
    }

    /// A defaulted entry names no host path. Accepting one would have the
    /// participant create a directory for the empty string.
    #[test]
    fn slice_begin_decode_rejects_an_empty_mount_source() {
        let request = ParticipantSliceBeginRequest::new(
            "launch-abc123",
            vec![String::new(), "/ok".to_owned()],
        );
        let payload = request.encode().expect("encode");
        let error = ParticipantSliceBeginRequest::decode(payload.as_ref())
            .expect_err("an empty mount source must fail");
        assert!(
            error.to_string().contains("mount_sources[0]"),
            "got: {error}"
        );
    }

    #[test]
    fn slice_begin_response_round_trips() {
        for response in [
            ParticipantSliceBeginResponse::new(vec!["/tmp/video_reconstruction".to_owned()]),
            ParticipantSliceBeginResponse::new(Vec::new()),
        ] {
            let payload = response.encode().expect("encode");
            assert_eq!(
                ParticipantSliceBeginResponse::decode(payload.as_ref()).expect("decode"),
                response
            );
        }
    }

    #[test]
    fn ack_round_trips() {
        let payload = FederationAck::new().encode().expect("encode");
        assert_eq!(
            FederationAck::decode(payload.as_ref()).expect("decode"),
            FederationAck
        );
    }

    /// The destructive step must never act on a defaulted launch id: that is
    /// how a machine would get its stack replaced on behalf of nobody.
    #[test]
    fn slice_begin_decode_rejects_empty_launch_id() {
        let payload = ParticipantSliceBeginRequest::new("", Vec::new())
            .encode()
            .expect("encode");
        let error = ParticipantSliceBeginRequest::decode(payload.as_ref())
            .expect_err("empty launch id must fail");
        assert!(error.to_string().contains("launch_id"), "got: {error}");
    }

    #[test]
    fn slice_begin_round_trips_append_mode() {
        for append in [false, true] {
            let request = ParticipantSliceBeginRequest {
                append,
                ..ParticipantSliceBeginRequest::new("launch-abc123", Vec::new())
            };
            assert_eq!(
                ParticipantSliceBeginRequest::decode(&request.encode().unwrap()).unwrap(),
                request
            );
        }
    }

    #[test]
    fn instance_removal_round_trips() {
        let request = ParticipantInstancesRemoveRequest {
            launch_id: "launch-abc123".into(),
            instance_ids: RemovedInstances::try_from(
                ["alpha_backbone_inst", "alpha_commander_inst"]
                    .into_iter()
                    .map(|id| Name::new(id).unwrap())
                    .collect::<Vec<_>>(),
            )
            .unwrap(),
        };
        assert_eq!(
            ParticipantInstancesRemoveRequest::decode(&request.encode().unwrap()).unwrap(),
            request
        );
    }

    #[test]
    fn instance_removal_rejects_missing_identity_and_invalid_targets() {
        for (launch, names) in [
            ("", vec!["alpha_backbone_inst"]),
            ("launch-abc123", vec![]),
            ("launch-abc123", vec!["alpha_inst", "alpha_inst"]),
            ("launch-abc123", vec!["bad/name"]),
        ] {
            let mut message = Builder::new_default();
            let mut request = message
                .init_root::<federation_capnp::participant_instances_remove_request::Builder<'_>>(
            );
            request.set_launch_id(launch);
            let mut ids = request.init_instance_ids(u32::try_from(names.len()).unwrap());
            for (index, name) in (0_u32..).zip(names.iter()) {
                ids.set(index, name);
            }
            assert!(
                ParticipantInstancesRemoveRequest::decode(&encode_message(&message).unwrap())
                    .is_err(),
                "accepted launch {launch:?}, instances {names:?}"
            );
        }
    }

    #[test]
    fn release_request_decode_rejects_empty_launch_id() {
        let payload = ParticipantReleaseRequest::new("").encode().expect("encode");
        let error = ParticipantReleaseRequest::decode(payload.as_ref())
            .expect_err("empty launch id must fail");
        assert!(error.to_string().contains("launch_id"), "got: {error}");
    }

    #[test]
    fn relationship_notification_round_trips_every_event() {
        for event in [RelationshipEvent::ReachedRunning, RelationshipEvent::Ended] {
            let notification = RelationshipNotification::new("reflex_inst", "cn-robot-7", event);
            let payload = notification.encode().expect("encode");
            let decoded = RelationshipNotification::decode(payload.as_ref()).expect("decode");
            assert_eq!(decoded, notification);
            assert_eq!(decoded.event, event);
        }
    }

    /// A notification names the instance AND the daemon that owns it: two
    /// daemons can host same-named instances, so the pair is the identity.
    #[test]
    fn relationship_notification_decode_rejects_a_partial_address() {
        for (instance_id, core_node, expected) in [
            ("", "cn-robot-7", "instance_id"),
            ("reflex_inst", "", "core_node"),
        ] {
            let notification =
                RelationshipNotification::new(instance_id, core_node, RelationshipEvent::Ended);
            let payload = notification.encode().expect("encode");
            let error = RelationshipNotification::decode(payload.as_ref())
                .expect_err("partial address must fail");
            assert!(error.to_string().contains(expected), "got: {error}");
        }
    }

    #[test]
    fn relationship_ack_round_trips() {
        let ack = RelationshipNotificationAck::new();
        let payload = ack.encode().expect("encode");
        assert_eq!(
            RelationshipNotificationAck::decode(payload.as_ref()).expect("decode"),
            ack
        );
    }

    #[test]
    fn decode_rejects_malformed_bytes() {
        ParticipantReserveRequest::decode(b"not capnp").unwrap_err();
        ParticipantReserveResponse::decode(b"not capnp").unwrap_err();
        ParticipantReleaseRequest::decode(b"not capnp").unwrap_err();
        FederationAck::decode(b"not capnp").unwrap_err();
        RelationshipNotification::decode(b"not capnp").unwrap_err();
        RelationshipNotificationAck::decode(b"not capnp").unwrap_err();
    }
}
