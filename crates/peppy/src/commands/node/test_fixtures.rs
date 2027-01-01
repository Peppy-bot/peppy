//! The pinned documents of one instance that the tests of `peppy node call`,
//! `echo` and `describe` read, and the mock messaging they run on.
//!
//! The node `arm:v1` implements `limb_motion:v1` through the slot `motion`,
//! refining the goal of `move_to`, which moves the robot, to three joints, and
//! the two-way contract `arm_link:v1` through the slot `controller`; it
//! declares a service and a topic of its own. [`documents_offering`] gives the
//! same node with named endpoints at `motion`.

use config::runtime::EndpointRef;
use core_node_api::encoding::{InstanceDocuments, PinnedDocument};
use peppy_codec::MessageCodec;
use peppy_codec::consumer::ConsumerIdentity;
use peppylib::{MessengerHandle, Payload};
use pmi::{Messenger, MessengerAdapter, MessengerBackend, MockAdapter};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::Mutex;

pub(crate) const CORE_NODE: &str = "robot-7";
pub(crate) const INSTANCE: &str = "arm_inst";

pub(crate) const MANIFEST: &str = r#"{
    peppy_schema: "node/v1",
    manifest: {
        name: "arm", tag: "v1", description: ["An arm on a bench."],
        implements: [
            { name: "limb_motion", tag: "v1", link_id: "motion" },
            { name: "arm_link", tag: "v1", link_id: "controller" },
        ],
    },
    interfaces: {
        topics: {
            emits: [
                { name: "heartbeat", description: "A count, once a second.", qos_profile: "reliable", message_format: { count: "u64" } },
                { link_id: "motion", name: "limb_states" },
                { link_id: "controller", name: "joint_states" },
            ],
            consumes: [{ link_id: "controller", name: "joint_commands" }],
        },
        services: {
            exposes: [
                {
                    name: "set_gain",
                    description: "Set the gain of the arm.",
                    request_message_format: { value: "i32" },
                    response_message_format: { current_value: "i32" },
                },
                { link_id: "motion", name: "check_move" },
            ],
        },
        actions: {
            exposes: [
                {
                    link_id: "motion",
                    name: "move_to",
                    refine: { goal_service: { request_message_format: { joints: { $length: 3 } } } },
                },
            ],
        },
    },
    execution: { language: "rust", run_cmd: ["sleep", "10"] },
}"#;

pub(crate) const LIMB_MOTION: &str = r#"{
    peppy_schema: "contract/v1",
    manifest: { name: "limb_motion", tag: "v1", description: ["The motion of a limb.", "Joints are in radians."] },
    failure_kinds: { unreachable: "No plan to the target" },
    interfaces: {
        topics: { emits: [
            {
                name: "limb_states",
                description: "The joints of the limb.",
                qos_profile: "sensor_data",
                message_format: { joints: { $type: "array", $items: "f64" } },
            },
        ] },
        services: [
            {
                name: "check_move",
                description: "Check whether a move is reachable.",
                request_message_format: { joints: { $type: "array", $items: "f64" } },
                response_message_format: { reachable: "bool" },
                failure_kinds: ["unreachable"],
            },
        ],
        actions: [
            {
                name: "move_to",
                description: "Move the limb to the joints.",
                goal_service: {
                    request_message_format: { joints: { $type: "array", $items: "f64" } },
                },
                feedback_topic: { message_format: { progress: "f64" } },
                result_service: { response_message_format: { reached: "bool" } },
                failure_kinds: ["unreachable"],
                marks: ["moves_robot"],
            },
        ],
    },
}"#;

pub(crate) const ARM_LINK: &str = r#"{
    peppy_schema: "contract/v1",
    manifest: { name: "arm_link", tag: "v1", description: ["The control of an arm."] },
    interfaces: {
        topics: {
            consumes: [
                {
                    name: "joint_commands",
                    description: "The joints that the writer wants.",
                    qos_profile: "reliable",
                    message_format: { target: { $type: "array", $items: "f64" } },
                },
            ],
            emits: [
                {
                    name: "joint_states",
                    description: "The joints of the arm.",
                    qos_profile: "sensor_data",
                    message_format: { positions: { $type: "array", $items: "f64" } },
                },
            ],
        },
    },
}"#;

/// The pinned documents of the instance, as the daemon gives them.
pub(crate) fn documents() -> InstanceDocuments {
    InstanceDocuments {
        core_node: CORE_NODE.to_owned(),
        instance_id: INSTANCE.to_owned(),
        manifest: PinnedDocument::new("arm", "v1", MANIFEST),
        contracts: vec![
            PinnedDocument::new("limb_motion", "v1", LIMB_MOTION),
            PinnedDocument::new("arm_link", "v1", ARM_LINK),
        ],
        offered_endpoints: Vec::new(),
    }
}

/// The documents of the instance when its node offers named endpoints at
/// `motion`, and offers `offered` now.
pub(crate) fn documents_offering(offered: &[&str]) -> InstanceDocuments {
    let manifest = MANIFEST.replace(
        r#"link_id: "motion" },"#,
        r#"link_id: "motion", cardinality: "zero_or_more" },"#,
    );
    assert_ne!(manifest, MANIFEST, "the slot has a cardinality");
    InstanceDocuments {
        manifest: PinnedDocument::new("arm", "v1", &manifest),
        offered_endpoints: offered.iter().map(|text| endpoint(text)).collect(),
        ..documents()
    }
}

/// The endpoint that `text` names.
pub(crate) fn endpoint(text: &str) -> EndpointRef {
    text.parse().expect("an endpoint")
}

/// Who the command is on the wire in the tests.
pub(crate) fn caller() -> ConsumerIdentity {
    ConsumerIdentity {
        core_node: "laptop".to_owned(),
        instance_id: "peppy-cli-test".to_owned(),
    }
}

/// The codec of the message format `format`, written as JSON5.
pub(crate) fn codec(format: &str) -> MessageCodec {
    MessageCodec::new("test", &json5::from_str(format).expect("a format"))
        .expect("the format lays out")
}

/// `value` encoded with the codec of the message format `format`.
pub(crate) fn payload(format: &str, value: &Value) -> Payload {
    Payload::from(codec(format).encode(value).expect("the value encodes"))
}

/// A session on in-process mock messaging, which the instance's providers
/// and the command share.
pub(crate) async fn mock_messenger() -> MessengerHandle {
    let mut messenger = Messenger::new(MessengerAdapter::Mock(MockAdapter::default()));
    messenger
        .start_session()
        .await
        .expect("the mock session starts");
    MessengerHandle::from_shared(Arc::new(Mutex::new(messenger)))
}
