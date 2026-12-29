"""A simulator that hosts the limbs of several robots at named endpoints.

A robot has its limbs while its `attach` goal runs. Each limb publishes its
state while something is linked to it and rests otherwise, and it logs both
changes and every call that reaches it, which the test of two machines reads.
"""

import asyncio
import itertools
import traceback

from peppygen import NodeBuilder, NodeRunner
from peppygen.emitted_topics.limbs import limb_state
from peppygen.exposed_actions.limbs import move_to
from peppygen.exposed_actions.robots import attach
from peppygen.exposed_services.limbs import nudge
from peppygen.parameters import Parameters
from peppylib import DeviceEndpoint, EndpointWithdrawn

LOG = "[hosting-simulator]"
PERIOD_S = 0.05


class Tasks:
    """The running tasks of the node, which stops when one of them raises."""

    def __init__(self, node_runner: NodeRunner) -> None:
        self._node_runner = node_runner
        self._running: set[asyncio.Task] = set()

    def start(self, coroutine) -> None:
        task = asyncio.create_task(coroutine)
        self._running.add(task)
        task.add_done_callback(self._finished)

    def _finished(self, task: asyncio.Task) -> None:
        self._running.discard(task)
        error = None if task.cancelled() else task.exception()
        if error is not None:
            print(f"{LOG} failed:\n{''.join(traceback.format_exception(error))}", flush=True)
            self._node_runner.cancellation_token().cancel()


async def publish_states(node_runner: NodeRunner, limb: DeviceEndpoint, life: int) -> None:
    states = await limb_state.declare_publisher(node_runner, limb)
    links = limb.watch_links()
    while True:
        while not links.is_linked():
            await links.changed()
        print(f"{LOG} {limb.name} works in life {life}", flush=True)
        while links.is_linked():
            try:
                await states.publish(limb_state.build_message(str(limb.name), life))
            except EndpointWithdrawn:
                return
            await asyncio.sleep(PERIOD_S)
        print(f"{LOG} {limb.name} rests", flush=True)


async def answer_nudges(node_runner: NodeRunner, limb: DeviceEndpoint) -> None:
    def handler(request):
        print(f"{LOG} {limb.name} nudged by {request.instance_id}", flush=True)
        return nudge.Response(limb=str(limb.name))

    await nudge.handle_requests(node_runner, limb, handler)


async def run_moves(node_runner: NodeRunner, limb: DeviceEndpoint) -> None:
    moves = await move_to.ActionHandle.expose(node_runner, limb)
    while (goal := await moves.handle_goal_next_request(lambda _: move_to.GoalDecision.accept())):
        for step in range(1, goal.request().data.steps + 1):
            await goal.publish_feedback(step)
        await goal.complete(str(limb.name))


async def host(node_runner: NodeRunner, robot, life: int, tasks: Tasks) -> None:
    """Hosts one robot until its goal is cancelled."""
    request = robot.request().data
    limbs = node_runner.open_endpoints(request.robot, {"limbs": request.limbs})
    for limb in limbs.endpoints():
        tasks.start(publish_states(node_runner, limb, life))
        tasks.start(answer_nudges(node_runner, limb))
        tasks.start(run_moves(node_runner, limb))
    await limbs.offer()
    await robot.publish_feedback(True)
    await robot.cancel_signal()
    await limbs.withdraw()
    await robot.complete_cancelled("the robot left")
    print(f"{LOG} {request.robot} left", flush=True)


async def host_robots(node_runner: NodeRunner, tasks: Tasks) -> None:
    robots = await attach.ActionHandle.expose(node_runner)
    for life in itertools.count(1):
        robot = await robots.handle_goal_next_request(lambda _: attach.GoalDecision.accept())
        if robot is None:
            return
        tasks.start(host(node_runner, robot, life, tasks))


async def setup(_params: Parameters, node_runner: NodeRunner) -> list[asyncio.Task]:
    return [asyncio.create_task(host_robots(node_runner, Tasks(node_runner)))]


def main():
    NodeBuilder().run(setup)


if __name__ == "__main__":
    main()
