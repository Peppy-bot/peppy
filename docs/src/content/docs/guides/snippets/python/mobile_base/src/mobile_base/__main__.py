import asyncio
import time
from dataclasses import dataclass

from peppygen import NodeBuilder, NodeRunner
from peppygen.consumed_topics.drive import velocity_commands
from peppygen.emitted_topics.drive import base_states
from peppygen.parameters import Parameters
from peppylib import Turn

PERIOD = 0.02
# The contract says that the base rests when no command arrives for this long.
COMMAND_WINDOW = 0.5

# `mobile_base` implements `velocity_drive`: it emits `base_states` to every
# consumer, and takes `velocity_commands` from the one consumer that has the
# write access. Each command comes with its turn, which ends when the writer
# lets go, stops or is replaced.


@dataclass
class Commanded:
    turn: Turn
    velocity: float
    arrived: float


class Base:
    def __init__(self) -> None:
        self.last: Commanded | None = None

    async def follow_commands(self, node_runner: NodeRunner) -> None:
        async for turn, command in await velocity_commands.subscribe(node_runner):
            if self.last is None or self.last.turn != turn:
                print(f"{turn.writer} drives")
            self.last = Commanded(turn, command.velocity, time.monotonic())

    def drive_motors(self) -> float:
        """Sets the motors for one control period, and answers the velocity
        they got."""
        last = self.last
        if last is None or time.monotonic() - last.arrived >= COMMAND_WINDOW:
            return 0.0
        # `None` once the turn ended, so the base rests even if the last
        # command of the writer said to move. Inside the `with` block, the turn
        # cannot end and no other writer can start.
        permit = last.turn.try_apply()
        if permit is None:
            return 0.0
        with permit:
            return last.velocity

    async def control(self, node_runner: NodeRunner) -> None:
        states = await base_states.declare_publisher(node_runner)
        distance = 0.0
        while True:
            velocity = self.drive_motors()
            distance += velocity * PERIOD
            await states.publish(base_states.build_message(distance, velocity))
            await asyncio.sleep(PERIOD)


async def setup(_params: Parameters, node_runner: NodeRunner) -> list[asyncio.Task]:
    base = Base()
    return [
        asyncio.create_task(base.follow_commands(node_runner)),
        asyncio.create_task(base.control(node_runner)),
    ]


def main():
    NodeBuilder().run(setup)


if __name__ == "__main__":
    main()
