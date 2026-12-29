//! Plan-phase validation for the launcher's per-instance `bindings`
//! field. Runs after node configs are loaded so the validator can
//! cross-reference each consumer's `depends_on` against the running
//! stack snapshot's `instance_id → (name, tag)` lookup.
//!
//! Every binding entry maps a declared slot to its application-selected
//! producer set: the KEY must equal a `depends_on.{nodes,contracts}`
//! `link_id`, the value's shape must mirror the slot's declared
//! cardinality (a scalar for `one` / `zero_or_one`, an array for
//! `one_or_more` / `zero_or_more`; repeated `--link` flags are checked by
//! count instead), and every target must deploy the slot's node (node slots)
//! or implement the slot's contract (contract slots); conformance runs per
//! bound instance. Every declared slot must resolve: `one` to exactly one
//! producer, `zero_or_one` to that one producer or to the empty set the
//! deployment wrote as `{ vacant: "<why>" }`, `one_or_more` to at least one,
//! and `zero_or_more` to zero or more (an omitted binding and an empty array
//! are both its valid empty set). There is no wildcard fallback and no
//! free-form key.
//!
//! The validator emits both errors and the resolved per-slot producer
//! set per consumer instance, which the caller serializes into
//! [`config::runtime::NodeInstanceConfig::slot_bindings`].

use super::compose::CopyMembership;
use super::types::Placements;
use crate::error::{
    BindingContractNotImplemented, BindingCopyFillsSlotTwice, BindingMemberOutsideCopy,
    BindingSlotUnfulfilled, BindingTargetMismatch, DuplicateInstanceIdAcrossStack, EndpointProblem,
    LinkTargetEndpoint, ParsingError, SlotKind,
};
use config::node::{Cardinality, DependsOn, EmittedTopic, ImplementsEntry};
use config::runtime::{
    BoundMember, BoundProducers, EndpointRef, LinkTarget, Name, ProducerRef, SlotBindings,
};
use std::collections::{BTreeMap, BTreeSet};

use super::types::{
    CardinalityShapeViolation, DeploymentInstance, Selection, check_cardinality_shape,
};

/// How a deployment's consumer reads the bound sets of the slots it
/// declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberAddressing {
    /// Every set is read whole, so the copy a member belongs to says
    /// nothing about how the consumer reaches it.
    WholeSet,
    /// Members are addressed by the copy they belong to, so every member
    /// belongs to one, and each slot named here holds one member per copy.
    ByCopy { one_per_copy: BTreeSet<String> },
}

/// The addressing of a consumer that reads every set whole: what a caller
/// with no per-copy rule to carry hands each [`BindingValidationItem`].
pub const SETS_READ_WHOLE: &MemberAddressing = &MemberAddressing::WholeSet;

/// Minimal view of one planned deployment needed for binding
/// validation. Built by the launcher with borrowed references to avoid
/// cloning the full planned-deployment graph; consumed by
/// [`validate_bindings`].
#[derive(Debug)]
pub struct BindingValidationItem<'a> {
    pub node_name: &'a str,
    pub node_tag: &'a str,
    pub instances: &'a [DeploymentInstance],
    pub depends_on: Option<&'a DependsOn>,
    /// Producer's `manifest.implements` list, borrowed as a slice.
    /// Empty when the node implements no contract. Used by the validator
    /// to decide whether this node can satisfy a consumer's contract
    /// slot.
    pub implements: &'a [ImplementsEntry],
    /// The `topics.emits` entries of the node, which each rate an instance
    /// states in `framework.topic_rates` must name.
    pub emitted_topics: &'a [EmittedTopic],
    /// How this deployment's consumer reads the sets its slots hold.
    pub addressing: &'a MemberAddressing,
}

/// Per-slot metadata extracted from `depends_on` during validation.
/// Carrying `kind` and `cardinality` inline lets the shape and
/// target-matching paths pick the right error without re-scanning
/// `depends_on` per binding.
#[derive(Clone, Copy)]
struct SlotMeta<'a> {
    name: &'a str,
    tag: &'a str,
    kind: SlotKind,
    cardinality: Cardinality,
}

/// Outcome of [`validate_bindings`]. `errors` aggregates every validator
/// rule violation; `slot_bindings` carries, per consumer instance, every
/// slot that resolved; an instance none of whose slots resolved is
/// absent. The caller must check `errors.is_empty()` before consuming the
/// resolution.
#[derive(Debug, Default)]
pub struct ValidatedBindings {
    pub errors: Vec<ParsingError>,
    /// `consumer_instance_id → link_id → ordered bound producer set`.
    /// When `errors` is empty, every declared slot of an instance
    /// appears, sized per its cardinality; a `zero_or_more` slot with no
    /// binding and a `zero_or_one` slot the deployment wrote vacant appear
    /// with an explicit empty set so the resolution is self-describing.
    pub slot_bindings: BTreeMap<String, SlotBindings>,
}

/// Run all binding validator rules over the snapshot. Returns
/// aggregated errors (ordering is deterministic across runs) plus the
/// resolved per-slot bindings for each consumer instance.
///
/// `placements` says where each instance runs. The raw
/// `--link KEY@instance_id` syntax names producers by `instance_id` alone
/// (unique within one stack); the wire addresses producers by the
/// `(core_node, instance_id)` pair, so this validator is the single point
/// where every resolved binding is stamped with the full [`ProducerRef`].
///
/// A stack can span daemons, so the stamp is per PRODUCER instance rather than
/// per launch: a consumer on one machine bound to a producer on another gets
/// that producer's core node, and a same-machine binding is the case where
/// they happen to match. Nothing about the authoring surface changes, because
/// placement is declared once on the instance and looked up here.
///
/// This validator owns only the producer-binding slots
/// (`depends_on.{nodes,contracts}`). A `links` key naming a pairing/observer
/// slot, or naming no slot at all, is skipped here; pairing/observer
/// resolution and the unified unknown-key report (`validate_link_slots`) own
/// those.
///
/// Rules enforced:
/// 1. Only `links` keys equal to a declared `depends_on.{nodes,contracts}`
///    `link_id` are processed; every other key is skipped.
/// 2. The binding value matches the slot's declared cardinality. Launch
///    files carry shape: a scalar slot (`one` / `zero_or_one`) takes a
///    scalar only (an array, single-element and empty included, is
///    [`ParsingError::BindingArrayOnScalarSlot`]), a multi slot takes an
///    array only (a scalar is
///    [`ParsingError::BindingScalarOnMultiSlot`]), and an empty array
///    meets only `zero_or_more`
///    ([`ParsingError::BindingCardinalityUnmet`] on `one_or_more`).
///    CLI flag occurrences carry no shape and are checked by count:
///    more than one on a scalar slot is
///    [`ParsingError::BindingSingleSlotMultipleTargets`]. A vacancy has no
///    shape to size and is not judged here; whether the slot may be vacant
///    at all is `validate_link_slots`'s answer, given before this
///    validator runs.
/// 3. Every target in the slot's set exists in the snapshot
///    ([`ParsingError::UnknownInstanceId`] otherwise) and satisfies the
///    slot, checked per bound instance: node slots match the target's
///    `(name, tag)` identity ([`ParsingError::BindingTargetMismatch`]
///    otherwise), contract slots match the target's
///    `manifest.implements`
///    ([`ParsingError::BindingContractNotImplemented`] otherwise). A target
///    of a contract slot settles on one endpoint: the one it names, or the
///    one slot that implements the contract when it names none
///    ([`ParsingError::LinkTargetEndpoint`] otherwise). Two targets of one
///    slot never settle on one endpoint; declaration order is preserved into
///    the resolution.
/// 4. Stack-wide `instance_id` uniqueness across every entry in
///    `items.instances` is enforced; collisions emit
///    [`ParsingError::DuplicateInstanceIdAcrossStack`].
/// 5. Every declared slot resolves. A `one` / `zero_or_one` /
///    `one_or_more` slot with no `links` entry emits one
///    [`ParsingError::BindingSlotUnfulfilled`] per slot (in `link_id` order);
///    a `zero_or_more` slot with no entry resolves to an explicit empty
///    set, and so does a `zero_or_one` slot the deployment wrote vacant.
/// 6. A consumer whose addressing is [`MemberAddressing::ByCopy`] takes
///    members that belong to a copy ([`ParsingError::BindingMemberOutsideCopy`]
///    otherwise), and one member per copy on each slot the addressing names
///    ([`ParsingError::BindingCopyFillsSlotTwice`] otherwise). A slot that
///    failed rule 2 or rule 3 resolved nothing and is left to that rule.
pub fn validate_bindings(
    items: &[BindingValidationItem<'_>],
    placements: &Placements,
    copies: &CopyMembership,
) -> ValidatedBindings {
    let mut out = ValidatedBindings::default();

    check_stack_wide_instance_id_uniqueness(items, &mut out.errors);

    let context = BindingContext {
        instance_to_item: build_instance_lookup(items),
        placements,
        copies,
    };

    for item in items {
        let declared_slots = collect_declared_slots(item.depends_on);

        for instance in item.instances {
            let resolved =
                resolve_instance_slots(item, instance, &declared_slots, &context, &mut out.errors);
            if !resolved.is_empty() {
                out.slot_bindings
                    .insert(instance.instance_id.to_string(), resolved);
            }
        }
    }

    out
}

/// What every slot of every consumer resolves against: the stack's
/// producers by instance id, where each instance runs, and the copy each
/// belongs to.
struct BindingContext<'a> {
    instance_to_item: BTreeMap<&'a str, &'a BindingValidationItem<'a>>,
    placements: &'a Placements,
    copies: &'a CopyMembership,
}

/// Rules 2, 3, 5 and 6 over one consumer instance, in that order: the
/// slots its `links` bind, then the declared slots it leaves unbound, then
/// the per-copy addressing of what resolved. Returns every slot that
/// resolved and pushes each violation to `errors`.
fn resolve_instance_slots(
    item: &BindingValidationItem<'_>,
    instance: &DeploymentInstance,
    declared_slots: &DeclaredSlots<'_>,
    context: &BindingContext<'_>,
    errors: &mut Vec<ParsingError>,
) -> SlotBindings {
    let mut resolved: SlotBindings = BTreeMap::new();

    for (binding_key, value) in &instance.links {
        // Only producer-binding keys are ours. A key naming a
        // pairing/observer slot is handled by its own validator, and a
        // key naming no slot at all is reported once by
        // `validate_link_slots`; both are skipped here rather than
        // re-reported per mechanism.
        let Some(slot) = declared_slots.get(binding_key.as_str()).copied() else {
            continue;
        };
        // A vacancy is the deployment writing down that this slot runs
        // empty, so it resolves to an explicit empty set. Only a
        // `zero_or_one` slot can reach here vacant:
        // `validate_link_plan` runs `validate_link_slots` first and
        // returns before this on every other slot's vacancy.
        let Some(selection) = value.selection() else {
            resolved.insert(binding_key.clone(), BoundProducers::default());
            continue;
        };
        match resolve_linked_slot(&slot, selection, binding_key, instance, context) {
            Ok(bound) => {
                resolved.insert(binding_key.clone(), bound);
            }
            Err(slot_errors) => errors.extend(slot_errors),
        }
    }

    resolve_unlinked_slots(instance, declared_slots, &mut resolved, errors);

    if let MemberAddressing::ByCopy { one_per_copy } = item.addressing {
        check_copy_addressing(one_per_copy, instance, declared_slots, &resolved, errors);
    }

    resolved
}

/// Rules 2 and 3 over one slot the consumer's `links` bind: the bound
/// producer set, or every violation the slot holds.
fn resolve_linked_slot(
    slot: &SlotMeta<'_>,
    selection: &Selection,
    binding_key: &str,
    instance: &DeploymentInstance,
    context: &BindingContext<'_>,
) -> Result<BoundProducers, Vec<ParsingError>> {
    // Rule 2: the value's shape (or flag count) must match the
    // slot's declared cardinality.
    check_value_matches_cardinality(slot, selection, binding_key, instance)
        .map_err(|shape_error| vec![shape_error])?;

    // Rule 3: every target exists and satisfies the slot.
    // All-or-nothing: a slot with any bad target reports each
    // offender and resolves nothing.
    let mut members: Vec<BoundMember> = Vec::with_capacity(selection.targets().len());
    let mut offenders: Vec<ParsingError> = Vec::new();
    for target in selection.targets() {
        let target_id = target.instance_id.as_str();
        let Some(target_item) = context.instance_to_item.get(target_id) else {
            offenders.push(ParsingError::UnknownInstanceId {
                owner_instance_id: instance.instance_id.to_string(),
                link: binding_key.to_string(),
                instance_id: target_id.to_owned(),
            });
            continue;
        };
        if !slot_matches_producer(slot, target_item) {
            offenders.push(target_conformance_error(
                slot,
                target_item,
                binding_key,
                target_id,
                instance,
            ));
            continue;
        }
        let endpoint = match resolve_endpoint(slot, target_item, target) {
            Ok(endpoint) => endpoint,
            Err(problem) => {
                offenders.push(LinkTargetEndpoint::error(
                    instance.instance_id.as_str(),
                    binding_key,
                    target,
                    problem,
                ));
                continue;
            }
        };
        // Each member carries its full wire address and the copy it
        // belongs to, with the id it has inside that copy, so what a node
        // reads for a member is settled here and nowhere else. An endpoint
        // offered for a copy belongs to it, whichever instance offers it.
        let copy = endpoint
            .as_ref()
            .and_then(EndpointRef::copy_tag)
            .or_else(|| context.copies.tag_of(target_id).cloned());
        let producer =
            ProducerRef::new(context.placements.of(target_id), target_id).with_endpoint(endpoint);
        if members.iter().any(|member| member.producer == producer) {
            offenders.push(LinkTargetEndpoint::error(
                instance.instance_id.as_str(),
                binding_key,
                target,
                EndpointProblem::Repeated,
            ));
            continue;
        }
        members.push(BoundMember { producer, copy });
    }
    if !offenders.is_empty() {
        return Err(offenders);
    }

    Ok(BoundProducers::try_from(members).expect("a repeated member is an offender"))
}

/// The endpoint that `target` names for `slot`, on an instance of
/// `target_item`, which satisfies the slot. `None` for a node slot, which
/// addresses the instance itself.
fn resolve_endpoint(
    slot: &SlotMeta<'_>,
    target_item: &BindingValidationItem<'_>,
    target: &LinkTarget,
) -> Result<Option<EndpointRef>, EndpointProblem> {
    if slot.kind == SlotKind::Node {
        return match target.endpoint {
            Some(_) => Err(EndpointProblem::OnNode),
            None => Ok(None),
        };
    }
    let implementing: Vec<&ImplementsEntry> = implementing_slots(slot, target_item).collect();
    let slots_named = |slots: &[&ImplementsEntry]| {
        slots
            .iter()
            .map(|entry| entry.link_id.to_string())
            .collect::<Vec<_>>()
    };
    let Some(endpoint) = &target.endpoint else {
        let scalar: Vec<&ImplementsEntry> = implementing
            .iter()
            .copied()
            .filter(|entry| !entry.has_members())
            .collect();
        return match scalar.as_slice() {
            [only] => Ok(Some(EndpointRef::of_slot(only.link_id.clone()))),
            [] => Err(EndpointProblem::SlotOfMembersOpen {
                slots: slots_named(&implementing),
            }),
            several => Err(EndpointProblem::SeveralSlots {
                slots: slots_named(several),
            }),
        };
    };
    let Some(entry) = implementing
        .iter()
        .find(|entry| entry.link_id == *endpoint.slot())
    else {
        return Err(EndpointProblem::UnknownSlot {
            contract: format!("{}:{}", slot.name, slot.tag),
            slots: slots_named(&implementing),
        });
    };
    match (entry.has_members(), endpoint.member().is_some()) {
        (true, false) => Err(EndpointProblem::SlotOfMembersOpen {
            slots: vec![entry.link_id.to_string()],
        }),
        (false, true) => Err(EndpointProblem::MemberOfScalar),
        (true, true) | (false, false) => Ok(Some(endpoint.clone())),
    }
}

/// Rule 5: every declared slot must resolve. Keyed on the `links`
/// entries, not `resolved`, so a slot whose entry failed shape or target
/// validation reports only that error, not a bogus "add a binding" too. A
/// `zero_or_more` slot with no entry resolves to an explicit empty set.
fn resolve_unlinked_slots(
    instance: &DeploymentInstance,
    declared_slots: &DeclaredSlots<'_>,
    resolved: &mut SlotBindings,
    errors: &mut Vec<ParsingError>,
) {
    for (slot_link_id, slot) in declared_slots {
        if instance.links.contains_key(*slot_link_id) {
            continue;
        }
        if slot.cardinality.allows_empty() {
            resolved.insert((*slot_link_id).to_string(), BoundProducers::default());
            continue;
        }
        errors.push(ParsingError::BindingSlotUnfulfilled(Box::new(
            BindingSlotUnfulfilled {
                owner_instance_id: instance.instance_id.to_string(),
                link_id: (*slot_link_id).to_string(),
                slot_kind: slot.kind,
                slot_name: slot.name.to_string(),
                slot_tag: slot.tag.to_string(),
                cardinality: slot.cardinality,
            },
        )));
    }
}

/// Rule 6: a consumer that addresses its members by copy takes members
/// that belong to one, and one member per copy on the slots it fills
/// once.
fn check_copy_addressing(
    one_per_copy: &BTreeSet<String>,
    instance: &DeploymentInstance,
    declared_slots: &DeclaredSlots<'_>,
    resolved: &SlotBindings,
    errors: &mut Vec<ParsingError>,
) {
    for slot in declared_slots.keys() {
        let Some(bound) = resolved.get(*slot) else {
            continue;
        };
        let mut by_copy: BTreeMap<&Name, Vec<&Name>> = BTreeMap::new();
        for member in bound.as_slice() {
            match &member.copy {
                Some(copy) => by_copy
                    .entry(&copy.name)
                    .or_default()
                    .push(&copy.instance_id),
                None => errors.push(member_outside_copy(instance, slot, member)),
            }
        }
        if !one_per_copy.contains(*slot) {
            continue;
        }
        for (copy, ids) in by_copy.iter().filter(|(_, ids)| ids.len() > 1) {
            errors.push(copy_fills_slot_twice(instance, slot, copy, ids));
        }
    }
}

/// Rule 2: does the binding selection satisfy the slot's declared cardinality?
/// The shape rule itself is [`check_cardinality_shape`], shared with observer
/// slots; this only speaks it in producer-binding vocabulary.
fn check_value_matches_cardinality(
    slot: &SlotMeta<'_>,
    selection: &Selection,
    binding_key: &str,
    instance: &DeploymentInstance,
) -> Result<(), ParsingError> {
    let owner_instance_id = || instance.instance_id.to_string();
    let binding = || binding_key.to_string();
    check_cardinality_shape(slot.cardinality, selection).map_err(|violation| match violation {
        CardinalityShapeViolation::ArrayOnScalarSlot { cardinality } => {
            ParsingError::BindingArrayOnScalarSlot {
                owner_instance_id: owner_instance_id(),
                binding: binding(),
                cardinality,
            }
        }
        CardinalityShapeViolation::ScalarOnMultiSlot { cardinality } => {
            ParsingError::BindingScalarOnMultiSlot {
                owner_instance_id: owner_instance_id(),
                binding: binding(),
                cardinality,
            }
        }
        CardinalityShapeViolation::Unmet => ParsingError::BindingCardinalityUnmet {
            owner_instance_id: owner_instance_id(),
            binding: binding(),
        },
        CardinalityShapeViolation::SingleSlotMultipleTargets {
            cardinality,
            target_count,
        } => ParsingError::BindingSingleSlotMultipleTargets {
            owner_instance_id: owner_instance_id(),
            binding: binding(),
            cardinality,
            target_count,
        },
    })
}

/// Rule 3 conformance error for one bound target, picked by slot kind:
/// node slots report an identity mismatch, contract slots a missing
/// `manifest.implements` claim.
fn target_conformance_error(
    slot: &SlotMeta<'_>,
    target_item: &BindingValidationItem<'_>,
    binding_key: &str,
    target_id: &str,
    instance: &DeploymentInstance,
) -> ParsingError {
    match slot.kind {
        SlotKind::Node => ParsingError::BindingTargetMismatch(Box::new(BindingTargetMismatch {
            owner_instance_id: instance.instance_id.to_string(),
            binding: binding_key.to_string(),
            target_instance_id: target_id.to_string(),
            expected_name: slot.name.to_string(),
            expected_tag: slot.tag.to_string(),
            actual_name: target_item.node_name.to_string(),
            actual_tag: target_item.node_tag.to_string(),
        })),
        SlotKind::Contract => {
            ParsingError::BindingContractNotImplemented(Box::new(BindingContractNotImplemented {
                owner_instance_id: instance.instance_id.to_string(),
                binding: binding_key.to_string(),
                target_instance_id: target_id.to_string(),
                contract_name: slot.name.to_string(),
                contract_tag: slot.tag.to_string(),
                producer_name: target_item.node_name.to_string(),
                producer_tag: target_item.node_tag.to_string(),
            }))
        }
    }
}

/// Rule 6 error for a member the launcher deploys outside every copy, on a
/// slot whose consumer addresses its members by copy.
fn member_outside_copy(
    instance: &DeploymentInstance,
    link_id: &str,
    member: &BoundMember,
) -> ParsingError {
    ParsingError::BindingMemberOutsideCopy(Box::new(BindingMemberOutsideCopy {
        member: member.producer.link_target(),
        owner_instance_id: instance.instance_id.to_string(),
        link_id: link_id.to_string(),
    }))
}

/// Rule 6 error for one copy filling a slot that holds one member per copy
/// with several, each named by the id the copy's fragment wrote.
fn copy_fills_slot_twice(
    instance: &DeploymentInstance,
    link_id: &str,
    copy: &Name,
    members: &[&Name],
) -> ParsingError {
    ParsingError::BindingCopyFillsSlotTwice(Box::new(BindingCopyFillsSlotTwice {
        copy: copy.to_string(),
        owner_instance_id: instance.instance_id.to_string(),
        link_id: link_id.to_string(),
        members: members.iter().map(ToString::to_string).collect(),
    }))
}

/// Build `instance_id → BindingValidationItem` lookup. Duplicate IDs
/// across `items` are surfaced separately by
/// [`check_stack_wide_instance_id_uniqueness`]; in this builder the
/// first occurrence in `items` order wins, so subsequent checks still
/// have a usable lookup even when a duplicate exists.
fn build_instance_lookup<'a>(
    items: &'a [BindingValidationItem<'a>],
) -> BTreeMap<&'a str, &'a BindingValidationItem<'a>> {
    let mut lookup = BTreeMap::new();
    for item in items {
        for instance in item.instances {
            lookup.entry(instance.instance_id.as_str()).or_insert(item);
        }
    }
    lookup
}

/// Stack-wide `instance_id` uniqueness (rule 4). Two entries anywhere
/// in `items.instances` (across any `(node_name, node_tag)`) sharing
/// an `instance_id` is a hard error: `--link KEY@id` would be
/// ambiguous.
fn check_stack_wide_instance_id_uniqueness(
    items: &[BindingValidationItem<'_>],
    errors: &mut Vec<ParsingError>,
) {
    // (name, tag) of the first occurrence of each instance_id.
    let mut seen: BTreeMap<&str, (&str, &str)> = BTreeMap::new();
    for item in items {
        for instance in item.instances {
            let id = instance.instance_id.as_str();
            if let Some((name_a, tag_a)) = seen.get(id) {
                // Report every cross-item duplicate, even when the two
                // colliding entries share the same `(node_name,
                // node_tag)`. `deserialize_instances` only dedupes
                // within a single deployment's `instances` array, so two
                // SEPARATE planned items carrying the same `(name, tag)`
                // can each hold the same `instance_id` and slip past that
                // check. If we skipped them here, `build_instance_lookup`
                // would silently resolve the collision by first
                // insertion, making `--link KEY@id` ambiguous.
                errors.push(ParsingError::DuplicateInstanceIdAcrossStack(Box::new(
                    DuplicateInstanceIdAcrossStack {
                        instance_id: id.to_string(),
                        name_a: (*name_a).to_string(),
                        tag_a: (*tag_a).to_string(),
                        name_b: item.node_name.to_string(),
                        tag_b: item.node_tag.to_string(),
                    },
                )));
            } else {
                seen.insert(id, (item.node_name, item.node_tag));
            }
        }
    }
}

type DeclaredSlots<'a> = BTreeMap<&'a str, SlotMeta<'a>>;

/// The declared binding slots: every `depends_on.{nodes,contracts}`
/// entry keyed by `link_id`, with the dep's `(name, tag, kind,
/// cardinality)` so the shape and target-matching paths can branch
/// without re-scanning the manifest. Cardinality applies uniformly to
/// both entry kinds.
fn collect_declared_slots(depends_on: Option<&DependsOn>) -> DeclaredSlots<'_> {
    let mut slots = BTreeMap::new();
    if let Some(deps) = depends_on {
        for dep in &deps.nodes {
            slots.insert(
                dep.link_id.as_str(),
                SlotMeta {
                    name: dep.name.as_str(),
                    tag: dep.tag.as_str(),
                    kind: SlotKind::Node,
                    cardinality: dep.cardinality,
                },
            );
        }
        for dep in &deps.contracts {
            slots.insert(
                dep.link_id.as_str(),
                SlotMeta {
                    name: dep.name.as_str(),
                    tag: dep.tag.as_str(),
                    kind: SlotKind::Contract,
                    cardinality: dep.cardinality,
                },
            );
        }
    }
    slots
}

/// Does a producer satisfy a declared slot? Node slots match by
/// `(name, tag)` identity; contract slots match against the producer's
/// `manifest.implements`. sha256 is not cross-checked here; each side
/// independently verifies its own declared sha256 against the on-disk
/// contract document at cache resolution time.
fn slot_matches_producer(slot: &SlotMeta<'_>, producer: &BindingValidationItem<'_>) -> bool {
    match slot.kind {
        SlotKind::Node => producer.node_name == slot.name && producer.node_tag == slot.tag,
        SlotKind::Contract => implementing_slots(slot, producer).next().is_some(),
    }
}

/// The slots of `producer` that implement the contract of `slot`.
fn implementing_slots<'a>(
    slot: &SlotMeta<'a>,
    producer: &BindingValidationItem<'a>,
) -> impl Iterator<Item = &'a ImplementsEntry> + use<'a> {
    let SlotMeta { name, tag, .. } = *slot;
    producer
        .implements
        .iter()
        .filter(move |entry| entry.name.as_str() == name && entry.tag == tag)
}

#[cfg(test)]
mod tests {
    use super::super::compose::{CopyInstance, CopyRecord};
    use super::*;
    use std::assert_matches;

    /// The launching daemon's `core_node` stamped into every resolved
    /// binding by these tests.
    const TEST_CORE: &str = "core_a";

    use config::runtime::CoreNodeName;

    fn core_node(name: &str) -> CoreNodeName {
        CoreNodeName::new(name).expect("valid test core node name")
    }

    /// Every test instance on one daemon, the single-machine shape.
    fn all_local() -> Placements {
        Placements::all_on(core_node(TEST_CORE))
    }

    /// A stack with no copies, which most rules never look at.
    fn no_copies() -> CopyMembership {
        CopyMembership::default()
    }

    /// A copy named `name` holding one instance per id in `in_copy`, each
    /// running under the id the launch mints for it.
    fn copy_of(name: &str, in_copy: &[&str]) -> CopyRecord {
        let name = config::runtime::CopyName::new(name).expect("a copy name");
        CopyRecord {
            instances: in_copy
                .iter()
                .map(|id| CopyInstance {
                    instance_id: config::runtime::instance_id_in_copy(name.as_name(), id),
                    in_copy: Name::new(*id).expect("an in-copy instance id"),
                    own_axis: None,
                })
                .collect(),
            name,
            axis: "robot".into(),
            option: "real".into(),
            selection: Default::default(),
            set_members: Vec::new(),
        }
    }

    /// A consumer addressing its members by copy, holding one member per
    /// copy on `one_per_copy`.
    fn by_copy(one_per_copy: &[&str]) -> MemberAddressing {
        MemberAddressing::ByCopy {
            one_per_copy: one_per_copy.iter().map(|slot| (*slot).to_owned()).collect(),
        }
    }

    fn parse_instances(json5: &str) -> Vec<DeploymentInstance> {
        json5::from_str(json5).expect("instances fixture should parse")
    }

    fn parse_depends_on(json5: &str) -> DependsOn {
        json5::from_str(json5).expect("depends_on fixture should parse")
    }

    fn parse_implements(json5: &str) -> Vec<ImplementsEntry> {
        json5::from_str(json5).expect("implements fixture should parse")
    }

    /// Convenience: build a `BindingValidationItem` whose lifetimes
    /// stay tethered to the caller's locals.
    fn item<'a>(
        node_name: &'a str,
        node_tag: &'a str,
        instances: &'a [DeploymentInstance],
        depends_on: Option<&'a DependsOn>,
    ) -> BindingValidationItem<'a> {
        item_addressed(node_name, node_tag, instances, depends_on, SETS_READ_WHOLE)
    }

    /// Like `item` but with the addressing the consumer's deployment plans,
    /// for the rule-6 tests.
    fn item_addressed<'a>(
        node_name: &'a str,
        node_tag: &'a str,
        instances: &'a [DeploymentInstance],
        depends_on: Option<&'a DependsOn>,
        addressing: &'a MemberAddressing,
    ) -> BindingValidationItem<'a> {
        BindingValidationItem {
            node_name,
            node_tag,
            instances,
            depends_on,
            implements: &[],
            emitted_topics: &[],
            addressing,
        }
    }

    /// Like `item` but also threads an `implements` slice, for tests
    /// that exercise contract-implementation matching.
    fn item_with_implements<'a>(
        node_name: &'a str,
        node_tag: &'a str,
        instances: &'a [DeploymentInstance],
        depends_on: Option<&'a DependsOn>,
        implements: &'a [ImplementsEntry],
    ) -> BindingValidationItem<'a> {
        BindingValidationItem {
            node_name,
            node_tag,
            instances,
            depends_on,
            implements,
            emitted_topics: &[],
            addressing: SETS_READ_WHOLE,
        }
    }

    /// The resolved producer set for one slot, as a plain `Vec` for
    /// assertion ergonomics. `None` when the instance or slot resolved
    /// nothing at all.
    fn slot_binding(
        out: &ValidatedBindings,
        instance: &str,
        link_id: &str,
    ) -> Option<Vec<ProducerRef>> {
        out.slot_bindings
            .get(instance)
            .and_then(|m| m.get(link_id))
            .map(|bound| bound.producers().cloned().collect())
    }

    /// Shorthand for the common single-producer expectation.
    #[expect(
        clippy::unnecessary_wraps,
        reason = "a test shorthand for a value that the code under test gives wrapped"
    )]
    fn single(core_node: &str, instance_id: &str) -> Option<Vec<ProducerRef>> {
        Some(vec![ProducerRef::new(core_node, instance_id)])
    }

    /// The one producer of a contract slot, bound at `slot` of `instance_id`.
    #[expect(
        clippy::unnecessary_wraps,
        reason = "compared against `slot_binding`, which is an `Option`"
    )]
    fn at_slot(instance_id: &str, slot: &str) -> Option<Vec<ProducerRef>> {
        let endpoint = slot.parse().expect("a valid endpoint");
        Some(vec![ProducerRef::new(TEST_CORE, instance_id).at(endpoint)])
    }

    /// Test shorthand: a `Flags` binding value from unique literals, as
    /// the CLI's flag accumulation would build it.
    fn flags(targets: &[&str]) -> super::super::types::LinkValue {
        super::super::types::LinkValue::Bound(Selection::Flags(
            super::super::types::LinkTargets::new(
                targets
                    .iter()
                    .map(|raw| raw.parse().expect("a valid target"))
                    .collect(),
            )
            .expect("test targets are unique"),
        ))
    }

    #[test]
    fn empty_planned_set_returns_no_errors() {
        let out = validate_bindings(&[], &all_local(), &no_copies());
        assert!(out.errors.is_empty());
        assert!(out.slot_bindings.is_empty());
    }

    /// A consumer with no `depends_on` and no `bindings` is trivially
    /// valid.
    #[test]
    fn consumer_without_depends_on_and_without_bindings_is_valid() {
        let instances = parse_instances(r#"[{ instance_id: "cons1" }]"#);
        let items = vec![item("cons", "v1", &instances, None)];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert!(out.errors.is_empty(), "unexpected errors: {:?}", out.errors);
        assert!(out.slot_bindings.is_empty());
    }

    /// A link whose KEY names no producer slot is silently skipped by the
    /// binding validator (unknown-key reporting is `validate_link_slots`'s
    /// job); a valid sibling binding still resolves.
    #[test]
    fn unknown_key_is_skipped_here_not_reported() {
        let instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: { main: "prod1", stale_slot: "prod1" }
            }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{
                nodes: [{ name: "camera", tag: "v1", link_id: "main" }]
            }"#,
        );
        let prod_instances = parse_instances(r#"[{ instance_id: "prod1" }]"#);
        let items = vec![
            item("cons", "v1", &instances, Some(&depends_on)),
            item("camera", "v1", &prod_instances, None),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert!(out.errors.is_empty(), "unexpected errors: {:?}", out.errors);
        assert_eq!(
            slot_binding(&out, "cons1", "main"),
            single(TEST_CORE, "prod1")
        );
    }

    /// Rule 5: a declared slot with no binding entry is rejected: there
    /// is no unbound state.
    #[test]
    fn unbound_slot_is_rejected() {
        let instances = parse_instances(r#"[{ instance_id: "cons1" }]"#);
        let depends_on = parse_depends_on(
            r#"{
                nodes: [{ name: "camera", tag: "v1", link_id: "main" }]
            }"#,
        );
        let items = vec![item("cons", "v1", &instances, Some(&depends_on))];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert_eq!(
            out.errors.len(),
            1,
            "expected one error, got {:?}",
            out.errors
        );
        let ParsingError::BindingSlotUnfulfilled(info) = &out.errors[0] else {
            panic!("expected BindingSlotUnfulfilled, got {:?}", out.errors[0]);
        };
        assert_eq!(info.owner_instance_id, "cons1");
        assert_eq!(info.link_id, "main");
        assert_eq!(info.slot_kind, SlotKind::Node);
        assert_eq!(info.slot_name, "camera");
        assert_eq!(info.slot_tag, "v1");
        assert!(
            !out.slot_bindings.contains_key("cons1"),
            "an instance with no resolvable bindings must not appear in the resolution"
        );
    }

    /// Rule 5: every unfulfilled slot on an instance gets its own error,
    /// in `link_id` order, and a slot WITH a binding entry never
    /// double-reports. `cons1` declares three slots and binds only
    /// `middle`.
    #[test]
    fn rule5_reports_each_unfulfilled_slot_in_link_id_order() {
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: { middle: "prod1" }
            }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{
                nodes: [
                    { name: "camera", tag: "v1", link_id: "zeta" },
                    { name: "camera", tag: "v1", link_id: "middle" },
                    { name: "camera", tag: "v1", link_id: "alpha" }
                ]
            }"#,
        );
        let prod_instances = parse_instances(r#"[{ instance_id: "prod1" }]"#);
        let items = vec![
            item("cons", "v1", &cons_instances, Some(&depends_on)),
            item("camera", "v1", &prod_instances, None),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        let unfulfilled: Vec<&str> = out
            .errors
            .iter()
            .map(|e| match e {
                ParsingError::BindingSlotUnfulfilled(info) => info.link_id.as_str(),
                other => panic!("expected only BindingSlotUnfulfilled, got {other:?}"),
            })
            .collect();
        assert_eq!(
            unfulfilled,
            ["alpha", "zeta"],
            "one error per unfulfilled slot, in link_id order; bound `middle` must not report"
        );
        // The bound slot still resolves (errors gate consumption at the
        // caller, but the resolution itself is complete for bound slots).
        assert_eq!(
            slot_binding(&out, "cons1", "middle"),
            single(TEST_CORE, "prod1")
        );
    }

    /// Rule 2 (happy path): a single-target binding resolves the slot to
    /// that producer.
    #[test]
    fn rule2_single_target_binding_resolves() {
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: { main: "prod1" }
            }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{
                nodes: [{ name: "camera", tag: "v1", link_id: "main" }]
            }"#,
        );
        let prod_instances = parse_instances(r#"[{ instance_id: "prod1" }]"#);
        let items = vec![
            item("cons", "v1", &cons_instances, Some(&depends_on)),
            item("camera", "v1", &prod_instances, None),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert!(out.errors.is_empty(), "unexpected errors: {:?}", out.errors);
        assert_eq!(
            slot_binding(&out, "cons1", "main"),
            single(TEST_CORE, "prod1")
        );
    }

    /// Depends-on fixture with one slot per cardinality, all expecting
    /// `camera:v1` nodes: `main` (one, omitted), `wrist_camera`
    /// (`zero_or_one`), `cameras` (`one_or_more`), `spare_cameras`
    /// (`zero_or_more`).
    fn all_cardinalities_depends_on() -> DependsOn {
        parse_depends_on(
            r#"{
                nodes: [
                    { name: "camera", tag: "v1", link_id: "main" },
                    { name: "camera", tag: "v1", link_id: "wrist_camera", cardinality: "zero_or_one" },
                    { name: "camera", tag: "v1", link_id: "cameras", cardinality: "one_or_more" },
                    { name: "camera", tag: "v1", link_id: "spare_cameras", cardinality: "zero_or_more" }
                ]
            }"#,
        )
    }

    /// Happy path across all four cardinalities: a scalar on the `one` slot,
    /// a vacancy on the `zero_or_one` slot, an array on the `one_or_more`
    /// slot (resolved in declaration order), and an omitted `zero_or_more`
    /// slot resolving to an explicit empty set.
    #[test]
    fn cardinalities_resolve_scalar_array_and_omitted_empty_set() {
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: {
                    main: "prod1",
                    wrist_camera: { vacant: "no wrist camera on this rig" },
                    cameras: ["prod2", "prod1"]
                }
            }]"#,
        );
        let depends_on = all_cardinalities_depends_on();
        let prod_instances = parse_instances(
            r#"[
                { instance_id: "prod1" },
                { instance_id: "prod2" }
            ]"#,
        );
        let items = vec![
            item("cons", "v1", &cons_instances, Some(&depends_on)),
            item("camera", "v1", &prod_instances, None),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert!(out.errors.is_empty(), "unexpected errors: {:?}", out.errors);
        assert_eq!(
            slot_binding(&out, "cons1", "main"),
            single(TEST_CORE, "prod1")
        );
        assert_eq!(
            slot_binding(&out, "cons1", "cameras"),
            Some(vec![
                ProducerRef::new(TEST_CORE, "prod2"),
                ProducerRef::new(TEST_CORE, "prod1"),
            ]),
            "array declaration order must be preserved, not sorted"
        );
        assert_eq!(
            slot_binding(&out, "cons1", "spare_cameras"),
            Some(Vec::new()),
            "an omitted zero_or_more binding resolves to an explicit empty set"
        );
    }

    /// A `zero_or_more` slot bound to an explicit empty array is the same
    /// valid empty set as omitting the binding entirely.
    #[test]
    fn zero_or_more_empty_array_is_a_valid_empty_set() {
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: {
                    main: "prod1",
                    wrist_camera: "prod1",
                    cameras: ["prod1"],
                    spare_cameras: []
                }
            }]"#,
        );
        let depends_on = all_cardinalities_depends_on();
        let prod_instances = parse_instances(r#"[{ instance_id: "prod1" }]"#);
        let items = vec![
            item("cons", "v1", &cons_instances, Some(&depends_on)),
            item("camera", "v1", &prod_instances, None),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert!(out.errors.is_empty(), "unexpected errors: {:?}", out.errors);
        assert_eq!(
            slot_binding(&out, "cons1", "spare_cameras"),
            Some(Vec::new())
        );
        assert_eq!(
            slot_binding(&out, "cons1", "cameras"),
            single(TEST_CORE, "prod1"),
            "a single-element array is valid on a multi slot"
        );
    }

    /// Rule 2: an array on a scalar slot is rejected, single-element and
    /// empty arrays included; the value shape must mirror the cardinality,
    /// and the error names the slot's actual cardinality rather than
    /// assuming the scalar one is spelled `one`.
    #[test]
    fn rule2_array_on_a_scalar_slot_is_rejected() {
        // Per case: the slot under test bound as an array, its scalar sibling
        // validly bound, so the shape violation is the only error.
        for (link_id, cardinality, sibling) in [
            ("main", Cardinality::One, r#"wrist: "prod1""#),
            ("wrist", Cardinality::ZeroOrOne, r#"main: "prod1""#),
        ] {
            for producers in [r#"["prod1", "prod2"]"#, r#"["prod1"]"#, r"[]"] {
                let cons_instances = parse_instances(&format!(
                    r#"[{{
                        instance_id: "cons1",
                        links: {{ {sibling}, {link_id}: {producers} }}
                    }}]"#
                ));
                let depends_on = parse_depends_on(
                    r#"{
                        nodes: [
                            { name: "camera", tag: "v1", link_id: "main" },
                            { name: "camera", tag: "v1", link_id: "wrist", cardinality: "zero_or_one" }
                        ]
                    }"#,
                );
                let prod_instances = parse_instances(
                    r#"[
                        { instance_id: "prod1" },
                        { instance_id: "prod2" }
                    ]"#,
                );
                let items = vec![
                    item("cons", "v1", &cons_instances, Some(&depends_on)),
                    item("camera", "v1", &prod_instances, None),
                ];
                let out = validate_bindings(&items, &all_local(), &no_copies());
                assert_eq!(
                    out.errors.len(),
                    1,
                    "slot {link_id}, value {producers}: {:?}",
                    out.errors
                );
                let ParsingError::BindingArrayOnScalarSlot {
                    owner_instance_id,
                    binding,
                    cardinality: actual_cardinality,
                } = &out.errors[0]
                else {
                    panic!(
                        "expected BindingArrayOnScalarSlot for {link_id} {producers}, got {:?}",
                        out.errors[0]
                    );
                };
                assert_eq!(owner_instance_id, "cons1");
                assert_eq!(binding, link_id);
                assert_eq!(
                    *actual_cardinality, cardinality,
                    "the error must name the slot's own cardinality"
                );
                assert!(
                    !out.slot_bindings["cons1"].contains_key(link_id),
                    "a shape-rejected slot must not resolve"
                );
            }
        }
    }

    /// Rule 2: a scalar on a multi slot is rejected for both multi
    /// cardinalities; the error names the slot's cardinality.
    #[test]
    fn rule2_scalar_on_a_multi_slot_is_rejected() {
        // Per case: the slot under test bound as a scalar, the other two
        // slots validly bound.
        for (link_id, cardinality, cons_json) in [
            (
                "cameras",
                Cardinality::OneOrMore,
                r#"[{
                    instance_id: "cons1",
                    links: { main: "prod1", wrist_camera: "prod1", cameras: "prod1", spare_cameras: [] }
                }]"#,
            ),
            (
                "spare_cameras",
                Cardinality::ZeroOrMore,
                r#"[{
                    instance_id: "cons1",
                    links: { main: "prod1", wrist_camera: "prod1", cameras: ["prod1"], spare_cameras: "prod1" }
                }]"#,
            ),
        ] {
            let cons_instances = parse_instances(cons_json);
            let depends_on = all_cardinalities_depends_on();
            let prod_instances = parse_instances(r#"[{ instance_id: "prod1" }]"#);
            let items = vec![
                item("cons", "v1", &cons_instances, Some(&depends_on)),
                item("camera", "v1", &prod_instances, None),
            ];
            let out = validate_bindings(&items, &all_local(), &no_copies());
            assert_eq!(out.errors.len(), 1, "slot {link_id}: {:?}", out.errors);
            let ParsingError::BindingScalarOnMultiSlot {
                owner_instance_id,
                binding,
                cardinality: actual_cardinality,
            } = &out.errors[0]
            else {
                panic!(
                    "expected BindingScalarOnMultiSlot for {link_id}, got {:?}",
                    out.errors[0]
                );
            };
            assert_eq!(owner_instance_id, "cons1");
            assert_eq!(binding, link_id);
            assert_eq!(*actual_cardinality, cardinality);
        }
    }

    /// Rule 2: an empty array on a `one_or_more` slot is a binding entry
    /// whose set misses the minimum of one producer.
    #[test]
    fn rule2_empty_array_on_one_or_more_is_cardinality_unmet() {
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: { main: "prod1", wrist_camera: "prod1", cameras: [], spare_cameras: [] }
            }]"#,
        );
        let depends_on = all_cardinalities_depends_on();
        let prod_instances = parse_instances(r#"[{ instance_id: "prod1" }]"#);
        let items = vec![
            item("cons", "v1", &cons_instances, Some(&depends_on)),
            item("camera", "v1", &prod_instances, None),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert_eq!(out.errors.len(), 1, "errors: {:?}", out.errors);
        let ParsingError::BindingCardinalityUnmet {
            owner_instance_id,
            binding,
        } = &out.errors[0]
        else {
            panic!("expected BindingCardinalityUnmet, got {:?}", out.errors[0]);
        };
        assert_eq!(owner_instance_id, "cons1");
        assert_eq!(binding, "cameras");
    }

    /// An omitted binding is an error for `one`, `zero_or_one` and
    /// `one_or_more` alike (the cardinality table's "omitted binding"
    /// column), each reported with the slot's cardinality; only
    /// `zero_or_more` tolerates it. A `zero_or_one` slot is included on
    /// purpose: its empty state exists but must be written down, so
    /// forgetting the slot stays distinguishable from emptying it.
    #[test]
    fn omitted_bindings_error_per_cardinality() {
        let cons_instances = parse_instances(r#"[{ instance_id: "cons1" }]"#);
        let depends_on = all_cardinalities_depends_on();
        let items = vec![item("cons", "v1", &cons_instances, Some(&depends_on))];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        let unfulfilled: Vec<(&str, Cardinality)> = out
            .errors
            .iter()
            .map(|e| match e {
                ParsingError::BindingSlotUnfulfilled(info) => {
                    (info.link_id.as_str(), info.cardinality)
                }
                other => panic!("expected only BindingSlotUnfulfilled, got {other:?}"),
            })
            .collect();
        assert_eq!(
            unfulfilled,
            [
                ("cameras", Cardinality::OneOrMore),
                ("main", Cardinality::One),
                ("wrist_camera", Cardinality::ZeroOrOne),
            ],
            "one error per non-zero_or_more slot, in link_id order"
        );
        assert_eq!(
            slot_binding(&out, "cons1", "spare_cameras"),
            Some(Vec::new()),
            "the zero_or_more slot still resolves to its empty set"
        );

        // Each remedy fits its own slot: the `zero_or_one` slot is offered the
        // vacancy spelling, the `one` slot the manifest key that would earn
        // it, and the `one_or_more` slot the cardinality whose empty state is
        // an omitted key.
        let message_for = |link_id: &str| {
            out.errors
                .iter()
                .find_map(|error| match error {
                    ParsingError::BindingSlotUnfulfilled(info) if info.link_id == link_id => {
                        Some(info.to_string())
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no unfulfilled error for `{link_id}`"))
        };
        let wrist = message_for("wrist_camera");
        assert!(
            wrist.contains("--vacant-link 'wrist_camera=<why>'")
                && wrist.contains("links: { wrist_camera: \"<producer_instance_id>\" }"),
            "a zero_or_one slot is offered both a binding and a vacancy: {wrist}"
        );
        let main = message_for("main");
        assert!(
            main.contains("cardinality: \"zero_or_one\"") && main.contains("vacant"),
            "a one slot is pointed at the manifest key that earns an empty state: {main}"
        );
        let cameras = message_for("cameras");
        assert!(
            cameras.contains("cardinality: \"zero_or_more\"")
                && cameras.contains("links: { cameras: [\"<producer_instance_id>\", ...] }")
                && !cameras.contains("vacant"),
            "a one_or_more slot takes an array, and its empty state is an omitted key: {cameras}"
        );
    }

    /// A `zero_or_one` slot the deployment wrote `{ vacant: "<why>" }`
    /// resolves to an explicit empty set, the same value a `zero_or_more`
    /// slot with no binding resolves to. The reason itself stays a launcher
    /// artifact: what reaches the node is the empty set.
    #[test]
    fn vacant_zero_or_one_slot_resolves_to_an_explicit_empty_set() {
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: {
                    main: "prod1",
                    wrist_camera: { vacant: "this rig has no wrist camera" },
                    cameras: ["prod1"]
                }
            }]"#,
        );
        let depends_on = all_cardinalities_depends_on();
        let prod_instances = parse_instances(r#"[{ instance_id: "prod1" }]"#);
        let items = vec![
            item("cons", "v1", &cons_instances, Some(&depends_on)),
            item("camera", "v1", &prod_instances, None),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert!(out.errors.is_empty(), "unexpected errors: {:?}", out.errors);
        assert_eq!(
            slot_binding(&out, "cons1", "wrist_camera"),
            Some(Vec::new()),
            "a written vacancy is the slot's empty set, not an absent entry"
        );
        assert_eq!(
            slot_binding(&out, "cons1", "main"),
            single(TEST_CORE, "prod1")
        );
    }

    /// A bound `zero_or_one` slot takes a scalar, like a `one` slot, and
    /// resolves to that one producer.
    #[test]
    fn bound_zero_or_one_slot_resolves_to_its_single_producer() {
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: { main: "prod1", wrist_camera: "prod2", cameras: ["prod1"] }
            }]"#,
        );
        let depends_on = all_cardinalities_depends_on();
        let prod_instances = parse_instances(
            r#"[
                { instance_id: "prod1" },
                { instance_id: "prod2" }
            ]"#,
        );
        let items = vec![
            item("cons", "v1", &cons_instances, Some(&depends_on)),
            item("camera", "v1", &prod_instances, None),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert!(out.errors.is_empty(), "unexpected errors: {:?}", out.errors);
        assert_eq!(
            slot_binding(&out, "cons1", "wrist_camera"),
            single(TEST_CORE, "prod2")
        );
    }

    /// CLI flag occurrences (shape-less `Selection::Flags`) accumulate
    /// on a multi slot in flag order and stay a hard error on a `one`
    /// slot; a single occurrence is valid everywhere it meets the minimum.
    #[test]
    fn flag_occurrences_check_count_not_shape() {
        let depends_on = all_cardinalities_depends_on();
        let prod_instances = parse_instances(
            r#"[
                { instance_id: "prod1" },
                { instance_id: "prod2" }
            ]"#,
        );

        // Accumulated flags on the multi slot, one flag on each scalar slot.
        let mut valid = DeploymentInstance::empty(Name::new("cons1").unwrap());
        valid.links.insert("main".to_string(), flags(&["prod1"]));
        valid
            .links
            .insert("wrist_camera".to_string(), flags(&["prod2"]));
        valid
            .links
            .insert("cameras".to_string(), flags(&["prod2", "prod1"]));
        let valid_instances = vec![valid];
        let items = vec![
            item("cons", "v1", &valid_instances, Some(&depends_on)),
            item("camera", "v1", &prod_instances, None),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert!(out.errors.is_empty(), "unexpected errors: {:?}", out.errors);
        assert_eq!(
            slot_binding(&out, "cons1", "main"),
            single(TEST_CORE, "prod1")
        );
        assert_eq!(
            slot_binding(&out, "cons1", "cameras"),
            Some(vec![
                ProducerRef::new(TEST_CORE, "prod2"),
                ProducerRef::new(TEST_CORE, "prod1"),
            ]),
            "flag occurrence order must be preserved"
        );

        // Two flags on the `one` slot: hard error naming the count.
        let mut repeated = DeploymentInstance::empty(Name::new("cons1").unwrap());
        repeated
            .links
            .insert("main".to_string(), flags(&["prod1", "prod2"]));
        repeated
            .links
            .insert("wrist_camera".to_string(), flags(&["prod2"]));
        repeated
            .links
            .insert("cameras".to_string(), flags(&["prod1"]));
        let repeated_instances = vec![repeated];
        let items = vec![
            item("cons", "v1", &repeated_instances, Some(&depends_on)),
            item("camera", "v1", &prod_instances, None),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert_eq!(out.errors.len(), 1, "errors: {:?}", out.errors);
        let ParsingError::BindingSingleSlotMultipleTargets {
            owner_instance_id,
            binding,
            cardinality,
            target_count,
        } = &out.errors[0]
        else {
            panic!(
                "expected BindingSingleSlotMultipleTargets, got {:?}",
                out.errors[0]
            );
        };
        assert_eq!(owner_instance_id, "cons1");
        assert_eq!(binding, "main");
        assert_eq!(*cardinality, Cardinality::One);
        assert_eq!(*target_count, 2);

        // The CLI never constructs an empty Flags value, but programmatic
        // callers still go through the same cardinality check.
        let mut empty = DeploymentInstance::empty(Name::new("cons1").unwrap());
        empty.links.insert("main".to_string(), flags(&["prod1"]));
        empty
            .links
            .insert("wrist_camera".to_string(), flags(&["prod2"]));
        empty.links.insert("cameras".to_string(), flags(&[]));
        let empty_instances = vec![empty];
        let items = vec![
            item("cons", "v1", &empty_instances, Some(&depends_on)),
            item("camera", "v1", &prod_instances, None),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert_matches!(
            out.errors.as_slice(),
            [ParsingError::BindingCardinalityUnmet { binding, .. }] if binding == "cameras");
    }

    /// Rule 3 runs per bound instance on a multi slot: one bad target
    /// among good ones reports exactly that target, and the slot resolves
    /// nothing (all-or-nothing) while other slots still resolve.
    #[test]
    fn rule3_checks_each_target_of_a_multi_slot() {
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: {
                    main: "prod1",
                    wrist_camera: "prod1",
                    cameras: ["prod1", "actually_lidar", "ghost"]
                }
            }]"#,
        );
        let depends_on = all_cardinalities_depends_on();
        let prod_instances = parse_instances(r#"[{ instance_id: "prod1" }]"#);
        let lidar_instances = parse_instances(r#"[{ instance_id: "actually_lidar" }]"#);
        let items = vec![
            item("cons", "v1", &cons_instances, Some(&depends_on)),
            item("camera", "v1", &prod_instances, None),
            item("lidar", "v1", &lidar_instances, None),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert_eq!(out.errors.len(), 2, "errors: {:?}", out.errors);
        let ParsingError::BindingTargetMismatch(mismatch) = &out.errors[0] else {
            panic!(
                "expected BindingTargetMismatch first, got {:?}",
                out.errors[0]
            );
        };
        assert_eq!(mismatch.target_instance_id, "actually_lidar");
        assert_eq!(mismatch.actual_name, "lidar");
        let ParsingError::UnknownInstanceId { instance_id, .. } = &out.errors[1] else {
            panic!("expected UnknownInstanceId second, got {:?}", out.errors[1]);
        };
        assert_eq!(instance_id, "ghost");
        let resolved = out.slot_bindings.get("cons1").expect("cons1 resolution");
        assert!(
            !resolved.contains_key("cameras"),
            "a slot with any bad target must resolve nothing"
        );
        assert!(
            resolved.contains_key("main"),
            "unrelated slots still resolve"
        );
    }

    /// Contract-slot conformance also runs per bound instance: every
    /// member of a multi slot must implement the contract.
    #[test]
    fn contract_multi_slot_checks_implements_per_target() {
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: { cameras: ["webcam_1", "not_a_camera"] }
            }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{
                contracts: [{
                    name: "uvc_camera",
                    tag: "v1",
                    link_id: "cameras",
                    cardinality: "one_or_more"
                }]
            }"#,
        );
        let webcam_instances = parse_instances(r#"[{ instance_id: "webcam_1" }]"#);
        let webcam_implements =
            parse_implements(r#"[{ name: "uvc_camera", tag: "v1", link_id: "cam" }]"#);
        let other_instances = parse_instances(r#"[{ instance_id: "not_a_camera" }]"#);
        let items = vec![
            item("cons", "v1", &cons_instances, Some(&depends_on)),
            item_with_implements("webcam", "v1", &webcam_instances, None, &webcam_implements),
            item("other", "v1", &other_instances, None),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert_eq!(out.errors.len(), 1, "errors: {:?}", out.errors);
        let ParsingError::BindingContractNotImplemented(info) = &out.errors[0] else {
            panic!(
                "expected BindingContractNotImplemented, got {:?}",
                out.errors[0]
            );
        };
        assert_eq!(info.target_instance_id, "not_a_camera");
        assert_eq!(info.contract_name, "uvc_camera");
    }

    /// Rule 3: pinned binding whose target deploys the wrong node.
    #[test]
    fn rejects_target_node_mismatch() {
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: { main: "actually_lidar" }
            }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{
                nodes: [{ name: "camera", tag: "v1", link_id: "main" }]
            }"#,
        );
        let prod_instances = parse_instances(r#"[{ instance_id: "actually_lidar" }]"#);
        let items = vec![
            item("cons", "v1", &cons_instances, Some(&depends_on)),
            item("lidar", "v1", &prod_instances, None),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert_eq!(out.errors.len(), 1);
        let ParsingError::BindingTargetMismatch(info) = &out.errors[0] else {
            panic!("expected BindingTargetMismatch, got {:?}", out.errors[0]);
        };
        assert_eq!(info.owner_instance_id, "cons1");
        assert_eq!(info.binding, "main");
        assert_eq!(info.target_instance_id, "actually_lidar");
    }

    /// Contract bindings check the producer's `manifest.implements`
    /// (not just node identity). A producer with no matching
    /// `implements` entry is rejected with
    /// `BindingContractNotImplemented`.
    #[test]
    fn contract_binding_rejects_non_implementing_producer() {
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: { depth: "any_producer" }
            }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{
                nodes: [],
                contracts: [{
                    name: "depth_camera",
                    tag: "v1",
                    link_id: "depth"
                }]
            }"#,
        );
        let prod_instances = parse_instances(r#"[{ instance_id: "any_producer" }]"#);
        let items = vec![
            item("cons", "v1", &cons_instances, Some(&depends_on)),
            item("whatever", "v1", &prod_instances, None),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert_eq!(out.errors.len(), 1, "errors: {:?}", out.errors);
        let ParsingError::BindingContractNotImplemented(info) = &out.errors[0] else {
            panic!(
                "expected BindingContractNotImplemented, got {:?}",
                out.errors[0]
            );
        };
        assert_eq!(info.binding, "depth");
        assert_eq!(info.contract_name, "depth_camera");
        assert_eq!(info.contract_tag, "v1");
        assert_eq!(info.producer_name, "whatever");
        assert_eq!(info.producer_tag, "v1");
    }

    /// Contract dep targets a producer whose `manifest.implements` includes the
    /// requested contract: accepted. The producer's node name is
    /// intentionally different from the contract name so this test
    /// exercises the implements path rather than a coincidental
    /// identity match.
    #[test]
    fn contract_binding_accepts_implementing_producer() {
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: { depth: "webcam_inst_1" }
            }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{
                nodes: [],
                contracts: [{
                    name: "depth_camera",
                    tag: "v1",
                    link_id: "depth"
                }]
            }"#,
        );
        let prod_instances = parse_instances(r#"[{ instance_id: "webcam_inst_1" }]"#);
        let producer_implements =
            parse_implements(r#"[{ name: "depth_camera", tag: "v1", link_id: "cam" }]"#);
        let items = vec![
            item("cons", "v1", &cons_instances, Some(&depends_on)),
            item_with_implements("webcam", "v1", &prod_instances, None, &producer_implements),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert!(out.errors.is_empty(), "unexpected errors: {:?}", out.errors);
        assert_eq!(
            slot_binding(&out, "cons1", "depth"),
            at_slot("webcam_inst_1", "cam")
        );
    }

    /// A well-formed launcher (matching the openarm backbone shape:
    /// every declared contract slot bound) passes with no errors and
    /// every declared slot resolves.
    #[test]
    fn openarm_style_manifest_resolves_all_slots() {
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "backbone_inst_1",
                links: {
                    wrist_left_camera: "depth_cam_inst1",
                    wrist_right_camera: "depth_cam_inst1"
                }
            }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{
                nodes: [],
                contracts: [
                    { name: "depth_camera", tag: "v1", link_id: "wrist_left_camera" },
                    { name: "depth_camera", tag: "v1", link_id: "wrist_right_camera" }
                ]
            }"#,
        );
        let prod_instances = parse_instances(r#"[{ instance_id: "depth_cam_inst1" }]"#);
        // Producer's node name coincidentally matches the contract
        // name+tag, but the validator only honors explicit `manifest.implements`
        // claims; node-identity matching never satisfies a contract
        // slot.
        let producer_implements =
            parse_implements(r#"[{ name: "depth_camera", tag: "v1", link_id: "cam" }]"#);
        let items = vec![
            item(
                "openarm01_backbone",
                "v1",
                &cons_instances,
                Some(&depends_on),
            ),
            item_with_implements(
                "depth_camera",
                "v1",
                &prod_instances,
                None,
                &producer_implements,
            ),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert!(out.errors.is_empty(), "unexpected errors: {:?}", out.errors);
        for link_id in ["wrist_left_camera", "wrist_right_camera"] {
            assert_eq!(
                slot_binding(&out, "backbone_inst_1", link_id),
                at_slot("depth_cam_inst1", "cam")
            );
        }
    }

    /// The same openarm backbone shape with `wrist_right_camera` left out
    /// of the bindings map is rejected by rule 5, naming the slot's
    /// contract.
    #[test]
    fn openarm_style_manifest_rejects_unbound_slot() {
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "backbone_inst_1",
                links: {
                    wrist_left_camera: "depth_cam_inst1"
                }
            }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{
                nodes: [],
                contracts: [
                    { name: "depth_camera", tag: "v1", link_id: "wrist_left_camera" },
                    { name: "depth_camera", tag: "v1", link_id: "wrist_right_camera" }
                ]
            }"#,
        );
        let prod_instances = parse_instances(r#"[{ instance_id: "depth_cam_inst1" }]"#);
        let producer_implements =
            parse_implements(r#"[{ name: "depth_camera", tag: "v1", link_id: "cam" }]"#);
        let items = vec![
            item(
                "openarm01_backbone",
                "v1",
                &cons_instances,
                Some(&depends_on),
            ),
            item_with_implements(
                "depth_camera",
                "v1",
                &prod_instances,
                None,
                &producer_implements,
            ),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert_eq!(
            out.errors.len(),
            1,
            "expected one error, got {:?}",
            out.errors
        );
        let ParsingError::BindingSlotUnfulfilled(info) = &out.errors[0] else {
            panic!("expected BindingSlotUnfulfilled, got {:?}", out.errors[0]);
        };
        assert_eq!(info.owner_instance_id, "backbone_inst_1");
        assert_eq!(info.link_id, "wrist_right_camera");
        assert_eq!(info.slot_kind, SlotKind::Contract);
        assert_eq!(info.slot_name, "depth_camera");
        assert_eq!(info.slot_tag, "v1");
    }

    /// An "inert" item (`depends_on: None`) contributes no slots of its
    /// own; it represents a node whose bindings were already resolved at
    /// spawn time. Its instances and `implements` must still feed the
    /// producer-lookup index so a live consumer in the same
    /// `validate_bindings` call can satisfy node / contract deps against
    /// them.
    ///
    /// This locks in the contract that
    /// `peppy::commands::node::run::validate_links_against_stack`
    /// relies on when it folds already-running stack nodes into the
    /// validator snapshot without re-checking their bindings.
    #[test]
    fn inert_item_with_no_depends_on_remains_a_producer() {
        // Live consumer with a node dep + a contract dep.
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: { cam: "node_prod_inst", depth: "contract_prod_inst" }
            }]"#,
        );
        let cons_depends_on = parse_depends_on(
            r#"{
                nodes: [{ name: "camera", tag: "v1", link_id: "cam" }],
                contracts: [{ name: "depth_camera", tag: "v1", link_id: "depth" }]
            }"#,
        );

        // Inert node producer: depends_on omitted entirely, even though
        // it WOULD declare deps in real life.
        let node_prod_instances = parse_instances(r#"[{ instance_id: "node_prod_inst" }]"#);

        // Inert contract producer: same shape, plus an `implements`
        // entry that should still match the consumer's contract dep.
        let contract_prod_instances = parse_instances(r#"[{ instance_id: "contract_prod_inst" }]"#);
        let contract_prod_implements =
            parse_implements(r#"[{ name: "depth_camera", tag: "v1", link_id: "cam" }]"#);

        let items = vec![
            item("cons", "v1", &cons_instances, Some(&cons_depends_on)),
            // Inert items: depends_on intentionally `None`.
            item("camera", "v1", &node_prod_instances, None),
            item_with_implements(
                "webcam",
                "v1",
                &contract_prod_instances,
                None,
                &contract_prod_implements,
            ),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert!(out.errors.is_empty(), "unexpected errors: {:?}", out.errors);
        assert_eq!(
            slot_binding(&out, "cons1", "cam"),
            single(TEST_CORE, "node_prod_inst")
        );
        assert_eq!(
            slot_binding(&out, "cons1", "depth"),
            at_slot("contract_prod_inst", "cam")
        );
    }

    /// Defensive: an instance lookup miss for a binding target.
    #[test]
    fn rejects_binding_whose_target_is_unknown_to_planner() {
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: { main: "ghost_producer" }
            }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{
                nodes: [{ name: "camera", tag: "v1", link_id: "main" }]
            }"#,
        );
        let items = vec![item("cons", "v1", &cons_instances, Some(&depends_on))];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert_eq!(out.errors.len(), 1);
        let ParsingError::UnknownInstanceId {
            owner_instance_id,
            link,
            instance_id,
        } = &out.errors[0]
        else {
            panic!("expected UnknownInstanceId, got {:?}", out.errors[0]);
        };
        assert_eq!(owner_instance_id, "cons1");
        assert_eq!(link, "main");
        assert_eq!(instance_id, "ghost_producer");
    }

    /// Rule 4: stack-wide `instance_id` duplicate across different
    /// (`node_name`, `node_tag`).
    #[test]
    fn rule4_rejects_stack_wide_duplicate_instance_id() {
        let camera_instances = parse_instances(r#"[{ instance_id: "shared_inst" }]"#);
        let lidar_instances = parse_instances(r#"[{ instance_id: "shared_inst" }]"#);
        let items = vec![
            item("camera", "v1", &camera_instances, None),
            item("lidar", "v1", &lidar_instances, None),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert_eq!(out.errors.len(), 1, "errors: {:?}", out.errors);
        let ParsingError::DuplicateInstanceIdAcrossStack(info) = &out.errors[0] else {
            panic!(
                "expected DuplicateInstanceIdAcrossStack, got {:?}",
                out.errors[0]
            );
        };
        assert_eq!(info.instance_id, "shared_inst");
        assert_eq!(info.name_a, "camera");
        assert_eq!(info.tag_a, "v1");
        assert_eq!(info.name_b, "lidar");
        assert_eq!(info.tag_b, "v1");
    }

    /// Stack-wide check reports duplicate `instance_id`s even when the
    /// colliding entries share the same `(name, tag)`. In real parsing
    /// the deserializer's `deserialize_instances` rejects intra-array
    /// duplicates before they reach the validator, but the validator
    /// cannot distinguish that case from two separate planned items that
    /// happen to share `(name, tag)`, so it reports defensively rather
    /// than silently letting `build_instance_lookup` resolve by first
    /// insertion.
    #[test]
    fn rule4_reports_duplicate_instance_id_even_for_same_name_tag() {
        let camera_instances = parse_instances(
            r#"[
                { instance_id: "shared_inst" },
                { instance_id: "shared_inst" }
            ]"#,
        );
        let items = vec![item("camera", "v1", &camera_instances, None)];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert_eq!(out.errors.len(), 1, "errors: {:?}", out.errors);
        let ParsingError::DuplicateInstanceIdAcrossStack(info) = &out.errors[0] else {
            panic!(
                "expected DuplicateInstanceIdAcrossStack, got {:?}",
                out.errors[0]
            );
        };
        assert_eq!(info.instance_id, "shared_inst");
        assert_eq!(info.name_a, "camera");
        assert_eq!(info.tag_a, "v1");
        assert_eq!(info.name_b, "camera");
        assert_eq!(info.tag_b, "v1");
    }

    /// Errors aggregate (no short-circuit) within `validate_bindings`: a bad
    /// target on one binding slot does not stop a sibling slot from being
    /// checked, so both unknown targets surface.
    #[test]
    fn aggregates_multiple_errors() {
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: { extra: "ghost", main: "also_ghost" }
            }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{
                nodes: [
                    { name: "camera", tag: "v1", link_id: "main" },
                    { name: "camera", tag: "v1", link_id: "extra" }
                ]
            }"#,
        );
        let prod_instances = parse_instances(r#"[{ instance_id: "prod1" }]"#);
        let items = vec![
            item("cons", "v1", &cons_instances, Some(&depends_on)),
            item("camera", "v1", &prod_instances, None),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert_eq!(
            out.errors.len(),
            2,
            "expected two UnknownInstanceId errors, got {:?}",
            out.errors
        );
        assert!(
            out.errors
                .iter()
                .all(|e| matches!(e, ParsingError::UnknownInstanceId { .. })),
            "both slots' bad targets should surface: {:?}",
            out.errors
        );
    }

    /// `implements` matching is strict on `(name, tag)`: a producer
    /// declaring a different tag for the same contract name is
    /// rejected.
    #[test]
    fn contract_dep_with_wrong_tag_in_implements_is_rejected() {
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: { depth: "webcam_inst_1" }
            }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{
                nodes: [],
                contracts: [{
                    name: "depth_camera",
                    tag: "v1",
                    link_id: "depth"
                }]
            }"#,
        );
        let prod_instances = parse_instances(r#"[{ instance_id: "webcam_inst_1" }]"#);
        let producer_implements =
            parse_implements(r#"[{ name: "depth_camera", tag: "v2", link_id: "cam" }]"#);
        let items = vec![
            item("cons", "v1", &cons_instances, Some(&depends_on)),
            item_with_implements("webcam", "v1", &prod_instances, None, &producer_implements),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert_eq!(out.errors.len(), 1, "errors: {:?}", out.errors);
        let ParsingError::BindingContractNotImplemented(info) = &out.errors[0] else {
            panic!(
                "expected BindingContractNotImplemented, got {:?}",
                out.errors[0]
            );
        };
        assert_eq!(info.contract_tag, "v1");
        assert_eq!(info.producer_name, "webcam");
    }

    /// A producer declaring multiple `implements` entries can satisfy
    /// any of them. Two consumers (each asking for a different
    /// contract) both successfully bind to the same producer.
    #[test]
    fn producer_with_multiple_implements_can_satisfy() {
        let depth_consumer = parse_instances(
            r#"[{
                instance_id: "depth_cons",
                links: { feed: "multi_prod" }
            }]"#,
        );
        let depth_deps = parse_depends_on(
            r#"{
                nodes: [],
                contracts: [{
                    name: "depth_camera",
                    tag: "v1",
                    link_id: "feed"
                }]
            }"#,
        );
        let uvc_consumer = parse_instances(
            r#"[{
                instance_id: "uvc_cons",
                links: { feed: "multi_prod" }
            }]"#,
        );
        let uvc_deps = parse_depends_on(
            r#"{
                nodes: [],
                contracts: [{
                    name: "uvc_camera",
                    tag: "v1",
                    link_id: "feed"
                }]
            }"#,
        );
        let prod_instances = parse_instances(r#"[{ instance_id: "multi_prod" }]"#);
        let producer_implements = parse_implements(
            r#"[
                { name: "depth_camera", tag: "v1", link_id: "depth" },
                { name: "uvc_camera", tag: "v1", link_id: "uvc" }
            ]"#,
        );
        let items = vec![
            item("depth_cons_node", "v1", &depth_consumer, Some(&depth_deps)),
            item("uvc_cons_node", "v1", &uvc_consumer, Some(&uvc_deps)),
            item_with_implements(
                "multi_camera",
                "v1",
                &prod_instances,
                None,
                &producer_implements,
            ),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert!(out.errors.is_empty(), "unexpected errors: {:?}", out.errors);
        assert_eq!(
            slot_binding(&out, "depth_cons", "feed"),
            at_slot("multi_prod", "depth")
        );
        assert_eq!(
            slot_binding(&out, "uvc_cons", "feed"),
            at_slot("multi_prod", "uvc")
        );
    }

    /// Pairing slots are not binding slots: a required pairing slot with
    /// no binding produces no error and no slot entry here (the pairing
    /// validator owns that surface).
    #[test]
    fn pairing_slots_are_invisible_to_binding_validation() {
        let cons_instances = parse_instances(r#"[{ instance_id: "ctrl_1" }]"#);
        let depends_on = parse_depends_on(
            r#"{
                pairings: [{ name: "arm_link", tag: "v1", role: "controller", link_id: "arm" }]
            }"#,
        );
        let items = vec![item(
            "arm_controller",
            "v1",
            &cons_instances,
            Some(&depends_on),
        )];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert!(out.errors.is_empty(), "unexpected errors: {:?}", out.errors);
        assert!(out.slot_bindings.is_empty());
    }

    /// Stamping: every producer reference the validator emits carries the core
    /// node ITS OWN producer runs on, not the one the launch was sent to.
    ///
    /// This is the single point where the instance-only `--link` syntax
    /// becomes a wire-complete address, and it is what lets one consumer read
    /// a local producer and a remote one through identically-spelled links.
    #[test]
    fn each_resolved_binding_is_stamped_with_its_own_producers_core_node() {
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: { main: "prod1", extra: "prod2" }
            }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{
                nodes: [
                    { name: "camera", tag: "v1", link_id: "main" },
                    { name: "camera", tag: "v1", link_id: "extra" }
                ]
            }"#,
        );
        let prod_instances = parse_instances(
            r#"[
                { instance_id: "prod1" },
                { instance_id: "prod2" }
            ]"#,
        );
        let items = vec![
            item("cons", "v1", &cons_instances, Some(&depends_on)),
            item("camera", "v1", &prod_instances, None),
        ];
        // `prod2` is placed on another machine; `prod1` and the consumer stay
        // on the coordinator. The launcher text above names both producers
        // identically, which is the point: placement is declared once on the
        // instance and never repeated at the point of use.
        let placements = Placements::new(
            core_node("daemon_west"),
            BTreeMap::from([("prod2".to_owned(), core_node("daemon_east"))]),
        );
        let out = validate_bindings(&items, &placements, &no_copies());
        assert!(out.errors.is_empty(), "unexpected errors: {:?}", out.errors);
        let resolved = out.slot_bindings.get("cons1").expect("cons1 bindings");
        assert_eq!(resolved.len(), 2, "both slots must resolve");
        assert_eq!(
            resolved["main"].as_slice()[0].producer.core_node,
            "daemon_west"
        );
        assert_eq!(
            resolved["extra"].as_slice()[0].producer.core_node,
            "daemon_east"
        );
    }

    /// A member is stamped with the copy that minted its instance, and a
    /// member the launcher deploys outside any copy with none, in the order
    /// the binding lists them.
    #[test]
    fn each_member_carries_the_copy_its_instance_belongs_to() {
        let cons_instances = parse_instances(
            r#"[{ instance_id: "cons1", links: { cameras: ["hub_cam", "alpha_cam", "bravo_cam"] } }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{ nodes: [{ name: "camera", tag: "v1", link_id: "cameras", cardinality: "one_or_more" }] }"#,
        );
        let prod_instances = parse_instances(
            r#"[{ instance_id: "hub_cam" }, { instance_id: "alpha_cam" }, { instance_id: "bravo_cam" }]"#,
        );
        let items = vec![
            item("cons", "v1", &cons_instances, Some(&depends_on)),
            item("camera", "v1", &prod_instances, None),
        ];
        let copies = CopyMembership::of(&[copy_of("alpha", &["cam"]), copy_of("bravo", &["cam"])]);
        let out = validate_bindings(&items, &all_local(), &copies);
        assert!(out.errors.is_empty(), "unexpected errors: {:?}", out.errors);
        assert_eq!(
            out.slot_bindings["cons1"]["cameras"]
                .iter()
                .map(|member| (
                    member.producer.instance_id.as_str(),
                    member
                        .copy
                        .as_ref()
                        .map(|copy| (copy.name.as_str(), copy.instance_id.as_str()))
                ))
                .collect::<Vec<_>>(),
            [
                ("hub_cam", None),
                ("alpha_cam", Some(("alpha", "cam"))),
                ("bravo_cam", Some(("bravo", "cam")))
            ]
        );
    }

    /// The resolution of `links`, the link value of a `zero_or_more` contract
    /// slot `cams`, against an instance `rig` whose node implements the contract
    /// at the scalar slots `left` and `right` and at `mounts`, which offers named
    /// endpoints, and against an instance `webcam` that implements it once.
    fn resolve_cams(links: &str) -> ValidatedBindings {
        let consumer = parse_instances(&format!(
            r#"[{{ instance_id: "viewer", links: {{ cams: {links} }} }}]"#
        ));
        let depends_on = parse_depends_on(
            r#"{ contracts: [
                { name: "camera", tag: "v1", link_id: "cams", cardinality: "zero_or_more" }
            ] }"#,
        );
        let rig = parse_instances(r#"[{ instance_id: "rig" }]"#);
        let rig_implements = parse_implements(
            r#"[
                { name: "camera", tag: "v1", link_id: "left" },
                { name: "camera", tag: "v1", link_id: "right" },
                { name: "camera", tag: "v1", link_id: "mounts", cardinality: "zero_or_more" },
                { name: "lidar", tag: "v1", link_id: "sweep" }
            ]"#,
        );
        let webcam = parse_instances(r#"[{ instance_id: "webcam" }]"#);
        let webcam_implements = parse_implements(
            r#"[
                { name: "camera", tag: "v1", link_id: "cam" },
                { name: "camera", tag: "v1", link_id: "extra", cardinality: "zero_or_more" }
            ]"#,
        );
        let items = vec![
            item("viewer", "v1", &consumer, Some(&depends_on)),
            item_with_implements("rig", "v1", &rig, None, &rig_implements),
            item_with_implements("webcam", "v1", &webcam, None, &webcam_implements),
        ];
        validate_bindings(&items, &all_local(), &no_copies())
    }

    /// Each target of a contract slot settles on one endpoint: the one it
    /// names, or the one scalar slot of an instance that names none. An endpoint
    /// offered for a copy belongs to that copy, on whichever instance.
    #[test]
    fn a_contract_target_settles_on_one_endpoint() {
        let out = resolve_cams(
            r#"["webcam", "rig/left", "rig/right", "rig/mounts/mast", "rig/mounts/alpha.mast"]"#,
        );
        assert!(out.errors.is_empty(), "unexpected errors: {:?}", out.errors);
        assert_eq!(
            out.slot_bindings["viewer"]["cams"]
                .iter()
                .map(|member| (
                    member.producer.link_target(),
                    member
                        .copy
                        .as_ref()
                        .map(|copy| (copy.name.as_str(), copy.instance_id.as_str()))
                ))
                .collect::<Vec<_>>(),
            [
                ("webcam/cam".to_owned(), None),
                ("rig/left".to_owned(), None),
                ("rig/right".to_owned(), None),
                ("rig/mounts/mast".to_owned(), None),
                ("rig/mounts/alpha.mast".to_owned(), Some(("alpha", "mast"))),
            ]
        );
    }

    #[test]
    fn a_target_that_settles_on_no_endpoint_is_refused() {
        let slots = |slots: &[&str]| slots.iter().map(ToString::to_string).collect::<Vec<_>>();
        for (links, refused, problem) in [
            (
                r#"["rig"]"#,
                "rig",
                EndpointProblem::SeveralSlots {
                    slots: slots(&["left", "right"]),
                },
            ),
            (
                r#"["rig/sweep"]"#,
                "rig/sweep",
                EndpointProblem::UnknownSlot {
                    contract: "camera:v1".to_owned(),
                    slots: slots(&["left", "right", "mounts"]),
                },
            ),
            (
                r#"["rig/mounts"]"#,
                "rig/mounts",
                EndpointProblem::SlotOfMembersOpen {
                    slots: slots(&["mounts"]),
                },
            ),
            (
                r#"["rig/left/mast"]"#,
                "rig/left/mast",
                EndpointProblem::MemberOfScalar,
            ),
            (
                r#"["webcam", "webcam/cam"]"#,
                "webcam/cam",
                EndpointProblem::Repeated,
            ),
        ] {
            let out = resolve_cams(links);
            let [ParsingError::LinkTargetEndpoint(error)] = out.errors.as_slice() else {
                panic!("{links}: {:?}", out.errors);
            };
            assert_eq!(error.target.to_string(), refused);
            assert_eq!(error.problem, problem);
            assert_eq!(
                error.to_string(),
                format!("link `cams` on instance `viewer`: target `{refused}` {problem}")
            );
            assert!(out.slot_bindings.is_empty(), "{links}");
        }
    }

    /// An instance that implements the contract only as named endpoints leaves a
    /// target that names none of them open.
    #[test]
    fn an_instance_of_named_endpoints_needs_one_named() {
        let consumer = parse_instances(r#"[{ instance_id: "viewer", links: { cam: "sim" } }]"#);
        let depends_on =
            parse_depends_on(r#"{ contracts: [{ name: "camera", tag: "v1", link_id: "cam" }] }"#);
        let sim = parse_instances(r#"[{ instance_id: "sim" }]"#);
        let implements = parse_implements(
            r#"[{ name: "camera", tag: "v1", link_id: "cams", cardinality: "zero_or_more" }]"#,
        );
        let items = vec![
            item("viewer", "v1", &consumer, Some(&depends_on)),
            item_with_implements("sim", "v1", &sim, None, &implements),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert_eq!(out.errors.len(), 1, "unexpected errors: {:?}", out.errors);
        assert_eq!(
            out.errors[0].to_string(),
            "link `cam` on instance `viewer`: target `sim` names no endpoint, and the contract is \
             offered as named endpoints at: `cams`. Write `<instance>/<slot>/<endpoint>`"
        );
    }

    /// A node slot links to the instance itself, so its target names no slot.
    #[test]
    fn a_node_slot_takes_no_endpoint() {
        let consumer =
            parse_instances(r#"[{ instance_id: "cons1", links: { main: "prod1/left" } }]"#);
        let depends_on =
            parse_depends_on(r#"{ nodes: [{ name: "camera", tag: "v1", link_id: "main" }] }"#);
        let producer = parse_instances(r#"[{ instance_id: "prod1" }]"#);
        let items = vec![
            item("cons", "v1", &consumer, Some(&depends_on)),
            item("camera", "v1", &producer, None),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        let [ParsingError::LinkTargetEndpoint(error)] = out.errors.as_slice() else {
            panic!("{:?}", out.errors);
        };
        assert_eq!(error.problem, EndpointProblem::OnNode);
    }

    /// Rule 6: a copy filling a once-per-copy slot with two of its own
    /// instances is refused, naming both by the ids its fragment wrote.
    #[test]
    fn a_copy_filling_a_once_per_copy_slot_twice_is_refused() {
        let cons_instances = parse_instances(
            r#"[{ instance_id: "cons1", links: { limbs: ["alpha_left", "alpha_right"] } }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{ nodes: [
                { name: "backbone", tag: "v1", link_id: "limbs", cardinality: "zero_or_more" }
            ] }"#,
        );
        let prod_instances =
            parse_instances(r#"[{ instance_id: "alpha_left" }, { instance_id: "alpha_right" }]"#);
        let addressing = by_copy(&["limbs"]);
        let items = vec![
            item_addressed(
                "cons",
                "v1",
                &cons_instances,
                Some(&depends_on),
                &addressing,
            ),
            item("backbone", "v1", &prod_instances, None),
        ];
        let copies = CopyMembership::of(&[copy_of("alpha", &["left", "right"])]);
        let out = validate_bindings(&items, &all_local(), &copies);
        assert_eq!(out.errors.len(), 1, "unexpected errors: {:?}", out.errors);
        assert_eq!(
            out.errors[0].to_string(),
            "copy `alpha` fills `cons1.links.limbs` with 2 instances (`left`, `right`), and \
             `limbs` holds one member per copy. Name one of them under `limbs` in the option's \
             `add_links`"
        );
    }

    /// Rule 6: a member the launcher deploys outside every copy is refused
    /// on a slot whose consumer addresses its members by copy, whether or
    /// not that slot holds one member per copy.
    #[test]
    fn a_member_outside_every_copy_is_refused() {
        let cons_instances =
            parse_instances(r#"[{ instance_id: "cons1", links: { cameras: ["the_camera"] } }]"#);
        let depends_on = parse_depends_on(
            r#"{ nodes: [
                { name: "camera", tag: "v1", link_id: "cameras", cardinality: "zero_or_more" }
            ] }"#,
        );
        let prod_instances = parse_instances(r#"[{ instance_id: "the_camera" }]"#);
        let addressing = by_copy(&[]);
        let items = vec![
            item_addressed(
                "cons",
                "v1",
                &cons_instances,
                Some(&depends_on),
                &addressing,
            ),
            item("camera", "v1", &prod_instances, None),
        ];
        let out = validate_bindings(&items, &all_local(), &no_copies());
        assert_eq!(out.errors.len(), 1, "unexpected errors: {:?}", out.errors);
        assert_eq!(
            out.errors[0].to_string(),
            "`the_camera` fills `cons1.links.cameras` from outside any copy, and every member of \
             `cameras` belongs to a copy. Add it from the launcher's `adjustments` under the copy's \
             option, with `add_links: { cameras: [\"<target>\"] }` on `cons1`, and drop it from \
             `cons1`'s `links`"
        );
    }

    /// Rule 6 holds each copy to one member on the slots the addressing
    /// names, and takes as many as a copy brings on the others.
    #[test]
    fn one_member_per_copy_and_many_on_a_repeatable_slot_are_accepted() {
        let cons_instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: {
                    limbs: ["alpha_backbone", "bravo_backbone"],
                    cameras: ["alpha_wrist_left", "alpha_wrist_right", "bravo_wrist_left"],
                },
            }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{ nodes: [
                { name: "backbone", tag: "v1", link_id: "limbs", cardinality: "zero_or_more" },
                { name: "camera", tag: "v1", link_id: "cameras", cardinality: "zero_or_more" }
            ] }"#,
        );
        let backbones = parse_instances(
            r#"[{ instance_id: "alpha_backbone" }, { instance_id: "bravo_backbone" }]"#,
        );
        let cameras = parse_instances(
            r#"[
                { instance_id: "alpha_wrist_left" },
                { instance_id: "alpha_wrist_right" },
                { instance_id: "bravo_wrist_left" }
            ]"#,
        );
        let addressing = by_copy(&["limbs"]);
        let items = vec![
            item_addressed(
                "cons",
                "v1",
                &cons_instances,
                Some(&depends_on),
                &addressing,
            ),
            item("backbone", "v1", &backbones, None),
            item("camera", "v1", &cameras, None),
        ];
        let copies = CopyMembership::of(&[
            copy_of("alpha", &["backbone", "wrist_left", "wrist_right"]),
            copy_of("bravo", &["backbone", "wrist_left"]),
        ]);
        let out = validate_bindings(&items, &all_local(), &copies);
        assert!(out.errors.is_empty(), "unexpected errors: {:?}", out.errors);
        assert_eq!(out.slot_bindings["cons1"]["limbs"].len(), 2);
        assert_eq!(out.slot_bindings["cons1"]["cameras"].len(), 3);
    }

    /// A consumer that reads its sets whole takes two members of one copy
    /// and members outside every copy alike.
    #[test]
    fn a_consumer_reading_sets_whole_is_untouched_by_rule_6() {
        let cons_instances = parse_instances(
            r#"[{ instance_id: "cons1", links: { limbs: ["alpha_left", "alpha_right", "hub"] } }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{ nodes: [
                { name: "backbone", tag: "v1", link_id: "limbs", cardinality: "zero_or_more" }
            ] }"#,
        );
        let prod_instances = parse_instances(
            r#"[{ instance_id: "alpha_left" }, { instance_id: "alpha_right" }, { instance_id: "hub" }]"#,
        );
        let items = vec![
            item("cons", "v1", &cons_instances, Some(&depends_on)),
            item("backbone", "v1", &prod_instances, None),
        ];
        let copies = CopyMembership::of(&[copy_of("alpha", &["left", "right"])]);
        let out = validate_bindings(&items, &all_local(), &copies);
        assert!(out.errors.is_empty(), "unexpected errors: {:?}", out.errors);
        assert_eq!(out.slot_bindings["cons1"]["limbs"].len(), 3);
    }

    /// A slot that failed an earlier rule resolved nothing, so the rule that
    /// found the fault is the one that reports it.
    #[test]
    fn a_slot_that_failed_an_earlier_rule_is_reported_only_by_that_rule() {
        let cons_instances = parse_instances(
            r#"[{ instance_id: "cons1", links: { limbs: ["alpha_left", "ghost"] } }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{ nodes: [
                { name: "backbone", tag: "v1", link_id: "limbs", cardinality: "zero_or_more" }
            ] }"#,
        );
        let prod_instances = parse_instances(r#"[{ instance_id: "alpha_left" }]"#);
        let addressing = by_copy(&["limbs"]);
        let items = vec![
            item_addressed(
                "cons",
                "v1",
                &cons_instances,
                Some(&depends_on),
                &addressing,
            ),
            item("backbone", "v1", &prod_instances, None),
        ];
        let copies = CopyMembership::of(&[copy_of("alpha", &["left"])]);
        let out = validate_bindings(&items, &all_local(), &copies);
        assert_eq!(out.errors.len(), 1, "unexpected errors: {:?}", out.errors);
        assert_matches!(&out.errors[0], ParsingError::UnknownInstanceId { instance_id, .. } if instance_id == "ghost",
            "got {:?}",
            out.errors[0]
        );
    }

    /// An instance that declared no placement runs on the coordinator, so a
    /// launcher with no `core_nodes` stamps every producer with the
    /// coordinator.
    #[test]
    fn unplaced_producers_are_stamped_with_the_coordinator() {
        let cons_instances =
            parse_instances(r#"[{ instance_id: "cons1", links: { main: "prod1" } }]"#);
        let depends_on =
            parse_depends_on(r#"{ nodes: [{ name: "camera", tag: "v1", link_id: "main" }] }"#);
        let prod_instances = parse_instances(r#"[{ instance_id: "prod1" }]"#);
        let items = vec![
            item("cons", "v1", &cons_instances, Some(&depends_on)),
            item("camera", "v1", &prod_instances, None),
        ];
        let out = validate_bindings(
            &items,
            &Placements::all_on(core_node("daemon_west")),
            &no_copies(),
        );
        assert!(out.errors.is_empty(), "unexpected errors: {:?}", out.errors);
        assert_eq!(
            out.slot_bindings["cons1"]["main"].as_slice()[0]
                .producer
                .core_node,
            "daemon_west"
        );
    }
}
