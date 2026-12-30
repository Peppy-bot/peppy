"""A limb that reports its own value as the position of every joint and logs
the setpoints it takes, each with its writer. The driver sends each limb the
positions that limb reported, so every value this log carries is its own.
"""

import asyncio
import time
import traceback

from peppygen import NodeBuilder, NodeRunner
from peppygen.consumed_topics.limb import joint_setpoints
from peppygen.emitted_topics.limb import joint_states
from peppygen.parameters import Parameters
from peppygen.write_access import limb as limb_access

LOG = "[driven-limb]"
JOINTS = 7


async def report_states(node_runner: NodeRunner, params: Parameters) -> None:
    states = await joint_states.declare_publisher(node_runner)
    token = node_runner.cancellation_token()
    interval = 1.0 / params.publish_rate_hz
    while not token.is_cancelled():
        tracking = limb_access.writer(node_runner) is not None
        await states.publish(
            joint_states.build_message(time.time(), [params.value] * JOINTS, tracking)
        )
        await asyncio.sleep(interval)


async def take_setpoints(node_runner: NodeRunner, me: str) -> None:
    async for turn, setpoint in await joint_setpoints.subscribe(node_runner):
        permit = turn.try_apply()
        if permit is None:
            continue
        with permit:
            print(
                f"{LOG} {me} took positions={list(setpoint.positions)} "
                f"from {turn.writer.instance.instance_id}",
                flush=True,
            )


async def setup(params: Parameters, node_runner: NodeRunner) -> list[asyncio.Task]:
    me = node_runner.copy() or "outside-a-copy"
    print(f"{LOG} {me} up with value {params.value}", flush=True)
    return [
        asyncio.create_task(report_states(node_runner, params)),
        asyncio.create_task(take_setpoints(node_runner, me)),
    ]


def main() -> None:
    try:
        NodeBuilder().run(setup)
    except Exception:
        traceback.print_exc()
        raise


if __name__ == "__main__":
    main()
