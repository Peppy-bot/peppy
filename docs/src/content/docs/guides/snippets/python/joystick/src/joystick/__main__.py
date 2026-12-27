import asyncio

from peppygen import NodeBuilder, NodeRunner
from peppygen.consumed_topics.base import base_states
from peppygen.emitted_topics.base import velocity_commands
from peppygen.parameters import Parameters
from peppygen.write_access import base as base_access
from peppylib import WriteAccessHeld

# `joystick` depends on `velocity_drive` with `write_access: "on_demand"`: it
# reads `base_states` at any time, and sends `velocity_commands` under a grant
# that it acquires and releases.


async def drive_forward(node_runner: NodeRunner) -> None:
    """Drives the base 0.2 m forward, as a person who takes the joystick does."""
    base = base_access.bound_producer(node_runner)
    states = await base_states.subscribe(node_runner)
    commands = await velocity_commands.declare_publisher(node_runner)

    # The answer comes at once: there is no queue for a base that another
    # writer drives.
    try:
        grant = await base_access.acquire(node_runner, base)
    except WriteAccessHeld as held:
        print(f"{held.holder} drives {base.instance_id}")
        return
    print(f"driving {base.instance_id}")

    # The base comes to rest and is free for the next writer when the block
    # ends, also when it ends with an exception.
    async with grant:
        start = None
        async for _base, state in states:
            if start is None:
                start = state.distance
            if state.distance - start >= 0.2:
                break
            await commands.publish(grant, velocity_commands.build_message(0.5))
    print(f"let go of {base.instance_id}")


async def setup(_params: Parameters, node_runner: NodeRunner) -> list[asyncio.Task]:
    return [asyncio.create_task(drive_forward(node_runner))]


def main():
    NodeBuilder().run(setup)


if __name__ == "__main__":
    main()
