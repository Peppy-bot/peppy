//! End-to-end proof that each slot of one contract has its own messages
//! (Python): one generated node calls the service and runs the action of four
//! arms of one contract, whose messages differ by slot, against the generated
//! mocks over a real router. Twin of `rust/contract_slots_distinct_formats.rs`.

use crate::contract_slots_fixtures::{contract_slots_node_config, register_contract_slots_node};
use crate::helpers::{PYTHON_STUB_EXECUTION, generate_node_project, run_python_check};
use std::fs;

const NODE: &str = r#"
from importlib import import_module

from peppygen.emitted_topics import status

CALL_BOUND = 10.0
# The field of the messages of each slot, and the joints that it holds.
ARMS = {
    "left_arm": ("positions", 7),
    "right_arm": ("positions", 6),
    "spare_arm": ("positions", 7),
    "next_arm": ("angles", 7),
}


async def setup(_parameters, node_runner):
    """Calls each arm in turn, and reports everything that it answered."""
    reports = await status.declare_publisher(node_runner)
    for name, (field, joints) in ARMS.items():
        move_joints = import_module(f"peppygen.consumed_services.{name}.move_joints")
        follow_path = import_module(f"peppygen.consumed_actions.{name}.follow_path")
        arm = move_joints.bound_producer(node_runner)
        request = move_joints.Request(**{field: [1.0] * joints})
        moved = await move_joints.poll(node_runner, arm, request, CALL_BOUND)
        request = follow_path.GoalRequest(**{field: [2.0] * joints})
        goal = await follow_path.ActionHandle.fire_goal(node_runner, arm, request, CALL_BOUND)
        feedback = await goal.on_next_feedback_message()
        result = await goal.get_result(CALL_BOUND)
        assert result.status is follow_path.ResultStatus.COMPLETED, result
        messages = [moved.data, goal.data, feedback, result.data]
        answers = [getattr(message, field) for message in messages]
        await reports.publish(status.build_message(f"{name} {answers}"))
"#;

const CHECK: &str = r#"
import asyncio

import node
from peppygen.fixtures import harness
from peppygen.mock import deps

PATIENCE = 10.0


async def answer(mocks, name, field, joints):
    """Answers the calls of the node as the arm `name`, and gives the report
    that the node makes of the answers. An answer with one joint more than the
    arm has does not leave the mock."""
    messages, arm = getattr(deps, name), getattr(mocks.deps, name)
    request, responder = await arm.move_joints.next_request(PATIENCE)
    assert getattr(request, field) == [1.0] * joints, request
    try:
        await responder.respond(messages.MoveJointsResponseData(**{field: [0.0] * (joints + 1)}))
    except ValueError as error:
        print(f"refused as expected: {error}", flush=True)
    else:
        raise AssertionError(f"{name} takes {joints + 1} joints")
    await responder.respond(messages.MoveJointsResponseData(**{field: [3.0] * joints}))

    pending = await arm.follow_path.next_goal(PATIENCE)
    assert getattr(pending.request, field) == [2.0] * joints, pending.request
    start = messages.FollowPathGoalResponseData(**{field: [4.0] * joints})
    goal = await pending.accept(start)
    await goal.publish_feedback(messages.FollowPathFeedbackMessage(**{field: [5.0] * joints}))
    await goal.complete(messages.FollowPathResultResponseData(**{field: [6.0] * joints}))
    return f"{name} {[[value] * joints for value in (3.0, 4.0, 5.0, 6.0)]}"


async def main():
    async with harness.start(node.setup) as running:
        for name, (field, joints) in node.ARMS.items():
            expected = await answer(running.mocks, name, field, joints)
            report = await asyncio.wait_for(running.emitted.status.next(), PATIENCE)
            assert report.line == expected, (report.line, expected)


asyncio.run(main())
"#;

#[test]
fn slots_of_one_contract_keep_their_own_message_formats() {
    let temp_dir = tempfile::TempDir::new_in(config_test_support::test_tmp_root()).unwrap();
    let user_node = generate_node_project::<generator::PythonGenerator>(
        &temp_dir,
        &contract_slots_node_config(PYTHON_STUB_EXECUTION),
        |generator| {
            generator.set_node_identity("generated_node", "v1");
            register_contract_slots_node(generator);
        },
    );
    fs::write(user_node.join("node.py"), NODE).unwrap();
    run_python_check(
        &user_node,
        CHECK,
        "the calls of the generated node to each slot",
    );
}
