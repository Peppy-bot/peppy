//! End-to-end proof that each slot of one contract has its own messages
//! (Rust): one generated node calls the service and runs the action of four
//! arms of one contract, whose messages differ by slot, against the generated
//! mocks over a real router. The arrays of the messages are typed by their
//! length, so the node builds only when each slot has its own.

use crate::contract_slots_fixtures::{contract_slots_node_config, register_contract_slots_node};
use crate::helpers::{RUST_STUB_EXECUTION, generate_node_project, run_harness_tests};

const NODE_LIB: &str = r#"
use peppygen::emitted_topics::status;
use peppygen::{DEFAULT_FEEDBACK_BOUND, NodeRunner, Result};
use std::sync::Arc;
use std::time::Duration;

const CALL_BOUND: Duration = Duration::from_secs(10);

/// Calls the arm of the slot `$arm`, whose messages hold `$joints` joints in
/// the field `$field`, and gives everything that the arm answered.
macro_rules! drive {
    ($runner:expr, $arm:ident, $field:ident, $joints:literal) => {{
        use peppygen::consumed_actions::$arm::follow_path;
        use peppygen::consumed_services::$arm::move_joints;

        let arm = move_joints::bound_producer($runner);
        let request = move_joints::Request { $field: [1.0; $joints] };
        let moved = move_joints::poll($runner, arm, CALL_BOUND, request).await?.data;
        let goal = follow_path::GoalRequest { $field: [2.0; $joints] };
        let mut goal =
            follow_path::ActionHandle::fire_goal($runner, arm, CALL_BOUND, goal, DEFAULT_FEEDBACK_BOUND)
                .await?;
        let start = goal.data.take().expect("the arm accepts the goal");
        let feedback = goal.on_next_feedback_message().await?;
        let follow_path::ResultOutcome::Completed(result) =
            goal.get_result(CALL_BOUND).await?.outcome
        else {
            panic!("the arm completes the goal");
        };
        let answers: [[f64; $joints]; 4] =
            [moved.$field, start.$field, feedback.$field, result.$field];
        format!("{} {answers:?}", stringify!($arm))
    }};
}

pub async fn setup(
    _parameters: peppygen::Parameters,
    node_runner: Arc<NodeRunner>,
) -> Result<()> {
    let reports = status::declare_publisher(&node_runner).await?;
    for line in [
        drive!(&node_runner, left_arm, positions, 7),
        drive!(&node_runner, right_arm, positions, 6),
        drive!(&node_runner, spare_arm, positions, 7),
        drive!(&node_runner, next_arm, angles, 7),
    ] {
        reports.publish(status::build_message(line)?).await?;
    }
    Ok(())
}
"#;

const NODE_TESTS: &str = r#"
use peppygen::fixtures::harness::{Config, Harness};
use std::time::Duration;

const PATIENCE: Duration = Duration::from_secs(10);

/// Answers the calls of the node as the arm `$arm`, and gives the report that
/// the node makes of the answers.
macro_rules! answer {
    ($mocks:expr, $arm:ident, $field:ident, $joints:literal) => {{
        use peppygen::mock::deps::$arm::{follow_path, move_joints};

        let arm = &mut $mocks.deps.$arm;
        let (request, responder) = arm.move_joints.next_request(PATIENCE).await.unwrap();
        assert_eq!(request.$field, [1.0; $joints]);
        let moved = move_joints::ResponseData { $field: [3.0; $joints] };
        responder.respond(moved).await.unwrap();

        let pending = arm.follow_path.next_goal(PATIENCE).await.unwrap();
        assert_eq!(pending.request.$field, [2.0; $joints]);
        let start = follow_path::GoalResponseData { $field: [4.0; $joints] };
        let goal = pending.accept(start).await.unwrap();
        let feedback = follow_path::FeedbackMessage { $field: [5.0; $joints] };
        goal.publish_feedback(&feedback).await.unwrap();
        let result = follow_path::ResultResponseData { $field: [6.0; $joints] };
        goal.complete(&result).await.unwrap();
        let answers = [3.0, 4.0, 5.0, 6.0].map(|value: f64| [value; $joints]);
        format!("{} {answers:?}", stringify!($arm))
    }};
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_slot_of_one_contract_speaks_its_own_messages() {
    let (mut harness, mut mocks) =
        Harness::start_with(Config::default(), NODE::setup).await.unwrap();
    let expected = [
        answer!(mocks, left_arm, positions, 7),
        answer!(mocks, right_arm, positions, 6),
        answer!(mocks, spare_arm, positions, 7),
        answer!(mocks, next_arm, angles, 7),
    ];
    for line in expected {
        let report = tokio::time::timeout(PATIENCE, harness.emitted.status.next())
            .await
            .expect("the node should report each arm")
            .expect("the report should decode")
            .expect("the subscription should be open");
        assert_eq!(report.line, line);
    }
    harness.shutdown().await.unwrap();
}
"#;

#[test]
fn slots_of_one_contract_keep_their_own_message_formats() {
    let temp_dir = tempfile::TempDir::new_in(config_test_support::test_tmp_root()).unwrap();
    let user_node = generate_node_project::<generator::RustGenerator>(
        &temp_dir,
        &contract_slots_node_config(RUST_STUB_EXECUTION),
        |generator| {
            generator.set_node_identity("generated_node", "v1");
            register_contract_slots_node(generator);
        },
    );
    run_harness_tests(&user_node, NODE_LIB, NODE_TESTS);
}
