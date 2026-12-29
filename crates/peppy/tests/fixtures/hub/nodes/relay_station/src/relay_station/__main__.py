"""A relay station that answers at two slots of one contract.

It calls each station that its slot `next` holds once, and logs who answered.
"""

import asyncio

from peppygen import NodeBuilder, NodeRunner
from peppygen.consumed_services.next import answer as next_answer
from peppygen.exposed_services.left import answer as left_answer
from peppygen.exposed_services.right import answer as right_answer
from peppygen.parameters import Parameters

LOG = "[relay-station]"
TIMEOUT_S = 15.0
CHECK_PERIOD_S = 0.25


async def answer_at(node_runner: NodeRunner, slot, by: str) -> None:
    await slot.handle_requests(node_runner, lambda _request: slot.Response(by=by))


async def call_the_next(node_runner: NodeRunner) -> None:
    called = set()
    while True:
        for station in next_answer.bound_producers(node_runner):
            if station in called:
                continue
            called.add(station)
            answered = await next_answer.poll(node_runner, station, TIMEOUT_S)
            print(f"{LOG} {answered.data.by} answers", flush=True)
        await asyncio.sleep(CHECK_PERIOD_S)


async def setup(_params: Parameters, node_runner: NodeRunner) -> list[asyncio.Task]:
    me = node_runner.bound_instance_id()
    return [
        asyncio.create_task(answer_at(node_runner, left_answer, f"{me}/left")),
        asyncio.create_task(answer_at(node_runner, right_answer, f"{me}/right")),
        asyncio.create_task(call_the_next(node_runner)),
    ]


def main():
    NodeBuilder().run(setup)


if __name__ == "__main__":
    main()
