import asyncio

from peppygen import NodeBuilder, NodeRunner
from peppygen.consumed_topics.arm import joint_states
from peppygen.emitted_topics.arm import joint_commands
from peppygen.parameters import Parameters
from peppygen.write_access import arm as arm_access
from peppylib import NoWriteAccess

WAYPOINTS = [[0.3, 0.0, 0.0], [0.3, 0.2, -0.1], [0.0, 0.0, 0.0]]
TOLERANCE = 0.01
MAX_VELOCITY = 1.0

# `arm_controller` depends on `arm_link` with `write_access: "while_linked"`:
# it has the write access from the moment the arm is linked, with nothing to
# acquire.


def is_at(positions: list[float], waypoint: list[float]) -> bool:
    return all(
        abs(target - position) < TOLERANCE
        for target, position in zip(waypoint, positions)
    )


async def control_loop(node_runner: NodeRunner) -> None:
    arm = arm_access.bound_producer(node_runner)
    states = await joint_states.subscribe(node_runner)
    commands = await joint_commands.declare_publisher(node_runner)

    # The arm can start after this node. `False` when this node stops first.
    if not await arm_access.wait_linked(node_runner, arm):
        return
    print(f"commanding {arm.instance_id}")

    goal = 0
    async for _arm, state in states:
        if is_at(state.positions, WAYPOINTS[goal]):
            print(f"{arm.instance_id} is at waypoint {goal}")
            goal = (goal + 1) % len(WAYPOINTS)
        command = joint_commands.build_message(WAYPOINTS[goal], MAX_VELOCITY)
        try:
            await commands.publish(arm, command)
        except NoWriteAccess:
            # The arm stopped. The loop goes on once it runs again.
            await arm_access.wait_linked(node_runner, arm)


async def setup(_params: Parameters, node_runner: NodeRunner) -> list[asyncio.Task]:
    return [asyncio.create_task(control_loop(node_runner))]


def main():
    NodeBuilder().run(setup)


if __name__ == "__main__":
    main()
