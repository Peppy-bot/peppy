//! The rule that an endpoint of a plan takes one `while_linked` writer or any
//! number of `on_demand` writers, checked over the resolved bindings.
//!
//! The daemon that runs the device makes the same check when it records a
//! link, which covers the writers that a plan does not know.

use super::bindings::BindingValidationItem;
use crate::error::{ParsingError, WritersExclude};
use config::node::{WriteAccess, writer_slots};
use config::runtime::{BoundProducers, ProducerRef, SlotBindings};
use std::collections::BTreeMap;

/// One instance slot that writes to an endpoint.
#[derive(Clone, Copy)]
struct PlannedWriter<'a> {
    instance_id: &'a str,
    link_id: &'a str,
    access: WriteAccess,
}

/// Refuses each writer of the plan that an earlier one excludes. Every
/// refusal names the earlier writer.
pub(super) fn validate_writers(
    items: &[BindingValidationItem<'_>],
    slot_bindings: &BTreeMap<String, SlotBindings>,
) -> Vec<ParsingError> {
    let mut endpoints: BTreeMap<&ProducerRef, Vec<PlannedWriter<'_>>> = BTreeMap::new();
    let mut errors = Vec::new();
    for item in items {
        let contracts = item
            .depends_on
            .map_or(&[][..], |depends_on| &depends_on.contracts);
        for slot in writer_slots(contracts, item.emitted_topics) {
            for instance in item.instances {
                let writer = PlannedWriter {
                    instance_id: instance.instance_id.as_str(),
                    link_id: slot.link_id,
                    access: slot.write_access,
                };
                let devices = slot_bindings
                    .get(writer.instance_id)
                    .and_then(|slots| slots.get(slot.link_id))
                    .into_iter()
                    .flat_map(BoundProducers::producers);
                for device in devices {
                    let writers = endpoints.entry(device).or_default();
                    let blocker = writers
                        .iter()
                        .find(|earlier| earlier.access.excludes(writer.access));
                    let Some(blocker) = blocker else {
                        writers.push(writer);
                        continue;
                    };
                    errors.push(ParsingError::WritersExclude(Box::new(WritersExclude {
                        owner_instance_id: writer.instance_id.to_owned(),
                        link_id: writer.link_id.to_owned(),
                        access: writer.access,
                        contract: format!("{}:{}", slot.contract_name, slot.contract_tag),
                        device: device.link_target(),
                        existing_instance_id: blocker.instance_id.to_owned(),
                        existing_link_id: blocker.link_id.to_owned(),
                        existing_access: blocker.access,
                    })));
                }
            }
        }
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::super::bindings::{SETS_READ_WHOLE, validate_bindings};
    use super::super::compose::CopyMembership;
    use super::super::types::{DeploymentInstance, Placements};
    use super::*;
    use config::node::{DependsOn, EmittedTopic, ImplementsEntry};
    use config::runtime::CoreNodeName;

    /// The refusals of a plan with the bases `base_a` and `base_b` and one
    /// controller per entry of `controllers`: its instance id, its
    /// `write_access`, whether it emits the command, and the bases it links.
    fn refusals(controllers: &[(&str, &str, bool, &[&str])]) -> Vec<String> {
        let implements: Vec<ImplementsEntry> = json5::from_str(
            r#"[
                { name: "drive_link", tag: "v1", link_id: "base" },
                { name: "drive_link", tag: "v1", link_id: "wheels", cardinality: "zero_or_more" }
            ]"#,
        )
        .unwrap();
        let bases: Vec<DeploymentInstance> =
            json5::from_str(r#"[{ instance_id: "base_a" }, { instance_id: "base_b" }]"#).unwrap();
        let command: Vec<EmittedTopic> =
            json5::from_str(r#"[{ link_id: "drives", name: "drive_setpoints" }]"#).unwrap();
        let deployed: Vec<(DependsOn, Vec<DeploymentInstance>, &[EmittedTopic])> = controllers
            .iter()
            .map(|(instance_id, access, emits, links)| {
                let write_access = if *emits {
                    format!(r#", write_access: "{access}""#)
                } else {
                    String::new()
                };
                let depends_on = json5::from_str(&format!(
                    r#"{{ contracts: [{{ name: "drive_link", tag: "v1", link_id: "drives",
                        cardinality: "zero_or_more"{write_access} }}] }}"#
                ))
                .unwrap();
                let instances = json5::from_str(&format!(
                    r#"[{{ instance_id: "{instance_id}", links: {{ drives: {links:?} }} }}]"#
                ))
                .unwrap();
                let emitted = if *emits { command.as_slice() } else { &[] };
                (depends_on, instances, emitted)
            })
            .collect();
        let mut items = vec![BindingValidationItem {
            node_name: "a_base",
            node_tag: "v1",
            instances: &bases,
            depends_on: None,
            implements: &implements,
            emitted_topics: &[],
            addressing: SETS_READ_WHOLE,
        }];
        items.extend(deployed.iter().map(|(depends_on, instances, emitted)| {
            BindingValidationItem {
                node_name: "a_controller",
                node_tag: "v1",
                instances,
                depends_on: Some(depends_on),
                implements: &[],
                emitted_topics: emitted,
                addressing: SETS_READ_WHOLE,
            }
        }));
        let bindings = validate_bindings(
            &items,
            &Placements::all_on(CoreNodeName::new("core_a").unwrap()),
            &CopyMembership::default(),
        );
        assert!(bindings.errors.is_empty(), "{:?}", bindings.errors);
        validate_writers(&items, &bindings.slot_bindings)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    fn refusal(writer: (&str, &str), device: &str, existing: (&str, &str)) -> String {
        format!(
            "link `drives` of instance `{}` writes to `drive_link:v1` at `{device}` with \
             `write_access: \"{}\"`, and link `drives` of instance `{}` writes to it with \
             `write_access: \"{}\"`. An endpoint takes one `while_linked` writer or any number of \
             `on_demand` writers: remove one of the two links, or give both nodes \
             `write_access: \"on_demand\"`",
            writer.0, writer.1, existing.0, existing.1
        )
    }

    #[test]
    fn writers_that_take_turns_share_an_endpoint() {
        assert_eq!(
            refusals(&[
                ("headset", "on_demand", true, &["base_a", "base_b"]),
                ("panel", "on_demand", true, &["base_a", "base_b"]),
            ]),
            Vec::<String>::new()
        );
    }

    #[test]
    fn each_base_takes_its_own_permanent_writer() {
        assert_eq!(
            refusals(&[
                ("planner_a", "while_linked", true, &["base_a"]),
                ("planner_b", "while_linked", true, &["base_b"]),
                ("panel", "while_linked", false, &["base_a", "base_b"]),
            ]),
            Vec::<String>::new(),
            "a node that emits no command is a reader"
        );
    }

    /// Two endpoints of one instance and one contract have writers of their own.
    #[test]
    fn writers_of_two_endpoints_exclude_nobody() {
        let left = (
            "left_drive",
            "while_linked",
            true,
            &["base_a/wheels/left"][..],
        );
        let right = (
            "right_drive",
            "while_linked",
            true,
            &["base_a/wheels/right"][..],
        );
        let spare = ("spare", "while_linked", true, &["base_a/wheels/left"][..]);
        assert_eq!(refusals(&[left, right]), Vec::<String>::new());
        assert_eq!(
            refusals(&[left, right, spare]),
            [refusal(
                ("spare", "while_linked"),
                "base_a/wheels/left",
                ("left_drive", "while_linked")
            )]
        );
    }

    #[test]
    fn a_permanent_writer_excludes_every_other_writer_of_its_endpoint() {
        let planner = ("planner", "while_linked", true, &["base_a"][..]);
        let headset = ("headset", "on_demand", true, &["base_b", "base_a"][..]);
        let spare = ("spare", "while_linked", true, &["base_a"][..]);

        assert_eq!(
            refusals(&[planner, headset, spare]),
            [
                refusal(
                    ("headset", "on_demand"),
                    "base_a/base",
                    ("planner", "while_linked")
                ),
                refusal(
                    ("spare", "while_linked"),
                    "base_a/base",
                    ("planner", "while_linked")
                ),
            ]
        );
        assert_eq!(
            refusals(&[headset, planner]),
            [refusal(
                ("planner", "while_linked"),
                "base_a/base",
                ("headset", "on_demand")
            )],
            "the order of the plan names the existing writer"
        );
    }
}
