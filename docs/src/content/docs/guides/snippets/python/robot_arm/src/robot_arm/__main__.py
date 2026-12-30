import asyncio
from dataclasses import dataclass

from peppygen import NodeBuilder, NodeRunner, clock
from peppygen.consumed_topics.joints import joint_commands
from peppygen.emitted_topics.joints import joint_states
from peppygen.parameters import Parameters
from peppylib import Turn

PERIOD_S = 0.01

# `robot_arm` implements `arm_link`: it emits `joint_states` to every consumer,
# and takes `joint_commands` from the one consumer that has the write access.


@dataclass
class Commanded:
    turn: Turn
    target_positions: list[float]
    max_velocity: float


class Arm:
    def __init__(self) -> None:
        self.positions = [0.0, 0.0, 0.0]
        self.commanded: Commanded | None = None

    async def follow_commands(self, node_runner: NodeRunner) -> None:
        async for turn, command in await joint_commands.subscribe(node_runner):
            if self.commanded is None or self.commanded.turn != turn:
                print(f"{turn.writer} commands the arm")
            self.commanded = Commanded(
                turn, command.target_positions, command.max_velocity
            )

    def move_joints(self) -> list[float]:
        """Moves the joints for one control period, and answers their
        velocities."""
        commanded = self.commanded
        if commanded is None:
            return [0.0, 0.0, 0.0]
        # `None` once the turn ended, so the arm stops where it is even if the
        # last command of the writer is still far.
        permit = commanded.turn.try_apply()
        if permit is None:
            return [0.0, 0.0, 0.0]
        with permit:
            reach = commanded.max_velocity * PERIOD_S
            steps = [
                max(-reach, min(reach, target - position))
                for target, position in zip(commanded.target_positions, self.positions)
            ]
            self.positions = [
                position + step for position, step in zip(self.positions, steps)
            ]
        return [step / PERIOD_S for step in steps]

    async def control(
        self, node_runner: NodeRunner, instance_clock: clock.PeppyClock
    ) -> None:
        states = await joint_states.declare_publisher(node_runner)
        # At once on a wall binding; at the first tick on a simulated domain.
        await instance_clock.started()
        steps = instance_clock.steps(PERIOD_S)
        while True:
            await steps.next_step()
            velocities = self.move_joints()
            await states.publish(
                joint_states.build_message(
                    self.positions, velocities, instance_clock.now()
                )
            )


async def setup(_params: Parameters, node_runner: NodeRunner) -> list[asyncio.Task]:
    instance_clock = await clock.init(node_runner)
    arm = Arm()
    return [
        asyncio.create_task(arm.follow_commands(node_runner)),
        asyncio.create_task(arm.control(node_runner, instance_clock)),
    ]


def main():
    NodeBuilder().run(setup)


if __name__ == "__main__":
    main()
