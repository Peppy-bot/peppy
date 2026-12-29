"""Reads the executor of a `deliberation` contract without writing to it.

A reader needs no write access, so however this node behaves it cannot perturb
what it is recording. It reads across a machine boundary in the split-compute
launcher, and nothing in this file reflects that.

It writes no dataset. The samples it counts are the evidence that the chain is
live end to end.
"""

import asyncio

from peppygen import NodeBuilder, NodeRunner
from peppygen.consumed_topics.execution import situation
from peppygen.parameters import Parameters


async def record(params: Parameters, node_runner: NodeRunner) -> None:
    """Records every situation the executor publishes."""
    captured = 0
    escalated = 0
    async for executor, message in await situation.subscribe(node_runner):
        captured += 1
        if message.escalated:
            escalated += 1

        if captured == 1:
            print(
                f"[episode_recorder] recording execution on "
                f"{executor.core_node}/{executor.instance_id}",
                flush=True,
            )
        elif captured % params.report_every == 0:
            # `active_subgoal_id` is the field that proves the whole chain: it
            # originated on the planner, was adopted by the executor, and is
            # read here by a third node.
            print(
                f"[episode_recorder] captured {captured} samples "
                f"({escalated} escalated), servoing on subgoal "
                f"{message.active_subgoal_id or 'none'}, last positions="
                f"{[round(p, 3) for p in message.joint_positions]}",
                flush=True,
            )


async def setup(params: Parameters, node_runner: NodeRunner) -> list[asyncio.Task]:
    async def announce_shutdown():
        print("[episode_recorder] Shutdown signal received", flush=True)

    node_runner.on_shutdown(announce_shutdown)

    return [asyncio.create_task(record(params, node_runner))]


def main():
    NodeBuilder().run(setup)


if __name__ == "__main__":
    main()
