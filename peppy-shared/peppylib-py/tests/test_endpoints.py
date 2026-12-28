"""A node that offers several endpoints of one contract, over a real router: the
Python twin of ``peppylib-rs/tests/endpoints.rs``."""

import asyncio
import contextlib

import pytest

from peppylib import (
    ActionMessenger,
    EndpointRef,
    EndpointWithdrawn,
    NodeRunner,
    ProducerRef,
    QoSProfile,
    SenderTarget,
    ServiceMessenger,
    StandaloneConfig,
    TopicBuffer,
    TopicMessenger,
    TopicRetention,
    WriteAccess,
)
from peppylib import testing as peppy_testing
from peppylib.testing import (
    STANDALONE_CORE_NODE,
    EphemeralRouter,
    HarnessCore,
    PublisherReadiness,
    mock_address,
    node_endpoint,
)

SIMULATION = "simulation_inst"
ARM_LINK = SenderTarget.contract("arm_link", "v1")
# A joining reader gets the last position of an arm at once.
LATEST = TopicRetention.latest(1)
PATIENCE = 10.0

SIMULATOR = """{
    peppy_schema: "node/v1",
    manifest: {
        name: "simulation", tag: "v1", description: ["A simulator."],
        implements: [
            { name: "arm_link", tag: "v1", link_id: "left" },
            { name: "arm_link", tag: "v1", link_id: "arms", cardinality: "CARDINALITY" },
        ],
    },
    interfaces: {
        topics: {
            emits: [
                { link_id: "left", name: "positions" },
                { link_id: "arms", name: "positions" },
            ],
            consumes: [
                { link_id: "left", name: "setpoints" },
                { link_id: "arms", name: "setpoints" },
            ],
        },
        services: { exposes: [
            { link_id: "left", name: "status" },
            { link_id: "arms", name: "status" },
        ] },
        actions: { exposes: [
            { link_id: "left", name: "home" },
            { link_id: "arms", name: "home" },
        ] },
    },
    execution: { language: "python", run_cmd: ["simulation"] },
}"""

READER = """{
    peppy_schema: "node/v1",
    manifest: {
        name: "reader", tag: "v1", description: ["A reader of arms."],
        depends_on: { contracts: [
            { name: "arm_link", tag: "v1", link_id: "arms", cardinality: "zero_or_more" },
        ] },
    },
    interfaces: { topics: { consumes: [{ link_id: "arms", name: "positions" }] } },
    execution: { language: "python", run_cmd: ["reader"] },
}"""


async def _soon(awaitable):
    return await asyncio.wait_for(awaitable, PATIENCE)


def _arm(name: str) -> ProducerRef:
    """The address of the endpoint ``name`` of the simulator."""
    return ProducerRef(STANDALONE_CORE_NODE, SIMULATION, name)


class _Arm:
    """What the simulator serves at one endpoint. Its service answers with the
    name of the endpoint."""

    @classmethod
    async def serve(cls, node: NodeRunner, endpoint) -> "_Arm":
        arm = cls()
        arm.name = str(endpoint.name).encode()
        arm.endpoint = endpoint
        arm.positions = await node.declare_endpoint_publisher(
            endpoint, "positions", QoSProfile.Reliable, LATEST
        )
        arm.setpoints = await node.subscribe_commands(
            endpoint, "setpoints", QoSProfile.Reliable
        )
        arm.home = await node.expose_at_endpoint(endpoint, "home", True)
        status = await node.listen_at_endpoint(endpoint, "status")
        arm.serving = asyncio.ensure_future(status.handle_requests(lambda _: arm.name))
        return arm

    async def next_goal(self):
        """The next goal, accepted with the name of the endpoint."""
        pending = await _soon(self.home.recv_next_goal())
        return await pending.accept(self.name)


class _Simulator:
    def __init__(self, core: HarnessCore, session) -> None:
        self.core = core
        self.session = session
        self._arms: list[_Arm] = []

    async def attach(self, copy: str | None):
        """Opens the arm ``grip`` of ``copy`` and serves it."""
        group = self.core.node_runner.open_endpoints(copy, {"arms": ["grip"]})
        arm = await self.serve(group.endpoint("arms", "grip"))
        await group.offer()
        return group, arm

    async def serve(self, endpoint) -> _Arm:
        arm = await _Arm.serve(self.core.node_runner, endpoint)
        self._arms.append(arm)
        return arm

    async def stop(self) -> None:
        serving = [arm.serving for arm in self._arms]
        for task in serving:
            task.cancel()
        await asyncio.gather(*serving, return_exceptions=True)

    async def status(self, of: ProducerRef) -> bytes:
        answer = await ServiceMessenger.poll(
            self.session, "cn-caller", "caller", ARM_LINK, "status", of, b"", PATIENCE
        )
        return answer.payload

    def send_goal(self, to: ProducerRef):
        return ActionMessenger.send_goal(
            self.session,
            "cn-caller",
            "caller",
            ARM_LINK,
            "home",
            to,
            b"",
            goal_timeout_secs=PATIENCE,
        )


def _write(tmp_path, name: str, text: str):
    path = tmp_path / name
    path.write_text(text)
    return path


@contextlib.asynccontextmanager
async def _simulator(tmp_path, cardinality="zero_or_more"):
    async def setup(params, node_runner):
        pass

    async with await EphemeralRouter.start() as router:
        manifest = SIMULATOR.replace("CARDINALITY", cardinality)
        core = await HarnessCore.start(
            _write(tmp_path, "simulation.json5", manifest),
            StandaloneConfig()
            .with_messaging(router.host, router.port)
            .with_instance_id(SIMULATION),
            [],
            setup,
        )
        simulator = _Simulator(core, await router.connect())
        yield router, simulator
        await simulator.stop()


@contextlib.asynccontextmanager
async def _positions(router, tmp_path, *arms: ProducerRef):
    """What a node whose slot ``arms`` is bound to ``arms`` reads."""
    config = (
        StandaloneConfig()
        .with_messaging(router.host, router.port)
        .with_instance_id("reader_inst")
    )
    for arm in arms:
        config = config.with_bound_producer("arms", arm.core_node, arm.link_target())
    reader = await NodeRunner.new_in_harness(
        str(_write(tmp_path, "reader.json5", READER)), config
    )
    yield await reader.subscribe_bound_set(
        "arms", ARM_LINK, "positions", QoSProfile.Reliable, LATEST
    )
    reader.cancellation_token().cancel()


async def _next(positions):
    producer, message = await _soon(positions.on_next_message())
    return producer, message.payload


def test_an_address_names_an_endpoint_and_is_a_key():
    wrist = ProducerRef("cn", "sim", "cameras/alpha.wrist")
    assert wrist.endpoint == EndpointRef("cameras/alpha.wrist")
    endpoint = wrist.endpoint
    assert (endpoint.slot, endpoint.copy, endpoint.part) == (
        "cameras",
        "alpha",
        "wrist",
    )
    assert str(endpoint) == "cameras/alpha.wrist"
    assert endpoint.to_wire_segment() == "cameras.alpha.wrist"
    assert wrist.link_target() == "sim/cameras/alpha.wrist"
    assert ProducerRef("cn", "sim").link_target() == "sim"
    assert repr(endpoint) == 'EndpointRef("cameras/alpha.wrist")'
    assert repr(wrist) == 'ProducerRef("cn", "sim", "cameras/alpha.wrist")'

    scalar = EndpointRef("leader_left_arm")
    assert (scalar.slot, scalar.copy, scalar.part) == ("leader_left_arm", None, None)
    alone = EndpointRef("cameras/wrist")
    assert (alone.copy, alone.part) == (None, "wrist")

    streams = {
        wrist: "wrist",
        ProducerRef("cn", "sim", "cameras/alpha.chest"): "chest",
        ProducerRef("cn", "sim"): "the instance",
    }
    assert len(streams) == 3
    assert streams[ProducerRef("cn", "sim", endpoint)] == "wrist"
    assert ProducerRef("cn", "sim").endpoint is None

    for text in ("", "cameras/", "cameras/alpha.wrist.left", "a/b/c"):
        with pytest.raises(ValueError, match="names no endpoint"):
            EndpointRef(text)
        with pytest.raises(ValueError, match="names no endpoint"):
            ProducerRef("cn", "sim", text)


@pytest.mark.asyncio
async def test_a_consumer_tells_two_endpoints_of_one_instance_apart(tmp_path):
    async with _simulator(tmp_path) as (router, simulator):
        _alpha_group, alpha = await simulator.attach("alpha")
        _alone_group, alone = await simulator.attach(None)
        of_alpha, of_alone = _arm("arms/alpha.grip"), _arm("arms/grip")
        await alpha.positions.publish(b"alpha at 1")
        await alone.positions.publish(b"alone at 1")

        async with _positions(router, tmp_path, of_alpha, of_alone) as positions:
            first = dict([await _next(positions), await _next(positions)])
            assert first == {of_alpha: b"alpha at 1", of_alone: b"alone at 1"}
            await alone.positions.publish(b"alone at 2")
            assert await _next(positions) == (of_alone, b"alone at 2")
            await alpha.positions.publish(b"alpha at 2")
            assert await _next(positions) == (of_alpha, b"alpha at 2")


@pytest.mark.asyncio
async def test_a_call_reaches_the_endpoint_that_it_names_alone(tmp_path):
    async with _simulator(tmp_path) as (_, simulator):
        node = simulator.core.node_runner
        left = await simulator.serve(node.device_endpoint("left"))
        _alpha_group, alpha = await simulator.attach("alpha")
        _beta_group, beta = await simulator.attach("beta")

        for name, serves in {
            "left": left,
            "arms/alpha.grip": alpha,
            "arms/beta.grip": beta,
        }.items():
            address = _arm(name)
            assert await simulator.status(address) == name.encode()
            sent, goal = await asyncio.gather(
                simulator.send_goal(address), serves.next_goal()
            )
            assert sent.accepted and sent.goal_reply_body == name.encode()
            await goal.publish_feedback(name.encode())
            feedback = await _soon(sent.on_next_feedback())
            assert feedback.payload == name.encode()
            await goal.complete(b"")


@pytest.mark.asyncio
async def test_a_command_reaches_the_endpoint_of_its_writer_alone(tmp_path):
    async with _simulator(tmp_path) as (_, simulator):
        _alpha_group, alpha = await simulator.attach("alpha")
        _beta_group, beta = await simulator.attach("beta")
        for robot, takes in {"alpha": alpha, "beta": beta}.items():
            device = simulator.core.device(simulator.session, f"arms/{robot}.grip")
            writer = await _soon(
                device.writer_as(f"driver_of_{robot}", WriteAccess.WhileLinked)
            )
            publisher = await writer.publisher("setpoints", QoSProfile.Reliable)
            await publisher.publish(robot.encode())
            turn, command = await _soon(takes.setpoints.on_next_message())
            assert (turn.writer, command.payload) == (writer.identity(), robot.encode())


@pytest.mark.asyncio
async def test_a_withdrawn_endpoint_serves_nothing_and_leaves_the_others_alone(
    tmp_path,
):
    async with _simulator(tmp_path) as (router, simulator):
        alpha_group, alpha = await simulator.attach("alpha")
        _beta_group, beta = await simulator.attach("beta")
        of_alpha, of_beta = _arm("arms/alpha.grip"), _arm("arms/beta.grip")
        await alpha.positions.publish(b"the last one before")
        await beta.positions.publish(b"beta at 1")
        _sent, goal = await asyncio.gather(
            simulator.send_goal(of_alpha), alpha.next_goal()
        )
        with pytest.raises(ValueError, match="open already"):
            simulator.core.node_runner.open_endpoints("alpha", {})

        await _soon(alpha_group.withdraw())
        with pytest.raises(EndpointWithdrawn, match="arms/alpha.grip"):
            await alpha.positions.publish(b"too late")
        assert await _soon(alpha.serving) is None
        assert await _soon(alpha.setpoints.on_next_message()) is None
        await _soon(goal.cancel_signal())
        assert goal.cancel_cause == "endpoint_withdrawn"
        assert goal.cancel_reason == "its endpoint is withdrawn"
        assert await _soon(alpha.home.recv_next_goal()) is None

        _group, again = await simulator.attach("alpha")
        async with _positions(router, tmp_path, of_alpha, of_beta) as positions:
            assert await _next(positions) == (of_beta, b"beta at 1")
            await again.positions.publish(b"the first one after")
            assert await _next(positions) == (of_alpha, b"the first one after")
        assert await simulator.status(of_alpha) == b"arms/alpha.grip"


@pytest.mark.asyncio
async def test_an_endpoint_works_from_its_first_reader_to_its_last(tmp_path):
    async with _simulator(tmp_path) as (_, simulator):
        waiting = await simulator.core.reader_as("early", "arms/alpha.grip")
        alpha_group, alpha = await simulator.attach("alpha")
        _beta_group, beta = await simulator.attach("beta")
        links = alpha.endpoint.watch_links()
        if not links.is_linked():
            assert await _soon(links.changed())
        assert not beta.endpoint.is_linked()

        second = await simulator.core.reader_as("second", "arms/alpha.grip")
        waiting.stop()
        second.stop()
        assert not await _soon(links.changed())
        third = await simulator.core.reader_as("third", "arms/alpha.grip")
        assert await _soon(links.changed())
        await _soon(alpha_group.withdraw())
        assert not alpha.endpoint.is_linked()
        third.stop()


def test_a_test_names_a_mock_and_the_node_by_the_target_of_a_link():
    default = EndpointRef("mock_slot")
    named = EndpointRef("cameras/alpha.wrist")
    assert mock_address("sim", "mock_slot") == ("sim", default)
    assert mock_address("sim/cameras", "mock_slot") == ("sim", EndpointRef("cameras"))
    assert mock_address("sim/cameras/alpha.wrist", "mock_slot") == ("sim", named)
    with pytest.raises(ValueError):
        mock_address("sim/", "mock_slot")
    assert node_endpoint("sim", "cameras/alpha.wrist") == ProducerRef(
        STANDALONE_CORE_NODE, "sim", named
    )


@pytest.mark.asyncio
async def test_a_test_waits_for_the_subscription_that_it_opens(tmp_path, monkeypatch):
    async with _simulator(tmp_path) as (_, simulator):
        grip = _arm("arms/alpha.grip")
        subscription = await TopicMessenger.subscribe(
            simulator.session,
            "cn-caller",
            "caller",
            ARM_LINK,
            "positions",
            grip,
            QoSProfile.Reliable,
            retention=TopicRetention.live_only(),
            buffer=TopicBuffer.KeepLatest,
        )
        segment = grip.endpoint.to_wire_segment()
        await simulator.core.wait_publisher_ready(
            PublisherReadiness(target=ARM_LINK, topic="positions", link_id=segment)
        )
        _, arm = await simulator.attach("alpha")
        await arm.positions.publish(b"the first one")
        message = await _soon(subscription.on_next_message())
        assert message.payload == b"the first one"

        monkeypatch.setattr(peppy_testing, "READINESS_TIMEOUT", 0.2)
        with pytest.raises(RuntimeError, match="topic `torques`"):
            await simulator.core.wait_publisher_ready(
                PublisherReadiness(target=ARM_LINK, topic="torques", link_id=segment)
            )


@pytest.mark.asyncio
async def test_the_endpoints_of_a_node_are_the_ones_that_its_manifest_declares(
    tmp_path,
):
    async with _simulator(tmp_path) as (_, simulator):
        node = simulator.core.node_runner
        with pytest.raises(ValueError, match="open_endpoints"):
            node.device_endpoint("arms")
        with pytest.raises(ValueError, match="`left`"):
            node.open_endpoints("alpha", {"left": ["grip"]})
        group, _ = await simulator.attach("alpha")
        assert group.copy == "alpha"
        (grip,) = group.endpoints()
        assert grip.name == EndpointRef("arms/alpha.grip")
        assert grip.at_slot("arms").name == grip.name
        with pytest.raises(ValueError, match="left"):
            grip.at_slot("left")
        with pytest.raises(ValueError, match="`tool`"):
            group.endpoint("arms", "tool")


@pytest.mark.asyncio
async def test_a_slot_with_one_endpoint_at_least_is_checked_at_the_end_of_setup(
    tmp_path,
):
    async with _simulator(tmp_path, "one_or_more") as (_, simulator):
        with pytest.raises(ValueError, match="`arms` offers one endpoint at least"):
            await simulator.core.shutdown()
