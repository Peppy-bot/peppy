"""Watches the arms and limbs the copies of a fleet bring.

One slot binds every arm's joint_states and one reads the setpoints every limb
takes from the driver, both `zero_or_more`. The watch logs both member sets
whenever either changes, in the order the slots hold them, each member with the
copy its instance belongs to and the name it has inside that copy (`none` for
one the launcher binds), and the first message from each member, tagged with
the member that it belongs to.
A member that leaves is forgotten, so a copy that rejoins is heard again. The
cross-daemon set test reads these lines.
"""

import asyncio
import traceback

from peppygen import NodeBuilder, NodeRunner
from peppygen.consumed_topics.arms import joint_states
from peppygen.consumed_topics.limbs import joint_setpoints
from peppygen.parameters import Parameters
from peppylib import BoundMember

LOG = "[set-watch]"


def in_copy(member: BoundMember) -> str:
    """The copy a member belongs to and the name it has inside it, `none` for
    a member the launcher binds outside every copy."""
    if member.copy is None:
        return "none"
    return f"{member.copy.name}/{member.copy.instance_id}"


def listed(members: list[BoundMember]) -> str:
    return ",".join(f"{member.producer.instance_id}:{in_copy(member)}" for member in members)


class Heard:
    """The members a message has been logged from, while they stay members."""

    def __init__(self) -> None:
        self.names: set[str] = set()

    def first(self, name: str) -> bool:
        if name in self.names:
            return False
        self.names.add(name)
        return True

    def keep(self, current: list[str]) -> None:
        self.names &= set(current)


async def report_members(node_runner: NodeRunner, params: Parameters, heard: Heard) -> None:
    token = node_runner.cancellation_token()
    interval = 1.0 / params.report_rate_hz
    last = None
    while not token.is_cancelled():
        arms = joint_states.bound_members(node_runner)
        limbs = joint_setpoints.bound_members(node_runner)
        heard.keep([member.producer.instance_id for member in arms + limbs])
        line = f"members arms=[{listed(arms)}] limbs=[{listed(limbs)}]"
        if line != last:
            print(f"{LOG} {line}", flush=True)
            last = line
        await asyncio.sleep(interval)


async def log_first_messages(subscription, heard: Heard) -> None:
    async for member, _message in subscription:
        if heard.first(member.instance_id):
            print(f"{LOG} received from {member.instance_id}", flush=True)


async def setup(params: Parameters, node_runner: NodeRunner) -> list[asyncio.Task]:
    heard = Heard()
    arms = await joint_states.subscribe(node_runner)
    limbs = await joint_setpoints.subscribe(node_runner)
    return [
        asyncio.create_task(report_members(node_runner, params, heard)),
        asyncio.create_task(log_first_messages(arms, heard)),
        asyncio.create_task(log_first_messages(limbs, heard)),
    ]


def main() -> None:
    try:
        NodeBuilder().run(setup)
    except Exception:
        traceback.print_exc()
        raise


if __name__ == "__main__":
    main()
