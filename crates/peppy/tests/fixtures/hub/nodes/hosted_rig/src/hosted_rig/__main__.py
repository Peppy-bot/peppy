"""A robot of the hosting simulator.

It attaches under the name of its copy, then reads the state of its limb and
moves it with the service and the action. Every line names the limb that
answered, so a message of another robot would appear here by name.
"""

import asyncio

from peppygen import NodeBuilder, NodeRunner
from peppygen.consumed_actions.limb import move_to
from peppygen.consumed_actions.simulation import attach
from peppygen.consumed_services.limb import nudge
from peppygen.consumed_topics.limb import limb_state
from peppygen.parameters import Parameters

LOG = "[hosted-rig]"
TIMEOUT_S = 15.0
LEAVE_TIMEOUT_S = 4.0
STEPS = 3


async def join_the_simulation(node_runner: NodeRunner) -> None:
    """Attaches the robot for as long as the node runs."""
    request = attach.GoalRequest(robot=node_runner.copy(), limbs=["arm"])
    stay = await attach.ActionHandle.fire_goal(
        node_runner, attach.bound_producer(node_runner), request, TIMEOUT_S
    )
    if not stay.accepted:
        raise RuntimeError(f"the simulator refuses the robot: {stay.refusal}")
    if not (await stay.on_next_feedback_message()).standing:
        raise RuntimeError("the robot does not stand")

    async def leave() -> None:
        await stay.cancel_goal(LEAVE_TIMEOUT_S)
        await stay.get_result(LEAVE_TIMEOUT_S)

    node_runner.on_shutdown(leave)


async def read_the_limb(states) -> None:
    """Logs each limb and life that a state arrives from, once in a row."""
    last = None
    while (received := await states.next()) is not None:
        _limb, state = received
        seen = (state.limb, state.life)
        if seen != last:
            print(f"{LOG} reads {state.limb} in life {state.life}", flush=True)
            last = seen


async def move_the_limb(node_runner: NodeRunner) -> None:
    limb = nudge.bound_producer(node_runner)
    nudged = await nudge.poll(node_runner, limb, TIMEOUT_S)
    print(f"{LOG} nudged {nudged.data.limb}", flush=True)

    goal = await move_to.ActionHandle.fire_goal(
        node_runner, limb, move_to.GoalRequest(steps=STEPS), TIMEOUT_S
    )
    steps = [(await goal.on_next_feedback_message()).step for _ in range(STEPS)]
    result = await goal.get_result(TIMEOUT_S)
    print(f"{LOG} moved {result.data.limb} in steps {steps}", flush=True)


async def setup(_params: Parameters, node_runner: NodeRunner) -> list[asyncio.Task]:
    states = await limb_state.subscribe(node_runner)
    await join_the_simulation(node_runner)
    return [
        asyncio.create_task(read_the_limb(states)),
        asyncio.create_task(move_the_limb(node_runner)),
    ]


def main():
    NodeBuilder().run(setup)


if __name__ == "__main__":
    main()
