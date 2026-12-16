use config::{AnyType, NodeArgumentsError, ParameterSchema, validate_node_arguments};
use daemon_config::launcher::{PeppyLauncherParser, PreparedLauncher};
use std::collections::BTreeMap;

mod common;
use common::{fragment_file, load, write};

#[test]
fn a_reference_supplies_the_same_typed_argument_as_a_literal() {
    let schema: ParameterSchema = serde_json5::from_str(r#"{ rate: "u32" }"#).unwrap();
    for literal in [
        "100", r#""100""#, "-1", "1.5", "true", "null", "[1, 2]", "{ x: 1 }",
    ] {
        let document = format!(
            r#"{{
                peppy_schema: "launcher/v1", description: ["A pair of drivers."],
                deployments: [{{ source: {{ name: "driver:v1" }}, instances: [
                    {{ instance_id: "left", arguments: {{ rate: {{ $var: "speed" }} }} }},
                    {{ instance_id: "right", arguments: {{ rate: {literal} }} }},
                ] }}],
                variables: {{ speed: {literal} }},
            }}"#
        );
        let flat = load(&document).launch(&[], &[]).unwrap().launcher;
        let instances = &flat.deployments[0].instances;
        assert_eq!(instances[0].arguments, instances[1].arguments, "{literal}");
        let checked = validate_node_arguments(instances[0].arguments.clone(), &schema);
        if literal == "100" {
            checked.unwrap();
        } else {
            assert!(
                matches!(checked, Err(NodeArgumentsError::TypeMismatch(_))),
                "{literal}: {checked:?}"
            );
        }
        let printed = serde_json::to_string(&flat).unwrap();
        assert!(!printed.contains("variables") && !printed.contains("$var"));
        let again = PeppyLauncherParser::from_content(&printed).unwrap();
        assert_eq!(again.deployments, flat.deployments);
    }
}

#[test]
fn each_file_resolves_its_own_names_before_copy_overrides() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    for (file, rate) in [("arm.json5", 100), ("follower.json5", 60)] {
        write(
            &root.join(file),
            &fragment_file(&format!(
                r#"variables: {{ rate: {rate} }},
                deployments: [{{ source: {{ name: "controller:v1" }}, instances: [
                    {{ instance_id: "driver", arguments: {{ hz: {{ $var: "rate" }} }} }},
                    {{ instance_id: "backbone", arguments: {{ hz: {{ $var: "rate" }} }} }},
                ] }}]"#
            )),
        );
    }
    let parsed = PeppyLauncherParser::from_content(
        r#"{
            peppy_schema: "launcher/v1", description: ["Three robots."],
            variables: { rate: 20, cap: 30, "sample-count": 5 },
            components: [{ name: "robot", cardinality: "zero_or_more", options: {
                arm: "arm.json5", follower: "follower.json5",
            } }],
            deployments: [
                {
                    robot: "arm", arguments: { driver: { limit: { $var: "cap" } } },
                    adjustments: [{ target: "backbone", set_arguments: { limit: { $var: "cap" } } }],
                    instances: [
                        { instance_id: "alpha", arguments: { driver: { hz: { $var: "rate" } } } },
                        { instance_id: "bravo", adjustments: [
                            { target: "driver", set_arguments: { samples: { $var: "sample-count" } } }
                        ] },
                    ],
                },
                { robot: "follower", instances: [{ instance_id: "charlie" }] },
            ],
        }"#,
    )
    .unwrap();
    let prepared = PreparedLauncher::load(&parsed, &root.join("fleet.json5")).unwrap();
    let flat = prepared.launch(&[], &[]).unwrap().launcher;
    let args: BTreeMap<_, _> = flat
        .deployments
        .iter()
        .flat_map(|d| &d.instances)
        .map(|i| (i.instance_id.as_str(), &i.arguments))
        .collect();
    for (name, hz) in [
        ("alpha_driver", 20),
        ("alpha_backbone", 100),
        ("bravo_driver", 100),
        ("bravo_backbone", 100),
        ("charlie_driver", 60),
        ("charlie_backbone", 60),
    ] {
        assert_eq!(args[name]["hz"], AnyType::Int(hz), "{name}");
    }
    assert_eq!(args["alpha_driver"]["limit"], AnyType::Int(30));
    assert_eq!(args["bravo_driver"]["limit"], AnyType::Int(30));
    assert!(!args["charlie_driver"].contains_key("limit"));
    assert_eq!(args["alpha_backbone"]["limit"], AnyType::Int(30));
    assert_eq!(args["bravo_backbone"]["limit"], AnyType::Int(30));
    assert!(!args["alpha_driver"].contains_key("samples"));
    assert_eq!(args["bravo_driver"]["samples"], AnyType::Int(5));
}

#[test]
fn inline_options_and_adjustments_share_the_declaring_file() {
    let flat = load(r#"{
        peppy_schema: "launcher/v1", description: ["A camera."],
        variables: { video: { width: 640, height: 480 }, rate: 15, enabled: true },
        components: [{ name: "camera", options: { wrist: {
            deployments: [{ source: { name: "camera:v1" }, instances: [
                { instance_id: "camera_inst", arguments: { video: { $var: "video" }, label: "$var" } }
            ] }],
            adjustments: [{ target: "camera_inst", set_arguments: { fps: { $var: "rate" } } }],
        } } }],
        deployments: [{ camera: "wrist" }],
        adjustments: [{ target: "camera_inst", set_arguments: { record: { $var: "enabled" } } }],
    }"#).launch(&[], &[]).unwrap().launcher;
    assert_eq!(
        serde_json::to_value(&flat.deployments[0].instances[0].arguments).unwrap(),
        serde_json::json!({"video": {"width": 640, "height": 480}, "label": "$var", "fps": 15, "record": true})
    );
}

#[test]
fn a_parent_cannot_supply_a_missing_fragment_variable() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    write(
        &root.join("arm.json5"),
        &fragment_file(
            r#"
        deployments: [{ source: { name: "arm:v1" }, instances: [
            { instance_id: "left_arm", arguments: { hz: { $var: "control_rate" } } }
        ] }]"#,
        ),
    );
    let parsed = PeppyLauncherParser::from_content(
        r#"{
        peppy_schema: "launcher/v1", description: ["An arm."],
        variables: { control_rate: 100 },
        components: [{ name: "robot", options: { real: "arm.json5" } }],
        deployments: [{ robot: "real" }],
    }"#,
    )
    .unwrap();
    let error = PreparedLauncher::load(&parsed, &root.join("fleet.json5"))
        .unwrap_err()
        .to_string();
    for field in ["arm.json5", "left_arm", "hz", "control_rate", "variables"] {
        assert!(error.contains(field), "{error}");
    }
}

#[test]
fn malformed_declarations_and_references_are_refused_at_their_source() {
    for (declarations, argument, message) in [
        ("speed: 20, speed: 30", "30", "duplicate variable"),
        (r#""": 30"#, "30", "Empty name"),
        (r#"speed: { $var: "other" }"#, "30", "literal"),
        (r#"speed: { levels: [{ $var: "other" }] }"#, "30", "literal"),
        (
            "speed: 30",
            r#"{ rate: { $var: "speed" } }"#,
            "whole argument",
        ),
        ("", r#"[{ $var: "absent" }]"#, "whole argument"),
        ("speed: NaN", r#"{ $var: "speed" }"#, "non-finite"),
        (
            "speed: { levels: [0, -Infinity] }",
            r#"{ $var: "speed" }"#,
            "non-finite",
        ),
        ("", r#"{ $var: "" }"#, "invalid variable name"),
        ("", r#"{ $var: "bad name" }"#, "invalid variable name"),
        ("", r#"{ $var: "absent" }"#, "undefined variable"),
        ("speed: 30", "{ $var: 30 }", "reference"),
        ("speed: 30", r#"{ $var: "speed", extra: 10 }"#, "reference"),
    ] {
        let document = format!(
            r#"{{
            peppy_schema: "launcher/v1", description: ["A driver."],
            variables: {{ {declarations} }},
            deployments: [{{ source: {{ name: "driver:v1" }},
                instances: [{{ instance_id: "left", arguments: {{ hz: {argument} }} }}] }}],
        }}"#
        );
        let error = PeppyLauncherParser::from_content(&document)
            .unwrap_err()
            .to_string();
        assert!(error.contains(message), "{document}: {error}");
    }
}
