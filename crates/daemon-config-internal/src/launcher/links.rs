//! Cross-family validation for the unified `links` map.
//!
//! The per-mechanism validators (`bindings`, `pairings`, `observations`) each
//! own the keys that name their own slot kind and silently skip the rest. This
//! pass is the single place that sees every instance of the plan at once, so it
//! owns the rules that need the whole picture rather than one family:
//!   - a `links` key naming no declared slot in any family is
//!     [`ParsingError::LinkUnknownSlot`], and one naming a daemon target,
//!     which the daemon binds itself, is [`ParsingError::LinkToDaemonTarget`];
//!   - a `{ vacant: "<why>" }` value on a slot the node's own manifest does not
//!     declare emptiable is [`ParsingError::LinkVacantInvalid`]. Vacancy is a
//!     two-sided contract: the manifest says a slot MAY run empty
//!     (`cardinality: "zero_or_one"` on a participant, an observer or a
//!     producer-binding slot alike), and the deployment says a specific instance
//!     DOES, and why. A slot the manifest declares required cannot be vacated
//!     at all, and one that already has a spelling for "empty" (`[]`, or an
//!     omitted key on a `zero_or_more` slot) keeps using it, because one
//!     spelling per fact is the point;
//!
//!   - a rate in `framework.topic_rates` for a topic the node of the instance
//!     does not emit is [`ParsingError::TopicRateUnknownTopic`];
//!
//!   - a writer of an endpoint that another writer excludes is
//!     [`ParsingError::WritersExclude`], checked once every binding of the plan
//!     has resolved;
//!
//!   - a clock-dependent connection whose endpoints read different clocks is
//!     [`ParsingError::ClockMismatch`], checked once every binding, pairing
//!     and observation of the plan has resolved.
//!
//! It reuses [`BindingValidationItem`] because that item already carries the
//! full `depends_on` (all three families) and every instance, so callers build
//! no extra item type.

use super::clocks::{ResolvedClocks, validate_clock_connections};
use super::compose::CopyMembership;
use super::types::Placements;
use crate::error::{
    BINDING_EMPTIABLE_KEY, LinkUnknownSlot, OBSERVER_EMPTIABLE_KEY, PARTICIPANT_EMPTIABLE_KEY,
    ParsingError, TopicRateUnknownTopic, VacancyRefusal,
};
use config::node::{Cardinality, DependsOn, EmittedTopic};
use std::collections::BTreeMap;

use super::bindings::{BindingValidationItem, validate_bindings};
use super::observations::{PlannedObservation, observable_pairs, validate_observations};
use super::pairings::{
    AlreadyPairedSlots, ExternallyCoveredSlots, PairingValidationItem, PlannedPairing,
    validate_pairings,
};
use super::writers::validate_writers;

/// Fully resolved output of the unified link-validation pipeline.
#[derive(Debug, Default)]
pub struct ValidatedLinkPlan {
    pub errors: Vec<ParsingError>,
    pub slot_bindings: BTreeMap<String, config::runtime::SlotBindings>,
    pub planned_pairings: Vec<PlannedPairing>,
    pub planned_observations: Vec<PlannedObservation>,
}

/// Runs cross-family validation, producer binding resolution, then pairing
/// and observation resolution in the one required order. Both stack launch
/// and CLI preflight use this entry point so a new rule cannot be wired into
/// one path but omitted from the other.
pub fn validate_link_plan(
    binding_items: &[BindingValidationItem<'_>],
    pairing_items: &[PairingValidationItem<'_>],
    already_paired: &AlreadyPairedSlots,
    externally_covered: &ExternallyCoveredSlots,
    placements: &Placements,
    copies: &CopyMembership,
    clocks: &ResolvedClocks,
) -> ValidatedLinkPlan {
    let mut out = ValidatedLinkPlan {
        errors: validate_link_slots(binding_items),
        ..ValidatedLinkPlan::default()
    };
    out.errors.extend(validate_topic_rates(binding_items));
    if !out.errors.is_empty() {
        return out;
    }

    let bindings = validate_bindings(binding_items, placements, copies);
    if !bindings.errors.is_empty() {
        out.errors = bindings.errors;
        return out;
    }
    out.slot_bindings = bindings.slot_bindings;
    out.errors
        .extend(validate_writers(binding_items, &out.slot_bindings));

    let pairings = validate_pairings(pairing_items, already_paired, externally_covered);
    let observable = observable_pairs(&pairings.planned, already_paired);
    let observations = validate_observations(pairing_items, placements, &observable);
    out.errors.extend(pairings.errors);
    out.errors.extend(observations.errors);
    if !out.errors.is_empty() {
        return out;
    }
    // Last, over the resolved connections: a clock mismatch is a fact about
    // two endpoints, so it needs both of them resolved first.
    out.errors.extend(validate_clock_connections(
        clocks,
        &out.slot_bindings,
        &pairings.planned,
        &observations.planned,
    ));
    if out.errors.is_empty() {
        out.planned_pairings = pairings.planned;
        out.planned_observations = observations.planned;
    }
    out
}

/// Run the cross-family key/vacancy checks over the plan. Returns aggregated
/// errors only; the per-mechanism validators produce the resolved plans.
fn validate_link_slots(items: &[BindingValidationItem<'_>]) -> Vec<ParsingError> {
    let mut errors = Vec::new();

    for item in items {
        let Some(depends_on) = item.depends_on else {
            // Inert / already-running producers contribute no slots and carry
            // no links of their own; nothing to validate.
            continue;
        };
        let slots = DeclaredLinkSlots::from(depends_on);

        for instance in item.instances {
            let owner_id = instance.instance_id.as_str();

            for (link, value) in &instance.links {
                if depends_on
                    .daemon
                    .iter()
                    .any(|target| target.link_id == *link)
                {
                    errors.push(ParsingError::LinkToDaemonTarget {
                        owner_instance_id: owner_id.to_string(),
                        link: link.clone(),
                    });
                    continue;
                }
                let Some(kind) = slots.kind_of(link) else {
                    errors.push(ParsingError::LinkUnknownSlot(Box::new(LinkUnknownSlot {
                        owner_instance_id: owner_id.to_string(),
                        link: link.clone(),
                        declared_link_ids: slots.declared_csv(),
                    })));
                    continue;
                };
                if value.vacancy().is_none() {
                    continue;
                }
                if let Some(refusal) = kind.refuse_vacancy() {
                    errors.push(ParsingError::LinkVacantInvalid {
                        owner_instance_id: owner_id.to_string(),
                        link_id: link.clone(),
                        slot_kind: kind.describe(),
                        refusal,
                    });
                }
            }
        }
    }

    errors
}

/// Checks that each rate an instance states in `framework.topic_rates` names
/// a topic its node emits: a `topics.emits` entry with the same `link_id`,
/// or none for both, and the same `name`.
fn validate_topic_rates(items: &[BindingValidationItem<'_>]) -> Vec<ParsingError> {
    let mut errors = Vec::new();
    for item in items {
        for instance in item.instances {
            let Some(topic_rates) = &instance.framework.topic_rates else {
                continue;
            };
            for rate in topic_rates.iter() {
                let emitted = item
                    .emitted_topics
                    .iter()
                    .any(|topic| rate.is_for(topic.link_id(), topic.name()));
                if emitted {
                    continue;
                }
                errors.push(ParsingError::TopicRateUnknownTopic(Box::new(
                    TopicRateUnknownTopic {
                        owner_instance_id: instance.instance_id.to_string(),
                        topic: rate.topic_label(),
                        emitted_topics: emitted_topics_csv(item.emitted_topics),
                    },
                )));
            }
        }
    }
    errors
}

/// The topics a node emits, as a refusal lists them: each one as the rate of
/// the refusal names its topic.
fn emitted_topics_csv(emitted_topics: &[EmittedTopic]) -> String {
    emitted_topics
        .iter()
        .map(EmittedTopic::label)
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Clone, Copy)]
enum LinkSlotKind {
    Binding(Cardinality),
    Participant(Cardinality),
    Observer(Cardinality),
}

impl LinkSlotKind {
    /// Why this slot refuses `{ vacant: "<why>" }`, or `None` when the node's
    /// manifest declares it emptiable and vacancy is how a deployment says so.
    ///
    /// Vacancy is legal on exactly one slot per family, the one whose
    /// manifest entry says `cardinality: "zero_or_one"`. Every other slot is
    /// refused, with the reason that fits it. A slot the manifest declares
    /// required is not emptiable at all, so the remedy is to fill it or to
    /// change the manifest. A slot that is already emptiable through another
    /// spelling (`[]`, or an omitted `zero_or_more` key) keeps that spelling,
    /// because one spelling per fact is the point.
    fn refuse_vacancy(self) -> Option<VacancyRefusal> {
        let multi_slot_empty_set = || {
            Some(VacancyRefusal::SpelledDifferently {
                empty_spelling: "an empty array `[]`, or omitting the key entirely",
            })
        };
        match self {
            Self::Participant(Cardinality::ZeroOrOne)
            | Self::Observer(Cardinality::ZeroOrOne)
            | Self::Binding(Cardinality::ZeroOrOne) => None,
            Self::Participant(Cardinality::One) => Some(VacancyRefusal::ManifestRequires {
                declare_emptiable: PARTICIPANT_EMPTIABLE_KEY,
            }),
            Self::Participant(Cardinality::ZeroOrMore) => multi_slot_empty_set(),
            Self::Participant(Cardinality::OneOrMore) => Some(VacancyRefusal::NoEmptyState {
                requirement: "at least one peer, or `cardinality: \"zero_or_more\"` on its \
                                  `depends_on.pairings` entry",
            }),
            Self::Observer(Cardinality::One) => Some(VacancyRefusal::ManifestRequires {
                declare_emptiable: OBSERVER_EMPTIABLE_KEY,
            }),
            Self::Binding(Cardinality::One) => Some(VacancyRefusal::ManifestRequires {
                declare_emptiable: BINDING_EMPTIABLE_KEY,
            }),
            Self::Observer(Cardinality::ZeroOrMore) | Self::Binding(Cardinality::ZeroOrMore) => {
                multi_slot_empty_set()
            }
            Self::Observer(Cardinality::OneOrMore) => Some(VacancyRefusal::NoEmptyState {
                requirement: "at least one source, or `cardinality: \"zero_or_more\"` on its \
                              `depends_on.pairing_observers` entry",
            }),
            Self::Binding(Cardinality::OneOrMore) => Some(VacancyRefusal::NoEmptyState {
                requirement: "at least one bound producer, or `cardinality: \"zero_or_more\"` on \
                              its `depends_on.nodes` / `depends_on.contracts` entry",
            }),
        }
    }

    /// The slot kind in the vocabulary its own error messages use, carrying its
    /// own article so "an observer slot" reads correctly alongside "a producer
    /// slot".
    fn describe(self) -> String {
        match self {
            Self::Binding(cardinality) => {
                format!("a producer-binding slot (cardinality `{cardinality}`)")
            }
            Self::Participant(cardinality) => {
                format!("a participant pairing slot (cardinality `{cardinality}`)")
            }
            Self::Observer(cardinality) => {
                format!("an observer slot (cardinality `{cardinality}`)")
            }
        }
    }
}

/// The declared `link_ids` of one node, tagged by family, for logarithmic lookup
/// and a stable declared-keys listing in error messages.
struct DeclaredLinkSlots<'a> {
    by_id: BTreeMap<&'a str, LinkSlotKind>,
}

impl<'a> From<&'a DependsOn> for DeclaredLinkSlots<'a> {
    fn from(depends_on: &'a DependsOn) -> Self {
        let mut by_id = BTreeMap::new();
        for (link_id, cardinality) in depends_on
            .nodes
            .iter()
            .map(|dependency| (dependency.link_id.as_str(), dependency.cardinality))
            .chain(
                depends_on
                    .contracts
                    .iter()
                    .map(|dependency| (dependency.link_id.as_str(), dependency.cardinality)),
            )
        {
            by_id.insert(link_id, LinkSlotKind::Binding(cardinality));
        }
        for dep in &depends_on.pairings {
            by_id.insert(
                dep.link_id.as_str(),
                LinkSlotKind::Participant(dep.cardinality),
            );
        }
        for dep in &depends_on.pairing_observers {
            by_id.insert(
                dep.link_id.as_str(),
                LinkSlotKind::Observer(dep.cardinality),
            );
        }
        Self { by_id }
    }
}

impl DeclaredLinkSlots<'_> {
    fn kind_of(&self, link: &str) -> Option<LinkSlotKind> {
        self.by_id.get(link).copied()
    }

    /// Every declared `link_id` across all families, sorted for a deterministic
    /// message.
    fn declared_csv(&self) -> String {
        self.by_id.keys().copied().collect::<Vec<_>>().join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::super::bindings::{MemberAddressing, SETS_READ_WHOLE};
    use super::super::compose::{CopyInstance, CopyRecord};
    use super::super::types::DeploymentInstance;
    use super::*;
    use config::runtime::{CoreNodeName, Name};
    use std::assert_matches;

    fn parse_instances(json5: &str) -> Vec<DeploymentInstance> {
        json5::from_str(json5).expect("instances fixture should parse")
    }

    fn parse_depends_on(json5: &str) -> DependsOn {
        json5::from_str(json5).expect("depends_on fixture should parse")
    }

    fn item<'a>(
        instances: &'a [DeploymentInstance],
        depends_on: Option<&'a DependsOn>,
    ) -> BindingValidationItem<'a> {
        BindingValidationItem {
            node_name: "cons",
            node_tag: "v1",
            instances,
            depends_on,
            implements: &[],
            emitted_topics: &[],
            addressing: SETS_READ_WHOLE,
        }
    }

    #[test]
    fn unknown_key_lists_every_declared_slot() {
        let instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: { main: "prod1", ghost_slot: "prod1" }
            }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{
                nodes: [{ name: "camera", tag: "v1", link_id: "main" }],
                pairings: [
                    { name: "arm_link", tag: "v1", role: "controller", link_id: "arm" }
                ],
                pairing_observers: [
                    { name: "arm_link", tag: "v1", role: "arm", link_id: "watch" }
                ]
            }"#,
        );
        let errors = validate_link_slots(&[item(&instances, Some(&depends_on))]);
        let info = errors
            .iter()
            .find_map(|e| match e {
                ParsingError::LinkUnknownSlot(info) => Some(info),
                _ => None,
            })
            .expect("expected LinkUnknownSlot");
        assert_eq!(info.link, "ghost_slot");
        // All three families are listed, sorted.
        assert_eq!(info.declared_link_ids, "arm, main, watch");
    }

    fn parse_emitted_topics(json5: &str) -> Vec<EmittedTopic> {
        json5::from_str(json5).expect("emitted topics fixture should parse")
    }

    /// A rate names a `topics.emits` entry by its `link_id`, or none, and its
    /// `name`: a rate for any other topic is refused with the topics the node
    /// emits.
    #[test]
    fn a_rate_for_a_topic_the_node_does_not_emit_is_refused() {
        let emitted_topics = parse_emitted_topics(
            r#"[
                { name: "joint_state", description: "A test member." },
                { link_id: "follower", name: "state" },
            ]"#,
        );
        let instances = parse_instances(
            r#"[{
                instance_id: "arm1",
                framework: { topic_rates: [
                    { name: "joint_state", rate_hz: 100 },
                    { link_id: "follower", name: "state", rate_hz: 100 },
                    { name: "state", rate_hz: 100 },
                    { link_id: "leader", name: "state", rate_hz: 100 },
                    { link_id: "follower", name: "joint_state", rate_hz: 100 },
                ] },
            }]"#,
        );
        let item = BindingValidationItem {
            emitted_topics: &emitted_topics,
            ..item(&instances, None)
        };
        let messages: Vec<String> = validate_topic_rates(&[item])
            .iter()
            .map(ToString::to_string)
            .collect();
        let refused = |topic: &str| {
            format!(
                "`framework.topic_rates` on instance `arm1` states a rate for the topic {topic}, \
                 which its node does not emit; emitted topics: [`joint_state`, `state` \
                 (link_id `follower`)]"
            )
        };
        assert_eq!(
            messages,
            [
                refused("`state`"),
                refused("`state` (link_id `leader`)"),
                refused("`joint_state` (link_id `follower`)"),
            ]
        );
    }

    /// The check of a plan runs the rate check: a launch and a preflight both
    /// refuse a rate for a topic the node does not emit.
    #[test]
    fn the_link_plan_refuses_a_rate_for_a_topic_the_node_does_not_emit() {
        let emitted_topics =
            parse_emitted_topics(r#"[{ name: "joint_state", description: "A test member." }]"#);
        let instances = parse_instances(
            r#"[{
                instance_id: "arm1",
                framework: { topic_rates: [{ name: "wrench", rate_hz: 500 }] },
            }]"#,
        );
        let item = BindingValidationItem {
            emitted_topics: &emitted_topics,
            ..item(&instances, None)
        };
        let plan = validate_link_plan(
            &[item],
            &[],
            &AlreadyPairedSlots::new(),
            &ExternallyCoveredSlots::new(),
            &Placements::all_on(CoreNodeName::new("core_a").expect("a core node name")),
            &CopyMembership::default(),
            &ResolvedClocks::default(),
        );
        assert_matches!(
            plan.errors.as_slice(),
            [ParsingError::TopicRateUnknownTopic(refusal)]
                if refusal.owner_instance_id == "arm1" && refusal.topic == "`wrench`",
            "unexpected errors: {:?}",
            plan.errors
        );
    }

    #[test]
    fn an_instance_that_states_no_rate_passes_the_rate_check() {
        let instances = parse_instances(r#"[{ instance_id: "arm1" }]"#);
        assert!(validate_topic_rates(&[item(&instances, None)]).is_empty());
    }

    /// A daemon target is a slot of the manifest that the daemon binds
    /// itself: a link to it is refused by name, whatever its value.
    #[test]
    fn a_link_to_a_daemon_target_is_refused() {
        let instances = parse_instances(
            r#"[{
                instance_id: "director1",
                links: { fleet: "prod1", main: "prod1" }
            }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{
                nodes: [{ name: "camera", tag: "v1", link_id: "main" }],
                daemon: [{ name: "robot_leases", tag: "v1", link_id: "fleet" }]
            }"#,
        );
        let messages: Vec<String> = validate_link_slots(&[item(&instances, Some(&depends_on))])
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            messages,
            [
                "link `fleet` on instance `director1` names daemon target `fleet`, which takes no \
              link: the daemon that runs the instance serves it, and a launcher gives the target \
              a scope in `daemon_scopes` instead"
            ]
        );
    }

    #[test]
    fn known_keys_of_every_family_are_accepted() {
        let instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: { main: "prod1", arm: "arm_1", watch: "arm_1" }
            }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{
                nodes: [{ name: "camera", tag: "v1", link_id: "main" }],
                pairings: [
                    { name: "arm_link", tag: "v1", role: "controller", link_id: "arm" }
                ],
                pairing_observers: [
                    { name: "arm_link", tag: "v1", role: "arm", link_id: "watch" }
                ]
            }"#,
        );
        let errors = validate_link_slots(&[item(&instances, Some(&depends_on))]);
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    }

    #[test]
    fn a_vacant_producer_slot_is_rejected_with_its_own_empty_spelling() {
        let instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: {
                    main: { vacant: "no camera on this rig" },
                    extras: { vacant: "no camera on this rig" }
                }
            }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{
                nodes: [
                    { name: "camera", tag: "v1", link_id: "main" },
                    { name: "camera", tag: "v1", link_id: "extras", cardinality: "zero_or_more" }
                ]
            }"#,
        );
        let errors = validate_link_slots(&[item(&instances, Some(&depends_on))]);
        let messages: Vec<String> = errors.iter().map(ToString::to_string).collect();
        assert_eq!(
            messages.len(),
            2,
            "both slots must be rejected: {messages:?}"
        );
        assert!(
            messages.iter().any(|m| m.contains("`main`")
                && m.contains("producer-binding slot")
                && m.contains("declares it required")
                && m.contains("`cardinality: \"zero_or_one\"`")),
            "a required producer slot names the manifest key that earns an empty state: \
             {messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.contains("`extras`") && m.contains("empty array `[]`")),
            "a zero_or_more producer slot already spells its empty set: {messages:?}"
        );
    }

    #[test]
    fn a_vacant_slot_naming_no_declared_slot_is_an_unknown_key() {
        let instances = parse_instances(
            r#"[{ instance_id: "cons1", links: { ghost: { vacant: "nothing here" } } }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{ pairings: [{ name: "arm_link", tag: "v1", role: "controller", link_id: "arm" }] }"#,
        );
        let errors = validate_link_slots(&[item(&instances, Some(&depends_on))]);
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ParsingError::LinkUnknownSlot(info) if info.link == "ghost"
            )),
            "a vacancy on an undeclared slot is judged as any other unknown key: {errors:?}"
        );
    }

    /// The legality table, row by row. Vacancy is legal on exactly the
    /// `zero_or_one` slot of each family, and every other slot is refused
    /// with the reason that fits it: the manifest requires the slot filled,
    /// the slot has no empty state at any size, or it already has its own
    /// spelling for "empty".
    #[test]
    fn vacancy_is_legal_only_where_the_manifest_declares_the_slot_emptiable() {
        let depends_on = parse_depends_on(
            r#"{
                nodes: [
                    { name: "camera", tag: "v1", link_id: "main" },
                    { name: "camera", tag: "v1", link_id: "wrist_camera", cardinality: "zero_or_one" },
                    { name: "camera", tag: "v1", link_id: "cameras", cardinality: "one_or_more" },
                    { name: "camera", tag: "v1", link_id: "spare_cameras", cardinality: "zero_or_more" }
                ],
                pairings: [
                    { name: "arm_link", tag: "v1", role: "controller", link_id: "arm" },
                    { name: "arm_link", tag: "v1", role: "controller", link_id: "spare_arm", cardinality: "zero_or_one" },
                    { name: "arm_link", tag: "v1", role: "arm", link_id: "controllers", cardinality: "one_or_more" },
                    { name: "arm_link", tag: "v1", role: "arm", link_id: "spare_controllers", cardinality: "zero_or_more" }
                ],
                pairing_observers: [
                    { name: "arm_link", tag: "v1", role: "arm", link_id: "watch" },
                    { name: "arm_link", tag: "v1", role: "arm", link_id: "maybe_watch", cardinality: "zero_or_one" },
                    { name: "arm_link", tag: "v1", role: "arm", link_id: "watched_arms", cardinality: "one_or_more" },
                    { name: "arm_link", tag: "v1", role: "arm", link_id: "spare_arms", cardinality: "zero_or_more" }
                ]
            }"#,
        );
        for (link_id, expected_hint) in [
            ("spare_arm", None),
            ("maybe_watch", None),
            ("wrist_camera", None),
            ("arm", Some("`cardinality: \"zero_or_one\"`")),
            ("controllers", Some("at least one peer")),
            ("spare_controllers", Some("empty array `[]`")),
            ("watch", Some("`cardinality: \"zero_or_one\"`")),
            ("watched_arms", Some("at least one source")),
            ("spare_arms", Some("empty array `[]`")),
            ("main", Some("`cardinality: \"zero_or_one\"`")),
            ("cameras", Some("at least one bound producer")),
            ("spare_cameras", Some("empty array `[]`")),
        ] {
            let instances = parse_instances(&format!(
                r#"[{{ instance_id: "cons1", links: {{ {link_id}: {{ vacant: "why not" }} }} }}]"#
            ));
            let errors = validate_link_slots(&[item(&instances, Some(&depends_on))]);
            match expected_hint {
                None => assert!(
                    errors.is_empty(),
                    "the manifest declares `{link_id}` emptiable, so vacancy is legal: {errors:?}"
                ),
                Some(hint) => {
                    let messages: Vec<String> = errors.iter().map(ToString::to_string).collect();
                    assert!(
                        messages.iter().any(|m| m.contains(hint)),
                        "`{link_id}` should be pointed at `{hint}`: {messages:?}"
                    );
                }
            }
        }
    }

    /// A required slot's refusal names the manifest, not another spelling:
    /// there is no way to write it empty in a launcher at all, so the only
    /// remedies are a peer or a manifest change.
    #[test]
    fn a_required_slot_refuses_vacancy_by_naming_the_manifest() {
        let depends_on = parse_depends_on(
            r#"{ pairings: [{ name: "arm_link", tag: "v1", role: "controller", link_id: "arm" }] }"#,
        );
        let instances = parse_instances(
            r#"[{ instance_id: "cons1", links: { arm: { vacant: "no commander on this rig" } } }]"#,
        );
        let messages: Vec<String> = validate_link_slots(&[item(&instances, Some(&depends_on))])
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(messages.len(), 1, "one slot, one refusal: {messages:?}");
        let message = &messages[0];
        assert!(
            message.contains("participant pairing slot (cardinality `one`)")
                && message.contains("declares it required")
                && message.contains("`cardinality: \"zero_or_one\"`"),
            "the refusal must name the manifest and the key that lifts it: {message}"
        );
        assert!(
            !message.contains("empty array"),
            "a required slot has no empty spelling to be pointed at: {message}"
        );
    }

    /// Every caller reaches the binding rules through this entry point, so a
    /// copy filling a once-per-copy slot twice is refused by stack launch,
    /// `stack join` and the CLI preflight alike.
    #[test]
    fn the_link_plan_refuses_a_copy_filling_a_once_per_copy_slot_twice() {
        let cons_instances = parse_instances(
            r#"[{ instance_id: "cons1", links: { limbs: ["alpha_left", "alpha_right"] } }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{ nodes: [
                { name: "cons", tag: "v1", link_id: "limbs", cardinality: "zero_or_more" }
            ] }"#,
        );
        let prod_instances =
            parse_instances(r#"[{ instance_id: "alpha_left" }, { instance_id: "alpha_right" }]"#);
        let addressing = MemberAddressing::ByCopy {
            one_per_copy: ["limbs".to_owned()].into_iter().collect(),
        };
        let alpha = config::runtime::CopyName::new("alpha").expect("a copy name");
        let copies = CopyMembership::of(&[CopyRecord {
            instances: ["left", "right"]
                .into_iter()
                .map(|id| CopyInstance {
                    instance_id: config::runtime::instance_id_in_copy(alpha.as_name(), id),
                    in_copy: Name::new(id).expect("an in-copy instance id"),
                    own_axis: None,
                })
                .collect(),
            name: alpha,
            axis: "robot".into(),
            option: "real".into(),
            selection: Default::default(),
            set_members: Vec::new(),
        }]);
        let binding_items = [
            BindingValidationItem {
                node_name: "cons",
                node_tag: "v1",
                instances: &cons_instances,
                depends_on: Some(&depends_on),
                implements: &[],
                emitted_topics: &[],
                addressing: &addressing,
            },
            item(&prod_instances, None),
        ];
        let plan = validate_link_plan(
            &binding_items,
            &[],
            &AlreadyPairedSlots::new(),
            &ExternallyCoveredSlots::new(),
            &Placements::all_on(CoreNodeName::new("core_a").expect("a core node name")),
            &copies,
            &ResolvedClocks::default(),
        );
        assert_eq!(plan.errors.len(), 1, "unexpected errors: {:?}", plan.errors);
        let message = plan.errors[0].to_string();
        assert!(
            message.starts_with("copy `alpha` fills `cons1.links.limbs` with 2 instances"),
            "{message}"
        );
    }
}
