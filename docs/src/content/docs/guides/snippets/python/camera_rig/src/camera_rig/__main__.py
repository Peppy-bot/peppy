import asyncio

from peppygen import NodeBuilder, NodeRunner
from peppygen.emitted_topics.cameras import frames
from peppygen.exposed_services.cameras import set_exposure
from peppygen.parameters import Parameters
from peppylib import DeviceEndpoint, EndpointWithdrawn

PERIOD = 0.05
DEFAULT_EXPOSURE = 0.01


class Camera:
    """One camera of the rig. The endpoint says which one, for the topic and
    for the service."""

    def __init__(self, node_runner: NodeRunner, endpoint: DeviceEndpoint) -> None:
        self.node_runner = node_runner
        self.endpoint = endpoint
        self.exposure = DEFAULT_EXPOSURE

    async def render(self) -> None:
        """Renders the camera while a consumer is linked to it. The camera does
        no work while none is."""
        publisher = await frames.declare_publisher(self.node_runner, self.endpoint)
        links = self.endpoint.watch_links()
        while True:
            while not links.is_linked():
                await links.changed()
            try:
                await publisher.publish(frames.build_message(self.exposure, bytes(64)))
            except EndpointWithdrawn as e:
                print(f"{self.endpoint.name} renders no more: {e}")
                return
            await asyncio.sleep(PERIOD)

    async def answer(self) -> None:
        def set_it(request: set_exposure.Request) -> None:
            self.exposure = request.data.seconds

        await set_exposure.handle_requests(self.node_runner, self.endpoint, set_it)


async def setup(_params: Parameters, node_runner: NodeRunner) -> list[asyncio.Task]:
    # A driver asks its hardware for these names.
    found = ["left", "right"]
    rig = node_runner.open_endpoints(None, {"cameras": found})
    cameras = [Camera(node_runner, endpoint) for endpoint in rig.endpoints()]
    tasks = [asyncio.create_task(camera.render()) for camera in cameras]
    tasks += [asyncio.create_task(camera.answer()) for camera in cameras]
    # The consumers reach the cameras from here on.
    await rig.offer()

    async def withdraw() -> None:
        await rig.withdraw()

    node_runner.on_shutdown(withdraw)
    return tasks


def main():
    NodeBuilder().run(setup)


if __name__ == "__main__":
    main()
