"""The one writer of every limb that its slot holds.

Every state arrives tagged with the limb that sent it. The driver logs the
instance and the copy of that limb, and sends the positions it read back to
that limb alone as its setpoint, so a limb takes its own value and never
another limb's. The limbs that the slot holds are logged whenever the set
changes, in the order the slot holds them, which is what the cross-daemon
contract tests read.
"""

import asyncio
import time
import traceback

from peppygen import NodeBuilder, NodeRunner
from peppygen.consumed_topics.limbs import joint_states
from peppygen.emitted_topics.limbs import joint_setpoints
from peppygen.parameters import Parameters
from peppylib import BoundMember, NoWriteAccess, ProducerRef

LOG = "[limb-driver]"


def in_copy(member: BoundMember) -> str:
    """The copy a limb belongs to, `-` for one the launcher deploys."""
    return member.copy.name if member.copy else "-"


def held_limbs(node_runner: NodeRunner) -> str:
    """The limbs the slot holds, as `instance/copy` in the order of the slot."""
    return ",".join(
        f"{member.producer.instance_id}/{in_copy(member)}"
        for member in joint_states.bound_members(node_runner)
    )


def copy_of(node_runner: NodeRunner, limb: ProducerRef) -> str:
    return next(
        (
            in_copy(member)
            for member in joint_states.bound_members(node_runner)
            if member.producer == limb
        ),
        "-",
    )


async def report_limbs(node_runner: NodeRunner, params: Parameters) -> None:
    token = node_runner.cancellation_token()
    interval = 1.0 / params.report_rate_hz
    last = None
    while not token.is_cancelled():
        held = held_limbs(node_runner)
        if held != last:
            print(f"{LOG} limbs={held}", flush=True)
            last = held
        await asyncio.sleep(interval)


async def drive_limbs(node_runner: NodeRunner) -> None:
    setpoints = await joint_setpoints.declare_publisher(node_runner)
    async for limb, state in await joint_states.subscribe(node_runner):
        positions = list(state.positions)
        print(
            f"{LOG} state from {limb.instance_id} copy={copy_of(node_runner, limb)} "
            f"positions={positions}",
            flush=True,
        )
        try:
            await setpoints.publish(
                limb, joint_setpoints.build_message(time.time(), positions)
            )
        except NoWriteAccess:
            # The limb reports before its daemon has made the link, and a state
            # can arrive after the limb ended. The next state gets the next try.
            print(f"{LOG} no turn on {limb.instance_id}", flush=True)


async def setup(params: Parameters, node_runner: NodeRunner) -> list[asyncio.Task]:
    print(f"{LOG} up, limbs={held_limbs(node_runner)}", flush=True)
    return [
        asyncio.create_task(report_limbs(node_runner, params)),
        asyncio.create_task(drive_limbs(node_runner)),
    ]


def main() -> None:
    try:
        NodeBuilder().run(setup)
    except Exception:
        traceback.print_exc()
        raise


if __name__ == "__main__":
    main()
