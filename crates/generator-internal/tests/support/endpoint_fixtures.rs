//! The node of the named endpoint tests, which the Rust and Python generator
//! tests share. As a simulator it offers the cameras of each robot at two slots
//! of one contract, whose images differ in size, and the bases of the robots at
//! a slot that takes commands. As a reader it depends on a set of cameras.

use config::failure_kind::ContractKinds;
use config::node::{
    Cardinality, ConsumedAction, ConsumedService, ConsumedTopic, MessageFormat, NativeEmittedTopic,
    NativeExposedAction, NativeExposedService, QoSProfile, TopicRetention,
};
use generator::{
    CommandTopic, ConsumedActionMessage, ContractOrigin, DependencyContext, DeviceSlot,
    LanguageGenerator,
};

/// What the node reports to the test, one line per message.
const EMITTED_STATUS: &str = r#"{
  name: "status",
  description: "A test member.",
  qos_profile: "reliable",
  message_format: { line: "string" }
}"#;

/// Detaches a robot that is attached, and attaches one that is not.
const EXPOSED_TOGGLE_ROBOT: &str = r#"{
  name: "toggle_robot",
  description: "A test member.",
  request_message_format: { robot: "string" }
}"#;

const EXPOSURE_REQUEST: &str = r#"{ exposure: "f64" }"#;
const EXPOSURE_RESPONSE: &str = r#"{ camera: "string" }"#;
const PAN_GOAL: &str = r#"{ angle: "f64" }"#;
const PAN_FEEDBACK: &str = r#"{ angle: "f64" }"#;
const PAN_RESULT: &str = r#"{ camera: "string" }"#;

/// The manifest of the node, whose `execution` block has the body `execution`.
pub(crate) fn endpoint_node_config(execution: &str) -> String {
    format!(
        r#"{{
  peppy_schema: "node/v1",
  manifest: {{
    name: "generated_node",
    tag: "v1",
    description: ["A test node."],
    implements: [
      {{ name: "camera_feed", tag: "v1", link_id: "cameras", cardinality: "zero_or_more" }},
      {{ name: "camera_feed", tag: "v1", link_id: "wide_cameras", cardinality: "zero_or_more" }},
      {{ name: "drive_link", tag: "v1", link_id: "bases", cardinality: "zero_or_more" }}
    ],
    depends_on: {{
      contracts: [
        {{ name: "camera_feed", tag: "v1", link_id: "feeds", cardinality: "zero_or_more" }}
      ]
    }}
  }},
  interfaces: {{
    topics: {{
      emits: [
        {EMITTED_STATUS},
        {{ link_id: "cameras", name: "frames" }},
        {{ link_id: "wide_cameras", name: "frames" }}
      ],
      consumes: [
        {{ link_id: "bases", name: "drive_setpoints" }},
        {{ link_id: "feeds", name: "frames" }}
      ]
    }},
    services: {{
      exposes: [
        {EXPOSED_TOGGLE_ROBOT},
        {{ link_id: "cameras", name: "set_exposure" }}
      ],
      consumes: [{{ link_id: "feeds", name: "set_exposure" }}]
    }},
    actions: {{
      exposes: [{{ link_id: "cameras", name: "pan" }}],
      consumes: [{{ link_id: "feeds", name: "pan" }}]
    }}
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

/// The images of a camera whose frames hold `pixels` pixels. `life` counts the
/// attachments of the robot of the camera.
fn frames_format(pixels: usize) -> MessageFormat {
    parse(&format!(
        r#"{{
  camera: "string",
  life: "u32",
  pixels: {{ $type: "array", $items: "u8", $length: {pixels} }}
}}"#
    ))
}

fn implementer(link_id: &str, contract: &str) -> ContractOrigin {
    ContractOrigin {
        link_id: link_id.to_string(),
        contract_name: contract.to_string(),
        contract_tag: "v1".to_string(),
        cardinality: Cardinality::ZeroOrMore,
        failure_kinds: ContractKinds::default(),
    }
}

/// Registers the interfaces of the node that [`endpoint_node_config`] declares.
pub(crate) fn register_endpoint_node(generator: &mut impl LanguageGenerator) {
    let status: NativeEmittedTopic = parse(EMITTED_STATUS);
    generator.add_emitted_topic(&status, None).unwrap();
    let toggle_robot: NativeExposedService = parse(EXPOSED_TOGGLE_ROBOT);
    generator.add_exposed_service(&toggle_robot, None).unwrap();

    for (link_id, pixels) in [("cameras", 3), ("wide_cameras", 5)] {
        let mut frames: NativeEmittedTopic = parse(
            r#"{ name: "frames", description: "A test member.", qos_profile: "sensor_data" }"#,
        );
        frames.message_format = Some(frames_format(pixels));
        generator
            .add_emitted_topic(&frames, Some(&implementer(link_id, "camera_feed")))
            .unwrap();
    }
    let cameras = implementer("cameras", "camera_feed");
    let set_exposure: NativeExposedService = parse(&format!(
        r#"{{
  name: "set_exposure",
  description: "A test member.",
  request_message_format: {EXPOSURE_REQUEST},
  response_message_format: {EXPOSURE_RESPONSE}
}}"#
    ));
    generator
        .add_exposed_service(&set_exposure, Some(&cameras))
        .unwrap();
    let pan: NativeExposedAction = parse(&format!(
        r#"{{
  name: "pan",
  description: "A test member.",
  goal_service: {{ request_message_format: {PAN_GOAL} }},
  feedback_topic: {{ qos_profile: "reliable", message_format: {PAN_FEEDBACK} }},
  result_service: {{ response_message_format: {PAN_RESULT} }}
}}"#
    ));
    generator.add_exposed_action(&pan, Some(&cameras)).unwrap();

    generator
        .add_device_slot(&DeviceSlot {
            origin: implementer("bases", "drive_link"),
            commands: vec![CommandTopic {
                name: "drive_setpoints".to_string(),
                qos_profile: QoSProfile::SensorData,
                message_format: parse(r#"{ linear: "f64" }"#),
            }],
        })
        .unwrap();

    let feeds = DependencyContext::contract(
        "camera_feed",
        "v1",
        "feeds",
        Cardinality::ZeroOrMore,
        ContractKinds::default(),
    );
    let frames: ConsumedTopic = parse(r#"{ link_id: "feeds", name: "frames" }"#);
    generator
        .add_consumed_topic(&frames, frames_format(3), TopicRetention::LiveOnly, &feeds)
        .unwrap();
    let set_exposure: ConsumedService = parse(r#"{ link_id: "feeds", name: "set_exposure" }"#);
    generator
        .add_consumed_service(
            &set_exposure,
            &parse(EXPOSURE_REQUEST),
            &parse(EXPOSURE_RESPONSE),
            &feeds,
        )
        .unwrap();
    let pan: ConsumedAction = parse(r#"{ link_id: "feeds", name: "pan" }"#);
    generator
        .add_consumed_action(
            &pan,
            &ConsumedActionMessage {
                goal_request: Some(parse(PAN_GOAL)),
                goal_response: None,
                feedback: Some(parse(PAN_FEEDBACK)),
                result_response: Some(parse(PAN_RESULT)),
            },
            &feeds,
        )
        .unwrap();
}
