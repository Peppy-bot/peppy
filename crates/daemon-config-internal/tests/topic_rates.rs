//! The rules the rates a launcher states for the topics of an instance are
//! held to: an instance writes them in `framework.topic_rates`, an
//! adjustment writes them through `set_framework`, and one topic takes one
//! rate.

mod common;

use common::{load, words};
use config::rate::{RateHz, TopicRateOverrides};
use daemon_config::launcher::{AppliedChange, PeppyLauncherParser};

fn rates(written: &str) -> TopicRateOverrides {
    serde_json5::from_str(written).expect("the rates should parse")
}

fn hertz(hz: f64) -> RateHz {
    RateHz::new(hz).expect("a rate above zero")
}

#[test]
fn an_instance_states_the_rate_of_the_topics_it_emits() {
    let launcher = r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        deployments: [
            { source: { name: "arm", tag: "v1" }, instances: [{
                instance_id: "arm_inst",
                framework: { topic_rates: [
                    { name: "joint_state", rate_hz: 100 },
                    { link_id: "follower", name: "state", rate_hz: 250 },
                ] },
            }] },
        ],
    }"#;
    let parsed = PeppyLauncherParser::from_content(launcher).expect("the rates parse");
    let stated = parsed.deployments[0].instances[0]
        .framework
        .topic_rates
        .as_ref()
        .expect("the instance states rates");
    assert_eq!(stated.rate_of(None, "joint_state"), Some(hertz(100.0)));
    assert_eq!(
        stated.rate_of(Some("follower"), "state"),
        Some(hertz(250.0))
    );
}

#[test]
fn an_instance_that_states_no_rate_writes_no_key() {
    let launcher = r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        deployments: [
            { source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] },
        ],
    }"#;
    let parsed = PeppyLauncherParser::from_content(launcher).expect("the launcher parses");
    let instance = &parsed.deployments[0].instances[0];
    assert_eq!(instance.framework.topic_rates, None);
    let written = serde_json5::to_string(instance).expect("the instance serializes");
    assert!(!written.contains("topic_rates"), "{written}");
}

#[test]
fn a_rate_that_is_no_rate_and_two_rates_for_one_topic_are_refused() {
    for (topic_rates, reason) in [
        (
            r#"[{ name: "joint_state", rate_hz: 0 }]"#,
            "a rate is a finite number of hertz above zero",
        ),
        (
            r#"[{ name: "joint_state", rate_hz: "${parameters:rate}" }]"#,
            "a rate",
        ),
        (
            r#"[{ name: "joint_state", rate_hz: 100 }, { name: "joint_state", rate_hz: 50 }]"#,
            "the topic `joint_state` has two rates",
        ),
        (r#"[{ name: "joint_state", hz: 100 }]"#, "unknown field"),
    ] {
        let launcher = format!(
            r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            deployments: [
                {{ source: {{ name: "arm", tag: "v1" }}, instances: [{{
                    instance_id: "arm_inst",
                    framework: {{ topic_rates: {topic_rates} }},
                }}] }},
            ],
        }}"#
        );
        let error = PeppyLauncherParser::from_content(&launcher)
            .expect_err(topic_rates)
            .to_string();
        assert!(error.contains(reason), "{topic_rates}: {error}");
        assert!(
            error.contains("arm_inst"),
            "the refusal names the instance: {error}"
        );
    }
}

/// An adjustment that only states rates names an operation, an empty list
/// included: it takes every stated rate from its target.
#[test]
fn set_framework_topic_rates_counts_as_an_operation() {
    for topic_rates in [r#"[{ name: "joint_state", rate_hz: 100 }]"#, "[]"] {
        let launcher = format!(
            r#"{{
            peppy_schema: "launcher/v1",
            description: ["A test launcher."],
            components: [
                {{ name: "robot", cardinality: "zero_or_one", options: {{ sim: {{
                    adjustments: [
                        {{ target: "arm_inst", set_framework: {{ topic_rates: {topic_rates} }} }},
                    ],
                }} }} }},
            ],
            deployments: [
                {{ source: {{ name: "arm", tag: "v1" }}, instances: [{{ instance_id: "arm_inst" }}] }},
            ],
        }}"#
        );
        PeppyLauncherParser::from_content(&launcher)
            .unwrap_or_else(|error| panic!("{topic_rates} is an operation: {error}"));
    }
}

/// An adjustment replaces the whole list of the instance and leaves the
/// other knobs as they are, and the report records the list it replaced.
#[test]
fn set_framework_topic_rates_replaces_the_rates_of_the_instance() {
    let launcher = r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "robot", cardinality: "zero_or_one", options: { sim: {
                adjustments: [{ target: "arm_inst", set_framework: { topic_rates: [
                    { name: "joint_state", rate_hz: 30 },
                ] } }],
            } } },
        ],
        deployments: [
            { source: { name: "arm", tag: "v1" }, instances: [{
                instance_id: "arm_inst",
                framework: {
                    restart: "on_failure",
                    topic_rates: [
                        { name: "joint_state", rate_hz: 100 },
                        { name: "wrench", rate_hz: 500 },
                    ],
                },
            }] },
        ],
    }"#;

    let plain = load(launcher)
        .launch(&[], &[])
        .expect("the launcher composes");
    let arm = &plain.launcher.deployments[0].instances[0];
    assert_eq!(
        arm.framework.topic_rates,
        Some(rates(
            r#"[{ name: "joint_state", rate_hz: 100 }, { name: "wrench", rate_hz: 500 }]"#
        ))
    );

    let simulated = load(launcher)
        .launch(&words(&["sim"]), &[])
        .expect("the adjustment applies");
    let arm = &simulated.launcher.deployments[0].instances[0];
    let stated = rates(r#"[{ name: "joint_state", rate_hz: 30 }]"#);
    assert_eq!(arm.framework.topic_rates, Some(stated.clone()));
    assert!(
        arm.framework.restart.is_some(),
        "the other knobs keep their value"
    );

    let entry = simulated
        .report
        .applied
        .iter()
        .find(|entry| entry.change.field() == "framework.topic_rates")
        .expect("the report records the write");
    assert_eq!(entry.target, "arm_inst");
    assert_eq!(
        entry.change,
        AppliedChange::TopicRates {
            old: Some(rates(
                r#"[{ name: "joint_state", rate_hz: 100 }, { name: "wrench", rate_hz: 500 }]"#
            )),
            new: stated,
        }
    );
}
