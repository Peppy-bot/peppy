//! Validation of the unified `links` map over the whole plan.
//!
//! The binding validator (`bindings`) owns the keys that name a declared slot
//! and silently skips the rest. This pass sees every instance of the plan at
//! once, so it owns the rules that need the whole picture:
//!   - a `links` key naming no declared slot is
//!     [`ParsingError::LinkUnknownSlot`], and one naming a daemon target,
//!     which the daemon binds itself, is [`ParsingError::LinkToDaemonTarget`];
//!   - a `{ vacant: "<why>" }` value on a slot the node's own manifest does not
//!     declare emptiable is [`ParsingError::LinkVacantInvalid`]. Vacancy is a
//!     two-sided contract: the manifest says a slot MAY run empty
//!     (`cardinality: "zero_or_one"`), and the deployment says a specific
//!     instance DOES, and why. A slot the manifest declares required cannot be
//!     vacated at all, and one that already has a spelling for "empty" (`[]`,
//!     or an omitted key on a `zero_or_more` slot) keeps using it, because one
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
//!     [`ParsingError::ClockMismatch`], checked once every binding of the plan
//!     has resolved.

use super::clocks::{ResolvedClocks, validate_clock_connections};
use super::compose::CopyMembership;
use super::types::Placements;
use crate::error::{LinkUnknownSlot, ParsingError, TopicRateUnknownTopic, VacancyRefusal};
use config::node::{Cardinality, DependsOn, EmittedTopic};
use config::runtime::SlotBindings;
use std::collections::BTreeMap;

use super::bindings::{BindingValidationItem, validate_bindings};
use super::writers::validate_writers;

/// Fully resolved output of the unified link-validation pipeline.
#[derive(Debug, Default)]
pub struct ValidatedLinkPlan {
    pub errors: Vec<ParsingError>,
    pub slot_bindings: BTreeMap<String, SlotBindings>,
}

impl ValidatedLinkPlan {
    fn refused(errors: Vec<ParsingError>) -> Self {
        Self {
            errors,
            slot_bindings: BTreeMap::new(),
        }
    }
}

/// Checks the keys and the vacancies of every `links` map, then resolves the
/// bindings, then holds the resolved connections to the rules of writers and
/// clocks, in the one required order. Both stack launch and CLI preflight use
/// this entry point so a new rule cannot be wired into one path but omitted
/// from the other.
pub fn validate_link_plan(
    items: &[BindingValidationItem<'_>],
    placements: &Placements,
    copies: &CopyMembership,
    clocks: &ResolvedClocks,
) -> ValidatedLinkPlan {
    let mut errors = validate_link_slots(items);
    errors.extend(validate_topic_rates(items));
    if !errors.is_empty() {
        return ValidatedLinkPlan::refused(errors);
    }

    let bindings = validate_bindings(items, placements, copies);
    if !bindings.errors.is_empty() {
        return ValidatedLinkPlan::refused(bindings.errors);
    }

    let writer_errors = validate_writers(items, &bindings.slot_bindings);
    if !writer_errors.is_empty() {
        return ValidatedLinkPlan::refused(writer_errors);
    }
    // Last, over the resolved connections: a clock mismatch is a fact about
    // two endpoints, so it needs both of them resolved first.
    ValidatedLinkPlan {
        errors: validate_clock_connections(clocks, &bindings.slot_bindings),
        slot_bindings: bindings.slot_bindings,
    }
}

/// Checks the keys and the vacancies of every `links` map of the plan.
/// Returns aggregated errors only; the binding validator produces the
/// resolved plan.
fn validate_link_slots(items: &[BindingValidationItem<'_>]) -> Vec<ParsingError> {
    let mut errors = Vec::new();

    for item in items {
        let Some(depends_on) = item.depends_on else {
            // Inert / already-running producers contribute no slots and carry
            // no links of their own; nothing to validate.
            continue;
        };
        let slots = declared_slots(depends_on);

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
                let Some(&cardinality) = slots.get(link.as_str()) else {
                    errors.push(ParsingError::LinkUnknownSlot(Box::new(LinkUnknownSlot {
                        owner_instance_id: owner_id.to_string(),
                        link: link.clone(),
                        declared_link_ids: slots.keys().copied().collect::<Vec<_>>().join(", "),
                    })));
                    continue;
                };
                if value.vacancy().is_none() {
                    continue;
                }
                if let Some(refusal) = refuse_vacancy(cardinality) {
                    errors.push(ParsingError::LinkVacantInvalid {
                        owner_instance_id: owner_id.to_string(),
                        link_id: link.clone(),
                        cardinality,
                        refusal,
                    });
                }
            }
        }
    }

    errors
}

/// The cardinality of each slot that `depends_on` declares, by `link_id`, in
/// the order a refusal lists them.
fn declared_slots(depends_on: &DependsOn) -> BTreeMap<&str, Cardinality> {
    let nodes = depends_on
        .nodes
        .iter()
        .map(|dependency| (dependency.link_id.as_str(), dependency.cardinality));
    let contracts = depends_on
        .contracts
        .iter()
        .map(|dependency| (dependency.link_id.as_str(), dependency.cardinality));
    nodes.chain(contracts).collect()
}

/// Why a slot of this cardinality refuses `{ vacant: "<why>" }`, or `None`
/// when the node's manifest declares it emptiable and vacancy is how a
/// deployment says so.
///
/// Vacancy is legal on a `zero_or_one` slot alone. A slot the manifest
/// declares required is not emptiable at all, so the remedy is to fill it or
/// to change the manifest. A slot that is already emptiable through another
/// spelling (`[]`, or an omitted `zero_or_more` key) keeps that spelling,
/// because one spelling per fact is the point.
fn refuse_vacancy(cardinality: Cardinality) -> Option<VacancyRefusal> {
    match cardinality {
        Cardinality::ZeroOrOne => None,
        Cardinality::One => Some(VacancyRefusal::ManifestRequires),
        Cardinality::OneOrMore => Some(VacancyRefusal::NoEmptyState),
        Cardinality::ZeroOrMore => Some(VacancyRefusal::SpelledDifferently),
    }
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
                contracts: [{ name: "arm_link", tag: "v1", link_id: "arm" }]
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
        // Both kinds of slot are listed, sorted.
        assert_eq!(info.declared_link_ids, "arm, main");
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
    fn known_keys_of_both_kinds_of_slot_are_accepted() {
        let instances = parse_instances(
            r#"[{
                instance_id: "cons1",
                links: { main: "prod1", arm: "arm_1" }
            }]"#,
        );
        let depends_on = parse_depends_on(
            r#"{
                nodes: [{ name: "camera", tag: "v1", link_id: "main" }],
                contracts: [{ name: "arm_link", tag: "v1", link_id: "arm" }]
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
        let depends_on =
            parse_depends_on(r#"{ contracts: [{ name: "arm_link", tag: "v1", link_id: "arm" }] }"#);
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
    /// `zero_or_one` slots, and every other slot is refused with the reason
    /// that fits it: the manifest requires the slot filled,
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
                contracts: [
                    { name: "arm_link", tag: "v1", link_id: "arm" },
                    { name: "arm_link", tag: "v1", link_id: "spare_arm", cardinality: "zero_or_one" },
                    { name: "arm_link", tag: "v1", link_id: "arms", cardinality: "one_or_more" },
                    { name: "arm_link", tag: "v1", link_id: "spare_arms", cardinality: "zero_or_more" }
                ]
            }"#,
        );
        for (link_id, expected_hint) in [
            ("spare_arm", None),
            ("wrist_camera", None),
            ("arm", Some("`cardinality: \"zero_or_one\"`")),
            ("arms", Some("at least one bound producer")),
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
    /// remedies are a link or a manifest change.
    #[test]
    fn a_required_slot_refuses_vacancy_by_naming_the_manifest() {
        let depends_on =
            parse_depends_on(r#"{ contracts: [{ name: "arm_link", tag: "v1", link_id: "arm" }] }"#);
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
            message.contains("a producer-binding slot (cardinality `one`)")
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
