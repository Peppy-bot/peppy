//! Harness rendering, the Python twin of the Rust backend's test: the
//! cardinality of a dependency slot types its `start` keywords (a
//! `zero_or_one` slot gets `<link>_vacant`, a multi slot an instance count and
//! explicit names, a `one` slot neither), and the names that a mock gives its
//! members stay clear of its own.

use super::*;
use crate::generator::testgen::{DepLinkSpec, DepTopicSpec, TargetSpec, TestGenRegistry};
use std::assert_matches;
use tempfile::TempDir;

/// A dependency slot `camera` whose producer emits one topic per name.
fn registry_with_camera(cardinality: Cardinality, topics: &[&str]) -> TestGenRegistry {
    let mut registry = TestGenRegistry::default();
    registry.record_node_identity("relay_node", "v1");
    registry.deps.insert(
        "camera".to_string(),
        DepLinkSpec {
            producer_name: "uvc_camera".to_string(),
            target: TargetSpec::Node {
                name: "uvc_camera".to_string(),
                tag: "v1".to_string(),
            },
            cardinality,
            topics: topics
                .iter()
                .map(|name| DepTopicSpec {
                    name: (*name).to_string(),
                    module_link: "camera".to_string(),
                    format: MessageFormat::default(),
                    retention: TopicRetention::LiveOnly,
                })
                .collect(),
            services: Vec::new(),
            actions: Vec::new(),
            commands: None,
        },
    );
    registry
}

fn registry_with_camera_topics(names: &[&str]) -> TestGenRegistry {
    registry_with_camera(Cardinality::One, names)
}

fn rendered_harness(registry: &TestGenRegistry) -> String {
    let node_dir = TempDir::new().unwrap();
    rendered_harness_in(PythonGenerator::new(), registry, node_dir.path())
}

fn rendered_harness_in(
    mut generator: PythonGenerator,
    registry: &TestGenRegistry,
    node_dir: &Path,
) -> String {
    fixtures::render(&mut generator, registry, node_dir).unwrap();
    generator
        .into_artifacts()
        .into_iter()
        .find(|artifact| artifact.module_path == vec!["harness".to_string()])
        .expect("fixtures::render emits the harness artifact")
        .code_output
}

#[test]
fn an_optional_dep_slot_gets_a_vacant_kwarg() {
    let rendered = rendered_harness(&registry_with_camera(Cardinality::ZeroOrOne, &[]));
    assert_contains_all(
        &rendered,
        &[
            "camera_vacant=False",
            "if not camera_vacant:",
            "with_vacant_producer_slot(\"camera\")",
        ],
    );
}

#[test]
fn a_required_dep_slot_has_no_vacant_kwarg() {
    let rendered = rendered_harness(&registry_with_camera(Cardinality::One, &[]));
    assert!(rendered.contains("with_bound_producer("));
    assert!(
        !rendered.contains("camera_vacant"),
        "a slot the deployment cannot leave vacant must not offer a vacant boot"
    );
}

#[test]
fn a_multi_dep_slot_gets_an_instance_count_and_one_mock_per_member() {
    let rendered = rendered_harness(&registry_with_camera(Cardinality::ZeroOrMore, &[]));
    assert_contains_all(
        &rendered,
        &[
            "camera_instances=0",
            "camera_instance_ids=None",
            "for member in dep_camera_member_names:",
            "Mock.start(router, member)",
        ],
    );
    assert!(
        !rendered.contains("camera_vacant"),
        "a multi slot has no vacant boot; no instance is its empty state"
    );

    let floored = rendered_harness(&registry_with_camera(Cardinality::OneOrMore, &[]));
    assert!(
        floored.contains("camera_instances=1"),
        "a one_or_more slot starts one mock producer by default"
    );
}

#[test]
fn a_multi_instance_contract_slot_gets_a_target_override() {
    let mut registry = TestGenRegistry::default();
    registry.record_node_identity("relay_node", "v1");
    registry.deps.insert(
        "motor_health".to_string(),
        DepLinkSpec {
            producer_name: "motor_health".to_string(),
            target: TargetSpec::Contract {
                name: "motor_health".to_string(),
                tag: "v1".to_string(),
            },
            cardinality: Cardinality::ZeroOrMore,
            topics: Vec::new(),
            services: Vec::new(),
            actions: Vec::new(),
            commands: None,
        },
    );
    let rendered = rendered_harness(&registry);
    assert_contains_all(
        &rendered,
        &[
            "motor_health_instances",
            "motor_health_targets",
            "if motor_health_targets is not None else",
        ],
    );
}

#[test]
fn every_harness_carries_the_daemon_clock_stand_in() {
    // The clock is node-invariant, so even a registry with no slots at all
    // gets the full surface: the kwarg, the stand-in it starts, the
    // standalone seeding, the readiness-barrier entry, and the node the
    // stand-in's ticks wait on.
    let mut registry = TestGenRegistry::default();
    registry.record_node_identity("relay_node", "v1");
    let rendered = rendered_harness(&registry);
    assert_contains_all(
        &rendered,
        &[
            "clock=\"wall\"",
            "MockClock.start(",
            "MOCK_CLOCK_INSTANCE_ID",
            "harness_clock,",
            ".with_clock(clock.binding())",
            "service_readiness = [clock.readiness()]",
            "await clock.attach(core.node_runner)",
            "clock=clock,",
        ],
    );
}

#[test]
fn a_member_named_after_one_of_the_mock_s_own_bindings_takes_its_link_qualified_name() {
    let mut generator = PythonGenerator::new();
    mock::render(&mut generator, &registry_with_camera_topics(&["session"]))
        .expect("a member named after the mock's own `session` renders");
    let camera = generator
        .into_artifacts()
        .into_iter()
        .find(|artifact| artifact.module_path == ["deps", "camera"])
        .expect("the camera mock is rendered");
    assert!(
        camera
            .code_output
            .contains("self.camera_session = camera_session"),
        "the member is reached as `camera_session`:\n{}",
        camera.code_output
    );
    assert!(
        camera.code_output.contains("self._session = session"),
        "the mock keeps its own `session`:\n{}",
        camera.code_output
    );
}

#[test]
fn a_link_qualified_name_still_collides_with_a_member_that_carries_it() {
    let mut generator = PythonGenerator::new();
    let error = mock::render(
        &mut generator,
        &registry_with_camera_topics(&["session", "camera_session"]),
    )
    .expect_err("two members on one attribute must not render");
    assert_matches!(
            &error,
            crate::error::Error::ModuleNameCollision { sanitized, first, second, .. }
                if sanitized == "camera_session"
                    && first == "camera/session"
                    && second == "camera/camera_session",
        "expected `session` and `camera_session` to collide on `camera_session`, got: {error}"
    );
}

/// The mock publisher of a consumed topic and the fixture subscription of an
/// emitted topic each declare their topic's retention.
#[test]
fn a_retaining_topic_reaches_its_mock_publisher_and_its_fixture_subscription() {
    let registry = TestGenRegistry::with_retaining_topics();
    const DECLARED: &str = "retention=peppylib.TopicRetention.latest(3),";

    let declares_in = |artifacts: Vec<InterfaceArtifact>, call: &str| {
        artifacts.iter().any(|artifact| {
            artifact.code_output.contains(call) && artifact.code_output.contains(DECLARED)
        })
    };

    let mut generator = PythonGenerator::new();
    mock::render(&mut generator, &registry).unwrap();
    assert!(
        declares_in(
            generator.into_artifacts(),
            "peppylib.testing.TestTopicPublisher.declare("
        ),
        "the mock publisher declares the retention"
    );

    let mut generator = PythonGenerator::new();
    let node_dir = TempDir::new().unwrap();
    fixtures::render(&mut generator, &registry, node_dir.path()).unwrap();
    assert!(
        declares_in(
            generator.into_artifacts(),
            "peppylib.TopicMessenger.subscribe("
        ),
        "the fixture subscription declares the retention"
    );
}

/// Production keys an emitted topic's schema on the raw topic name, so a
/// name that is a Rust keyword stays `loop`. The fixture subscription decodes
/// on that same key: both land on one capnp file instead of colliding on the
/// shared `loop_message` stem.
#[test]
fn an_emitted_topic_named_after_a_rust_keyword_shares_its_production_schema() {
    let mut generator = PythonGenerator::new();
    generator.set_node_identity("node", "v1");
    let topic: NativeEmittedTopic = json5::from_str(
        r#"{ name: "loop", description: "A test member.", message_format: { x: "u8" } }"#,
    )
    .unwrap();
    generator.add_emitted_topic(&topic, None).unwrap();

    let registry = std::mem::take(&mut generator.testgen);
    let node_dir = TempDir::new().unwrap();
    let rendered = fixtures::render(&mut generator, &registry, node_dir.path());

    assert!(
        rendered.is_ok(),
        "the fixture codec must reuse the production schema, got: {rendered:?}"
    );
    assert_eq!(generator.schemas.len(), 1);
}

/// The baked node directory is the one arbitrary user string in the harness.
/// A path holding a combining character (an NFD name, common on macOS) must
/// still be a valid Python string literal: Rust's `{:?}` writes it as
/// `\u{301}`, an escape Python rejects with a `SyntaxError`.
#[test]
fn a_node_directory_with_a_combining_character_bakes_as_a_python_literal() {
    let mut registry = TestGenRegistry::default();
    registry.record_node_identity("relay_node", "v1");
    let temp = TempDir::new().unwrap();
    let node_dir = temp.path().join("jose\u{301}");
    std::fs::create_dir(&node_dir).unwrap();
    let canonical = std::fs::canonicalize(&node_dir).unwrap();

    let rendered = rendered_harness_in(PythonGenerator::new(), &registry, &node_dir);

    let expected = format!("_SYNC_TIME_NODE_DIR = \"{}\"", canonical.display());
    assert!(
        rendered.contains(&expected),
        "the raw path must be baked verbatim, expected `{expected}` in:\n{rendered}"
    );
    assert!(
        !rendered.contains("\\u{"),
        "no Rust-only `\\u{{...}}` escape may reach the Python source"
    );
}

/// A schema whose every leaf has a default, nested group included, bakes
/// the defaults as one dict literal in which the group is a nested dict.
#[test]
fn fully_defaulted_parameters_bake_a_nested_dict_literal() {
    let mut registry = TestGenRegistry::default();
    registry.record_node_identity("relay_node", "v1");
    let parameters: config::ParameterSchema = json5::from_str(
        r#"{
            frame_rate: { $type: "u32", $default: 30 },
            calibration: {
                $type: "object",
                offset: { $type: "f64", $default: 0.5 },
                enabled: { $type: "bool", $default: true }
            }
        }"#,
    )
    .unwrap();
    let mut generator = PythonGenerator::new();
    generator.set_parameters(parameters);
    let node_dir = TempDir::new().unwrap();

    let rendered = rendered_harness_in(generator, &registry, node_dir.path());

    let expected = r#"_DEFAULT_PARAMETERS = {"calibration": {"enabled": True, "offset": 0.5}, "frame_rate": 30}"#;
    assert!(
        rendered.contains(expected),
        "expected `{expected}` in:\n{rendered}"
    );
}
