//! Framework `binding_update` service: the daemon's live delivery channel for
//! the producers of a producer set slot. Each delivery carries the ABSOLUTE
//! state of one slot, keyed by the node's own slot `link_id`. The service is
//! registered pre-setup, because user code may block in `setup_fn` forever and
//! delivery must not depend on it. It is daemon-only: a caller whose
//! `core_node` is not this node's own daemon is rejected before slot state is
//! touched. It is also sequence-gated and idempotent, so a delayed retry can
//! never roll a slot back: a strictly smaller sequence is stale, an equal one
//! asserts the state the slot already holds, and a larger one supersedes.
//! Every refusal is an error reply with the failure kind `rejected`.
//!
//! The service receives the channels of the set slots (`one_or_more`,
//! `zero_or_more`) alone, so an update naming a `one` or `zero_or_one` slot is
//! refused as an unknown slot, and a scalar slot holds the set its deployment
//! bound at launch for the node's lifetime.

use crate::encoding::binding_update::{BindingUpdateRequest, BindingUpdateResponse};
use crate::messaging::{
    BINDING_UPDATE_SERVICE, BoundSetState, Failure, SenderTarget, ServiceAnswer,
    ServiceRequestContext,
};
use crate::runtime::TaskHandle;
use crate::services::{own_daemon_only, refusal};
use crate::{MessengerHandle, PeppyError, PeppyResult, ServiceMessenger};
use config::failure_kind::PeppyFailureKind;
use config::node::Cardinality;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::watch;
use tracing::{debug, warn};

/// What every refusal of a delivery the slot cannot hold tells the operator:
/// the plan the daemon delivers and the manifest the node was built from
/// describe the slot differently.
const DISAGREEMENT_REMEDY: &str = concat!(
    "the plan and this node's manifest disagree; ",
    crate::runtime::rebuild_remedy!(),
    " and launch again"
);

/// `members` members, as a refusal counts them.
fn members_phrase(members: usize) -> String {
    match members {
        1 => "1 member".to_string(),
        members => format!("{members} members"),
    }
}

/// One declared producer set slot: the cardinality the node's manifest gives
/// it, and the watch channel holding its state.
#[derive(Debug)]
pub struct BindingSlotChannel {
    cardinality: Cardinality,
    sender: watch::Sender<BoundSetState>,
}

impl BindingSlotChannel {
    /// Pairs a slot's declared cardinality with the channel holding its state.
    pub fn new(cardinality: Cardinality, sender: watch::Sender<BoundSetState>) -> Self {
        Self {
            cardinality,
            sender,
        }
    }

    /// The channel this slot's state is read from and delivered into.
    pub fn sender(&self) -> &watch::Sender<BoundSetState> {
        &self.sender
    }
}

/// Shared map of one channel per declared producer set slot, keyed by the
/// node's own consumer-slot `link_id`. Built once by the `Processor`: the map
/// itself is immutable (slots are declared in the manifest), only the state of
/// the channels moves.
pub(crate) type BindingSlotChannels = Arc<BTreeMap<String, BindingSlotChannel>>;

/// Registers the `binding_update` service and drives its request loop.
pub async fn listen_for_binding_update(
    messenger: &MessengerHandle,
    core_node: &str,
    instance_id: &str,
    as_identity: SenderTarget,
    slots: BindingSlotChannels,
) -> PeppyResult<TaskHandle<PeppyResult<()>>> {
    let mut endpoint = ServiceMessenger::listen(
        messenger,
        core_node,
        instance_id,
        as_identity,
        BINDING_UPDATE_SERVICE,
    )
    .await?;

    let daemon_core_node = core_node.to_string();
    let handle = crate::runtime::spawn(async move {
        endpoint
            .handle_requests(|context| {
                let slots = Arc::clone(&slots);
                let daemon_core_node = daemon_core_node.clone();
                async move { handle_binding_update(&context, &daemon_core_node, &slots) }
            })
            .await
    });
    Ok(handle)
}

fn handle_binding_update(
    context: &ServiceRequestContext,
    daemon_core_node: &str,
    slots: &BTreeMap<String, BindingSlotChannel>,
) -> ServiceAnswer {
    own_daemon_only(context, daemon_core_node, BINDING_UPDATE_SERVICE)?;
    let request =
        BindingUpdateRequest::decode(&context.message().payload_bytes()).map_err(refusal)?;
    debug!(
        service = BINDING_UPDATE_SERVICE,
        link_id = %request.link_id,
        sequence = request.sequence,
        producers = request.producers.len(),
        "received a binding update from {}",
        context.message().instance_id(),
    );
    apply_binding_update(slots, request)?
        .encode()
        .map_err(|err: PeppyError| Failure::new(PeppyFailureKind::AttemptFailed, err.to_string()))
}

/// Applies one absolute-state update to the slot's watch channel, or gives
/// the refusal of a delivery the slot does not take. A delivery replaces the
/// slot wholesale: the producers it omits are gone from the slot, and its
/// order is the order the slot holds. Split from the service handler so tests
/// can drive it without a wire round-trip.
pub(crate) fn apply_binding_update(
    slots: &BTreeMap<String, BindingSlotChannel>,
    request: BindingUpdateRequest,
) -> Result<BindingUpdateResponse, Failure> {
    let BindingUpdateRequest {
        link_id,
        sequence,
        producers,
    } = request;
    let Some(slot) = slots.get(&link_id) else {
        warn!(
            service = BINDING_UPDATE_SERVICE,
            link_id = %link_id,
            "binding update names a slot that holds no producer set; rejecting"
        );
        return Err(refusal(format!(
            "this node holds no `one_or_more` or `zero_or_more` producer slot `{link_id}`; \
             {DISAGREEMENT_REMEDY}"
        )));
    };
    let members = producers.len();
    if !slot.cardinality.admits(members) {
        warn!(
            service = BINDING_UPDATE_SERVICE,
            link_id = %link_id,
            members,
            cardinality = slot.cardinality.as_str(),
            "binding update carries a member count the slot's cardinality forbids; rejecting"
        );
        return Err(refusal(format!(
            "`{}` admits no set of {}; {DISAGREEMENT_REMEDY}",
            slot.cardinality.as_str(),
            members_phrase(members)
        )));
    }
    let asserted = BoundSetState {
        sequence,
        producers,
    };
    let mut gate = SequenceGate::Applied;
    slot.sender.send_if_modified(|state| {
        gate = match sequence.cmp(&state.sequence) {
            Ordering::Less => SequenceGate::Stale,
            // One sequence, one state: a repeat of the sequence the slot
            // already holds is an idempotent retry and asserts the same
            // members. Two different states under one sequence are two answers
            // to one question, and applying either leaves the slot disagreeing
            // with whoever sent the other.
            Ordering::Equal if *state == asserted => SequenceGate::Repeated,
            Ordering::Equal => SequenceGate::Conflicting,
            Ordering::Greater => {
                *state = asserted;
                SequenceGate::Applied
            }
        };
        matches!(gate, SequenceGate::Applied)
    });
    match gate {
        SequenceGate::Stale => Ok(BindingUpdateResponse::stale()),
        SequenceGate::Conflicting => Err(refusal(format!(
            "{BINDING_UPDATE_SERVICE} for producer slot `{link_id}` repeats sequence {sequence} \
             asserting different state"
        ))),
        SequenceGate::Applied | SequenceGate::Repeated => Ok(BindingUpdateResponse::taken()),
    }
}

/// What the sequence gate made of one delivery, against the sequence the slot
/// holds.
enum SequenceGate {
    /// A larger sequence: the delivery replaced the slot state.
    Applied,
    /// The held sequence asserting the held state: an idempotent retry, left
    /// as it is.
    Repeated,
    /// A smaller sequence: a delayed delivery that must not roll the slot back.
    Stale,
    /// The held sequence asserting a different state, which is refused.
    Conflicting,
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::runtime::{BoundProducers, ProducerRef};

    fn producers(ids: &[&str]) -> BoundProducers {
        BoundProducers::try_from(
            ids.iter()
                .map(|id| ProducerRef::new("core_a", *id))
                .collect::<Vec<_>>(),
        )
        .expect("distinct producers")
    }

    fn cameras_slot(ids: &[&str]) -> BTreeMap<String, BindingSlotChannel> {
        cameras_slot_of(Cardinality::ZeroOrMore, ids)
    }

    fn cameras_slot_of(
        cardinality: Cardinality,
        ids: &[&str],
    ) -> BTreeMap<String, BindingSlotChannel> {
        let (sender, _receiver) = watch::channel(BoundSetState::seeded(producers(ids)));
        BTreeMap::from([(
            "cameras".to_string(),
            BindingSlotChannel::new(cardinality, sender),
        )])
    }

    fn update(link_id: &str, sequence: u64, ids: &[&str]) -> BindingUpdateRequest {
        BindingUpdateRequest {
            link_id: link_id.to_string(),
            sequence,
            producers: producers(ids),
        }
    }

    fn held(slots: &BTreeMap<String, BindingSlotChannel>) -> Vec<String> {
        slots["cameras"]
            .sender()
            .borrow()
            .producers
            .producers()
            .map(|producer| producer.instance_id.clone())
            .collect()
    }

    #[test]
    fn a_delivery_replaces_the_set_and_a_stale_one_leaves_it() {
        let slots = cameras_slot(&[]);
        assert_eq!(
            apply_binding_update(&slots, update("cameras", 5, &["front", "rear"])),
            Ok(BindingUpdateResponse::taken())
        );
        assert_eq!(held(&slots), ["front", "rear"]);
        assert_eq!(
            apply_binding_update(&slots, update("cameras", 3, &["front"])),
            Ok(BindingUpdateResponse::stale())
        );
        assert_eq!(held(&slots), ["front", "rear"]);
        assert_eq!(
            apply_binding_update(&slots, update("cameras", 6, &["rear"])),
            Ok(BindingUpdateResponse::taken())
        );
        assert_eq!(held(&slots), ["rear"]);
    }

    /// A retry of the delivery that the slot holds is taken, and wakes no
    /// watcher.
    #[test]
    fn a_repeated_delivery_is_taken_and_wakes_no_watcher() {
        let slots = cameras_slot(&[]);
        let mut watched = slots["cameras"].sender().subscribe();
        apply_binding_update(&slots, update("cameras", 5, &["front"]))
            .expect("the slot takes the delivery");
        assert!(watched.has_changed().unwrap());
        watched.mark_unchanged();

        assert_eq!(
            apply_binding_update(&slots, update("cameras", 5, &["front"])),
            Ok(BindingUpdateResponse::taken())
        );
        assert!(!watched.has_changed().unwrap());
    }

    /// One sequence carries one answer. A second delivery reusing it with a
    /// different set is refused, so the slot keeps agreeing with the daemon
    /// that sent the first.
    #[test]
    fn a_repeated_sequence_that_asserts_another_set_is_refused() {
        let slots = cameras_slot(&[]);
        apply_binding_update(&slots, update("cameras", 7, &["front"]))
            .expect("the slot takes the delivery");
        let refused = apply_binding_update(&slots, update("cameras", 7, &["rear"]))
            .expect_err("a refused delivery");
        assert_eq!(refused.kind().as_str(), "rejected");
        assert!(refused.message().contains("sequence 7"), "{refused:?}");
        assert_eq!(held(&slots), ["front"]);
    }

    /// The slot's floor holds at the wire: a delivery that would leave a
    /// `one_or_more` slot empty is refused, so the slot's generated accessor
    /// keeps its "at least one" guarantee, and no watcher hears of it.
    #[test]
    fn a_delivery_emptying_a_one_or_more_slot_is_refused() {
        let slots = cameras_slot_of(Cardinality::OneOrMore, &["front"]);
        let mut watched = slots["cameras"].sender().subscribe();
        watched.mark_unchanged();
        let refused = apply_binding_update(&slots, update("cameras", 9, &[]))
            .expect_err("a refused delivery");
        assert!(
            refused
                .message()
                .contains("`one_or_more` admits no set of 0 members; the plan and this node's manifest disagree"),
            "{refused:?}"
        );
        assert_eq!(held(&slots), ["front"], "the refused set never landed");
        assert!(
            !watched.has_changed().unwrap(),
            "a refusal wakes no watcher"
        );
    }

    #[test]
    fn an_update_naming_a_slot_the_service_does_not_hold_is_refused() {
        let slots = cameras_slot(&["front"]);
        let refused = apply_binding_update(&slots, update("main", 1, &["rear"]))
            .expect_err("a refused delivery");
        assert_eq!(refused.kind().as_str(), "rejected");
        assert!(
            refused.message().contains(
                "this node holds no `one_or_more` or `zero_or_more` producer slot `main`"
            ),
            "{refused:?}"
        );
        assert_eq!(held(&slots), ["front"]);
    }
}
