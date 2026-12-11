"""A node of a robot that follows the fleet of the stack and reads each halt.

It follows `changes` of its daemon target `fleet`, which it holds with no
scope, and logs each feedback: the change, its revision, and whether the
listing after it says that the stack is halted. When its feed is lost, it
logs the loss and follows again; a follow that the daemon of its binding
does not answer is logged, and sent again after a pause. Each line it logs
is read by the multi-daemon test.
"""

import asyncio

from peppygen import NodeBuilder, NodeRunner
from peppygen.consumed_actions.fleet import changes
from peppygen.parameters import Parameters

LOG = "[halt-watcher]"
REQUEST_TIMEOUT_S = 5.0
# The pause before a follow that the daemon did not answer is sent again.
RETRY_S = 1.0


async def start_follow(node_runner: NodeRunner) -> changes.ActionHandle:
    """Sends a `changes` goal to the daemon of the binding, which accepts it."""
    goal = await changes.ActionHandle.fire_goal(
        node_runner, changes.bound_producer(node_runner), REQUEST_TIMEOUT_S
    )
    if not goal.accepted:
        raise RuntimeError(f"the changes goal was refused: {goal.refusal}")
    return goal


async def follow_the_fleet(node_runner: NodeRunner) -> None:
    while True:
        try:
            goal = await start_follow(node_runner)
        except Exception as unanswered:
            print(f"{LOG} no follow: {unanswered!r}", flush=True)
            await asyncio.sleep(RETRY_S)
            continue
        try:
            while True:
                feedback = await goal.on_next_feedback_message()
                halted = "true" if feedback.listing.halted else "false"
                print(
                    f"{LOG} {feedback.change} revision={feedback.revision} halted={halted}",
                    flush=True,
                )
        except Exception as lost:
            print(f"{LOG} feed lost: {lost!r}", flush=True)


async def setup(params: Parameters, node_runner: NodeRunner) -> list[asyncio.Task]:
    print(f"{LOG} up as {node_runner.bound_instance_id()}", flush=True)
    return [asyncio.create_task(follow_the_fleet(node_runner))]


def main():
    NodeBuilder().run(setup)


if __name__ == "__main__":
    main()
