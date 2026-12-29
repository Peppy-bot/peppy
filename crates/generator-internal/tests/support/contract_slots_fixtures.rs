//! The node of the tests of several slots of one contract, which the Rust and
//! Python generator tests share. It drives four arms through the service and
//! the action of the contract `limb_motion`: an arm of 7 joints, an arm of 6,
//! a second arm of 7, and an arm that implements another tag of the contract,
//! whose messages have another field.

use config::failure_kind::ContractKinds;
use config::node::{
    Cardinality, ConsumedAction, ConsumedService, MessageFormat, NativeEmittedTopic,
};
use generator::{ConsumedActionMessage, DependencyContext, LanguageGenerator};

const CONTRACT: &str = "limb_motion";

/// What the node reports to the test, one line per arm.
const EMITTED_STATUS: &str = r#"{
  name: "status",
  description: "A test member.",
  qos_profile: "reliable",
  message_format: { line: "string" }
}"#;

struct ArmSlot {
    link_id: &'static str,
    tag: &'static str,
    /// The one field of every message of the slot.
    field: &'static str,
    joints: usize,
}

const ARM_SLOTS: [ArmSlot; 4] = [
    ArmSlot {
        link_id: "left_arm",
        tag: "v1",
        field: "positions",
        joints: 7,
    },
    ArmSlot {
        link_id: "right_arm",
        tag: "v1",
        field: "positions",
        joints: 6,
    },
    ArmSlot {
        link_id: "spare_arm",
        tag: "v1",
        field: "positions",
        joints: 7,
    },
    ArmSlot {
        link_id: "next_arm",
        tag: "v2",
        field: "angles",
        joints: 7,
    },
];

/// The manifest of the node, whose `execution` block has the body `execution`.
pub(crate) fn contract_slots_node_config(execution: &str) -> String {
    let entries = |entry: fn(&ArmSlot) -> String| ARM_SLOTS.each_ref().map(entry).join(",\n");
    let slots = entries(|slot| {
        format!(
            r#"{{ name: "{CONTRACT}", tag: "{}", link_id: "{}" }}"#,
            slot.tag, slot.link_id
        )
    });
    let services =
        entries(|slot| format!(r#"{{ link_id: "{}", name: "move_joints" }}"#, slot.link_id));
    let actions =
        entries(|slot| format!(r#"{{ link_id: "{}", name: "follow_path" }}"#, slot.link_id));
    format!(
        r#"{{
  peppy_schema: "node/v1",
  manifest: {{
    name: "generated_node",
    tag: "v1",
    description: ["A test node."],
    depends_on: {{ contracts: [{slots}] }}
  }},
  interfaces: {{
    topics: {{ emits: [{EMITTED_STATUS}] }},
    services: {{ consumes: [{services}] }},
    actions: {{ consumes: [{actions}] }}
  }},
  execution: {{
    {execution}
  }}
}}
"#
    )
}

fn parse<T: serde::de::DeserializeOwned>(source: &str) -> T {
    json5::from_str(source).expect("a valid fixture")
}

/// Registers the interfaces of the node that [`contract_slots_node_config`]
/// declares.
pub(crate) fn register_contract_slots_node(generator: &mut impl LanguageGenerator) {
    let status: NativeEmittedTopic = parse(EMITTED_STATUS);
    generator.add_emitted_topic(&status, None).unwrap();

    for ArmSlot {
        link_id,
        tag,
        field,
        joints,
    } in ARM_SLOTS
    {
        let arm = DependencyContext::contract(
            CONTRACT,
            tag,
            link_id,
            Cardinality::One,
            ContractKinds::default(),
        );
        let message: MessageFormat = parse(&format!(
            r#"{{ {field}: {{ $type: "array", $items: "f64", $length: {joints} }} }}"#
        ));
        let move_joints: ConsumedService = parse(&format!(
            r#"{{ link_id: "{link_id}", name: "move_joints" }}"#
        ));
        generator
            .add_consumed_service(&move_joints, &message, &message, &arm)
            .unwrap();
        let follow_path: ConsumedAction = parse(&format!(
            r#"{{ link_id: "{link_id}", name: "follow_path" }}"#
        ));
        let messages = ConsumedActionMessage {
            goal_request: Some(message.clone()),
            goal_response: Some(message.clone()),
            feedback: Some(message.clone()),
            result_response: Some(message),
        };
        generator
            .add_consumed_action(&follow_path, &messages, &arm)
            .unwrap();
    }
}
