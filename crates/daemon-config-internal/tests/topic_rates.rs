//! The rules the rates a launcher states for the topics of an instance are
//! held to: an instance writes them in `framework.topic_rates`, an
//! adjustment writes them through `set_framework`, and one topic takes one
//! rate.

mod common;

use common::{copy_name, load, name, words, write};
use config::rate::{RateHz, TopicRateOverrides};
use daemon_config::launcher::{
    AppliedChange, CompositionError, JoinRequest, PeppyLauncherParser, PreparedLauncher,
    RunningStack,
};
use std::assert_matches;
use std::path::Path;
use tempfile::tempdir;

/// A launcher on disk, held ready to compose as `stack launch` holds it.
fn prepare(directory: &Path, document: &str) -> PreparedLauncher {
    let file = write(&directory.join("fleet.json5"), document);
    let parsed = PeppyLauncherParser::from_content(document).expect("the launcher parses");
    PreparedLauncher::load(&parsed, &file).expect("the fragments load")
}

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
            "a rate is a number of hertz above zero",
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

/// A stack with an engine, and a robot of which each copy states the rates
/// of the topics of the engine: `options` are the options of the robot, and
/// `engine_framework` the `framework` of the engine instance.
fn fleet(engine_framework: &str, options: &str, copies: &str) -> String {
    format!(
        r#"{{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            {{ name: "simulation", options: {{ engine: {{ deployments: [
                {{ source: {{ name: "engine", tag: "v1" }}, instances: [
                    {{ instance_id: "engine_inst", framework: {engine_framework} }}
                ] }}
            ] }} }} }},
            {{ name: "robot", cardinality: "zero_or_more", options: {{ {options} }} }}
        ],
        deployments: [{{ simulation: "engine" }}{copies}]
    }}"#
    )
}

/// The option `name` of the robot, which states `topic_rates` on the engine.
fn option_stating(name: &str, topic_rates: &str) -> String {
    format!(
        r#"{name}: {{ deployments: [{{ source: {{ name: "arm", tag: "v1" }},
                                      instances: [{{ instance_id: "arm_inst" }}] }}],
                     adjustments: [{{ target: "engine_inst",
                                      set_framework: {{ topic_rates: {topic_rates} }} }}] }}"#
    )
}

/// Each copy writes the rates of the instance it adjusts, so two copies agree
/// on one list, and two lists on one instance are a conflict.
#[test]
fn copies_agree_on_the_topic_rates_they_write() {
    let directory = tempdir().unwrap();
    let options = [
        option_stating("fast", r#"[{ name: "clock", rate_hz: 1000 }]"#),
        option_stating("slow", r#"[{ name: "clock", rate_hz: 100 }]"#),
    ]
    .join(",\n");
    let agreed = prepare(
        directory.path(),
        &fleet(
            "{}",
            &options,
            r#", { robot: "fast", instances: [{ instance_id: "alpha" }, { instance_id: "bravo" }] }"#,
        ),
    )
    .launch(&[], &[])
    .expect("two copies that write one list agree");
    assert_eq!(
        agreed.launcher.deployments[0].instances[0]
            .framework
            .topic_rates,
        Some(rates(r#"[{ name: "clock", rate_hz: 1000 }]"#))
    );

    let error = prepare(
        directory.path(),
        &fleet(
            "{}",
            &options,
            r#", { robot: "fast", instances: [{ instance_id: "alpha" }] },
               { robot: "slow", instances: [{ instance_id: "bravo" }] }"#,
        ),
    )
    .launch(&[], &[])
    .expect_err("two lists on one instance disagree");
    assert_matches!(&error, CompositionError::CopiesConflict { first, second, target, .. }
            if first == "alpha" && second == "bravo" && target == "engine_inst.framework.topic_rates",
        "{error}"
    );
}

/// A join writes an instance of the running stack only with what it already
/// holds: a copy that changes its rates is refused naming the field and both
/// lists, and a copy that states the same rates is admitted, with the list
/// of the running instance in its report.
#[test]
fn join_refuses_changed_topic_rates() {
    let directory = tempdir().unwrap();
    let options = [
        option_stating("slow", r#"[{ name: "clock", rate_hz: 100 }]"#),
        option_stating("same", r#"[{ name: "clock", rate_hz: 1000 }]"#),
    ]
    .join(",\n");
    let prepared = prepare(
        directory.path(),
        &fleet(
            r#"{ topic_rates: [{ name: "clock", rate_hz: 1000 }] }"#,
            &options,
            "",
        ),
    );
    let launch = prepared.launch(&[], &[]).expect("the stack launches");
    let join = |option: &str, copy: &str| {
        prepared.join(
            JoinRequest {
                option: &name(option),
                name: &copy_name(copy),
                words: &[],
                arguments: &[],
            },
            RunningStack {
                selection: &launch.selection,
                launcher: &launch.launcher,
            },
        )
    };
    let error = join("slow", "alpha").expect_err("the join changes the rates of the engine");
    assert_matches!(&error, CompositionError::JoinChangesExisting { instance, changes, .. }
            if instance == "engine_inst"
                && changes == r#"framework.topic_rates: [{"name":"clock","rate_hz":1000}] -> [{"name":"clock","rate_hz":100}]"#,
        "{error}"
    );

    let joined = join("same", "bravo").expect("a join that writes what runs is admitted");
    let running = rates(r#"[{ name: "clock", rate_hz: 1000 }]"#);
    let entry = joined
        .report
        .applied
        .iter()
        .find(|entry| entry.change.field() == "framework.topic_rates")
        .expect("the report records the write");
    assert_eq!(
        entry.change,
        AppliedChange::TopicRates {
            old: Some(running.clone()),
            new: running,
        }
    );
}

/// The order of a list says nothing: a copy that states the rates of the
/// running instance in another order changes nothing, and its join is
/// admitted.
#[test]
fn join_admits_the_rates_of_the_instance_in_another_order() {
    let directory = tempdir().unwrap();
    let running =
        r#"[{ name: "clock", rate_hz: 1000 }, { link_id: "sim", name: "state", rate_hz: 50 }]"#;
    let reordered =
        r#"[{ link_id: "sim", name: "state", rate_hz: 50 }, { name: "clock", rate_hz: 1000 }]"#;
    let prepared = prepare(
        directory.path(),
        &fleet(
            &format!("{{ topic_rates: {running} }}"),
            &option_stating("reordered", reordered),
            "",
        ),
    );
    let launch = prepared.launch(&[], &[]).expect("the stack launches");
    let joined = prepared
        .join(
            JoinRequest {
                option: &name("reordered"),
                name: &copy_name("alpha"),
                words: &[],
                arguments: &[],
            },
            RunningStack {
                selection: &launch.selection,
                launcher: &launch.launcher,
            },
        )
        .expect("the same rates in another order change nothing");
    let entry = joined
        .report
        .applied
        .iter()
        .find(|entry| entry.change.field() == "framework.topic_rates")
        .expect("the report records the write");
    assert_eq!(
        entry.change,
        AppliedChange::TopicRates {
            old: Some(rates(running)),
            new: rates(reordered),
        }
    );
}

/// An instance with no list and one with an empty list both state no rate:
/// a copy that writes an empty list on an instance with none changes nothing,
/// and its join is admitted.
#[test]
fn join_admits_an_empty_list_on_an_instance_that_states_no_rate() {
    let directory = tempdir().unwrap();
    let prepared = prepare(
        directory.path(),
        &fleet("{}", &option_stating("none", "[]"), ""),
    );
    let launch = prepared.launch(&[], &[]).expect("the stack launches");
    prepared
        .join(
            JoinRequest {
                option: &name("none"),
                name: &copy_name("alpha"),
                words: &[],
                arguments: &[],
            },
            RunningStack {
                selection: &launch.selection,
                launcher: &launch.launcher,
            },
        )
        .expect("an empty list on an instance with no rate changes nothing");
}

/// The report of a launch says what each adjustment wrote, with the list it
/// replaced.
#[test]
fn the_report_renders_the_two_lists_of_a_topic_rates_change() {
    let launcher = r#"{
        peppy_schema: "launcher/v1",
        description: ["A test launcher."],
        components: [
            { name: "robot", cardinality: "zero_or_one", options: { sim: {
                adjustments: [{ target: "arm_inst", set_framework: { topic_rates: [
                    { link_id: "follower", name: "state", rate_hz: 30 },
                ] } }],
            } } },
        ],
        deployments: [
            { source: { name: "arm", tag: "v1" }, instances: [{ instance_id: "arm_inst" }] },
        ],
    }"#;
    let simulated = load(launcher)
        .launch(&words(&["sim"]), &[])
        .expect("the adjustment applies");
    let lines = simulated.report.render_lines();
    assert!(
        lines.iter().any(|line| line.contains(
            r#"arm_inst.framework.topic_rates: (absent) -> [{"link_id":"follower","name":"state","rate_hz":30}]"#
        )),
        "{lines:#?}"
    );
}
