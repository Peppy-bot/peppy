//! The node of the write access tests, which the Rust and Python generator
//! tests share: it implements a contract with a consumer-emitted topic, writes
//! to two slots of that contract, one per `write_access`, and reads what a
//! third slot is commanded.

use config::failure_kind::ContractKinds;
use config::node::{
    Cardinality, MessageFormat, NativeEmittedTopic, NativeExposedService, QoSProfile, WriteAccess,
};
use generator::{
    CommandSlot, CommandTopic, ContractOrigin, DependencyContext, DeviceSlot, LanguageGenerator,
    WrittenCommands,
};

/// What the node reports to the test, one line per message.
const EMITTED_STATUS: &str = r#"{
  name: "status",
  description: "A test member.",
  qos_profile: "reliable",
  message_format: { line: "string" }
}"#;

/// Asks the node to drive one bound base of the slot `bases` once, under a
/// grant of its own.
const EXPOSED_DRIVE_BASE: &str = r#"{
  name: "drive_base",
  description: "A test member.",
  request_message_format: { base: "string", linear: "f64" }
}"#;

/// The manifest of the node, whose `execution` block has the body `execution`.
pub(crate) fn command_node_config(execution: &str) -> String {
    format!(
        r#"{{
  peppy_schema: "node/v1",
  manifest: {{
    name: "generated_node",
    tag: "v1",
    description: ["A test node."],
    implements: [{{ name: "drive_link", tag: "v1", link_id: "drive" }}],
    depends_on: {{
      contracts: [
        {{ name: "drive_link", tag: "v1", link_id: "bases", cardinality: "zero_or_more", write_access: "on_demand" }},
        {{ name: "drive_link", tag: "v1", link_id: "base" }},
        {{ name: "drive_link", tag: "v1", link_id: "watched" }}
      ]
    }}
  }},
  interfaces: {{
    topics: {{
      emits: [
        {EMITTED_STATUS},
        {{ link_id: "bases", name: "drive_setpoints" }},
        {{ link_id: "base", name: "drive_setpoints" }}
      ],
      consumes: [
        {{ link_id: "drive", name: "drive_setpoints" }},
        {{ link_id: "bases", name: "drive_setpoints" }},
        {{ link_id: "watched", name: "drive_setpoints" }}
      ]
    }},
    services: {{ exposes: [{EXPOSED_DRIVE_BASE}] }}
  }},
  execution: {{
    {execution}
  }}
}}
"#
    )
}

fn drive_setpoints() -> Vec<CommandTopic> {
    let message_format: MessageFormat = json5::from_str(r#"{ linear: "f64" }"#).unwrap();
    vec![CommandTopic {
        name: "drive_setpoints".to_string(),
        qos_profile: QoSProfile::SensorData,
        message_format,
    }]
}

fn drive_slot(link_id: &str, cardinality: Cardinality) -> DependencyContext {
    DependencyContext::contract(
        "drive_link",
        "v1",
        link_id,
        cardinality,
        ContractKinds::default(),
    )
}

/// Registers the interfaces of the node that [`command_node_config`] declares.
pub(crate) fn register_command_node(generator: &mut impl LanguageGenerator) {
    let status: NativeEmittedTopic = json5::from_str(EMITTED_STATUS).unwrap();
    generator.add_emitted_topic(&status, None).unwrap();
    let drive_base: NativeExposedService = json5::from_str(EXPOSED_DRIVE_BASE).unwrap();
    generator.add_exposed_service(&drive_base, None).unwrap();
    generator
        .add_device_slot(&DeviceSlot {
            origin: ContractOrigin {
                link_id: "drive".to_string(),
                contract_name: "drive_link".to_string(),
                contract_tag: "v1".to_string(),
                cardinality: Cardinality::One,
                failure_kinds: ContractKinds::default(),
            },
            commands: drive_setpoints(),
        })
        .unwrap();
    let written = |access| {
        Some(WrittenCommands {
            access,
            topics: drive_setpoints(),
        })
    };
    for slot in [
        CommandSlot {
            dependency: drive_slot("bases", Cardinality::ZeroOrMore),
            written: written(WriteAccess::OnDemand),
            read: drive_setpoints(),
        },
        CommandSlot {
            dependency: drive_slot("base", Cardinality::One),
            written: written(WriteAccess::WhileLinked),
            read: Vec::new(),
        },
        CommandSlot {
            dependency: drive_slot("watched", Cardinality::One),
            written: None,
            read: drive_setpoints(),
        },
    ] {
        generator.add_command_slot(&slot).unwrap();
    }
}
