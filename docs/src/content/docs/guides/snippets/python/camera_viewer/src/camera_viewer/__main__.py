import asyncio

from peppygen import NodeBuilder, NodeRunner
from peppygen.consumed_services.cameras import set_exposure
from peppygen.consumed_topics.cameras import frames
from peppygen.parameters import Parameters
from peppylib import ProducerRef

TIMEOUT = 5.0

# `camera_viewer` links any number of cameras at one slot. A link names an
# endpoint, so two cameras of one instance are two producers.


async def view(node_runner: NodeRunner) -> None:
    cameras = frames.bound_producers(node_runner)
    request = set_exposure.Request(seconds=0.02)
    # The call goes to this camera alone.
    await set_exposure.poll(node_runner, cameras[0], request, TIMEOUT)

    exposures: dict[ProducerRef, float] = {}
    async for camera, frame in await frames.subscribe(node_runner):
        if exposures.get(camera) != frame.exposure:
            exposures[camera] = frame.exposure
            print(f"{camera.link_target()} exposes {frame.exposure} s")


async def setup(_params: Parameters, node_runner: NodeRunner) -> list[asyncio.Task]:
    return [asyncio.create_task(view(node_runner))]


def main():
    NodeBuilder().run(setup)


if __name__ == "__main__":
    main()
