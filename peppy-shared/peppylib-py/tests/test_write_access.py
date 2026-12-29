"""A contract whose consumers command its implementer, over a real router: the
Python twin of ``peppylib-rs/tests/write_access.rs``."""

import asyncio
import contextlib
import gc
import threading

import pytest

from peppylib import (
    NoWriteAccess,
    NodeRunner,
    ProducerRef,
    QoSProfile,
    SenderTarget,
    StandaloneConfig,
    WriteAccess,
    WriteAccessHeld,
    WriteAccessRefused,
)
from peppylib.testing import (
    STANDALONE_CORE_NODE,
    EphemeralRouter,
    HarnessCore,
    HarnessDevice,
    MockTurns,
    PublisherReadiness,
)

TOPIC = "drive_setpoints"
MOCK_CORE = "mock-core"
PATIENCE = 10.0

DEVICE = """{
    peppy_schema: "node/v1",
    manifest: {
        name: "backbone", tag: "v1", description: ["A base."],
        implements: [{ name: "drive_link", tag: "v1", link_id: "drive_link" }],
    },
    interfaces: { topics: { consumes: [{ link_id: "drive_link", name: "drive_setpoints" }] } },
    execution: { language: "python", run_cmd: ["backbone"] },
}"""


def _consumer(section: str, write_access: str = "") -> str:
    return f"""{{
        peppy_schema: "node/v1",
        manifest: {{
            name: "consumer", tag: "v1", description: ["A consumer."],
            depends_on: {{ contracts: [{{
                name: "drive_link", tag: "v1", link_id: "base", cardinality: "zero_or_more"
                {write_access}
            }}] }},
        }},
        interfaces: {{ topics: {{ {section}: [{{ link_id: "base", name: "drive_setpoints" }}] }} }},
        execution: {{ language: "python", run_cmd: ["consumer"] }},
    }}"""


def _manifest(tmp_path, text):
    path = tmp_path / "peppy.json5"
    path.write_text(text)
    return path


async def _soon(awaitable):
    return await asyncio.wait_for(awaitable, PATIENCE)


@contextlib.asynccontextmanager
async def _backbone(tmp_path, setup):
    """A node that implements ``drive_link``, as the device of a harness."""
    async with await EphemeralRouter.start() as router:
        session = await router.connect()
        core = await HarnessCore.start(
            _manifest(tmp_path, DEVICE),
            StandaloneConfig()
            .with_messaging(router.host, router.port)
            .with_instance_id("backbone_inst"),
            [],
            setup,
        )
        yield core, core.device(session, "drive_link")


@contextlib.asynccontextmanager
async def _writing_to_a_mock(tmp_path, manifest, access=None):
    """A node whose slot ``base`` is bound to a mocked base."""
    async with await EphemeralRouter.start() as router:
        session = await router.connect()
        base = ProducerRef(MOCK_CORE, "base_1", "drive_link")
        mock = await HarnessDevice.mock(session, base, "drive_link", "v1")
        commands = await mock.commands(TOPIC, QoSProfile.Reliable)
        node = ProducerRef(STANDALONE_CORE_NODE, "navigator")
        readiness = []
        if access is not None:
            await mock.link(node, "base", access)
            readiness.append(
                PublisherReadiness(
                    target=SenderTarget.contract("drive_link", "v1"),
                    topic=TOPIC,
                    device=mock.device,
                )
            )

        async def setup(params, node_runner):
            pass

        core = await HarnessCore.start(
            _manifest(tmp_path, manifest),
            StandaloneConfig()
            .with_messaging(router.host, router.port)
            .with_instance_id(node.instance_id)
            .with_bound_producer("base", MOCK_CORE, "base_1/drive_link"),
            readiness,
            setup,
        )
        yield core.node_runner, mock, commands


async def _take_commands(node_runner: NodeRunner, taken: list) -> None:
    endpoint = node_runner.device_endpoint("drive_link")
    taken.append(
        await node_runner.subscribe_commands(endpoint, TOPIC, QoSProfile.Reliable)
    )


@pytest.mark.asyncio
async def test_a_device_takes_the_commands_of_one_writer_at_a_time(tmp_path):
    subscriptions = []

    async def setup(params, node_runner):
        await _take_commands(node_runner, subscriptions)

    async with _backbone(tmp_path, setup) as (core, device):
        endpoint = core.node_runner.device_endpoint("drive_link")
        assert endpoint.writer() is None
        writers = endpoint.watch_writer()
        headset = await _soon(device.writer_as("headset", WriteAccess.OnDemand))
        console = await _soon(device.writer_as("console", WriteAccess.OnDemand))
        from_headset = await headset.publisher(TOPIC, QoSProfile.Reliable)
        from_console = await console.publisher(TOPIC, QoSProfile.Reliable)
        (commands,) = subscriptions

        grant = await headset.acquire()
        assert endpoint.writer() == headset.identity()
        assert await _soon(writers.changed()) == headset.identity()
        await from_headset.publish_in_turn(grant.turn, b"forward")
        turn, message = await _soon(commands.on_next_message())
        assert (turn.id, turn.writer) == (grant.turn, headset.identity())
        assert message.payload == b"forward"
        assert turn.is_active()

        with pytest.raises(WriteAccessHeld, match="headset") as held:
            await console.acquire()
        assert held.value.holder == headset.identity()

        # The end of the turn waits for the command that is applied now.
        with turn.try_apply():
            release = asyncio.ensure_future(grant.release())
            await _soon(writers.changed())
            assert not turn.is_active()
            assert not release.done()
        await _soon(release)
        assert turn.try_apply() is None

        async with await console.acquire() as next_grant:
            assert next_grant.turn > grant.turn
            await from_headset.publish_in_turn(grant.turn, b"late")
            await from_console.publish_in_turn(next_grant.turn, b"back")
            turn, message = await _soon(commands.on_next_message())
            assert turn.writer.instance == ProducerRef(MOCK_CORE, "console")
            assert message.payload == b"back"
        assert endpoint.writer() is None
        await core.shutdown()


@pytest.mark.asyncio
async def test_a_permit_is_good_for_one_block(tmp_path):
    subscriptions = []

    async def setup(params, node_runner):
        await _take_commands(node_runner, subscriptions)

    async with _backbone(tmp_path, setup) as (core, device):
        headset = await _soon(device.writer_as("headset", WriteAccess.OnDemand))
        commands = await headset.publisher(TOPIC, QoSProfile.Reliable)
        grant = await headset.acquire()
        await commands.publish_in_turn(grant.turn, b"forward")
        turn, _ = await _soon(subscriptions[0].on_next_message())
        permit = turn.try_apply()
        with permit:
            pass
        with pytest.raises(RuntimeError, match="good for one block"), permit:
            pass
        await _soon(grant.release())
        await core.shutdown()


@pytest.mark.asyncio
async def test_a_mocked_turn_ends_as_a_turn_of_a_daemon_does():
    turns = MockTurns()
    first = await turns.start("first")
    assert first.is_active()
    assert first.writer.instance.instance_id == "first"

    with first.try_apply():
        handover = asyncio.ensure_future(turns.start("second"))
        await asyncio.sleep(0)
        assert not handover.done()
    second = await _soon(handover)
    assert not first.is_active()
    assert first.try_apply() is None
    assert second.id > first.id

    await turns.end()
    assert not second.is_active()


@pytest.mark.asyncio
async def test_a_device_refuses_a_writer_with_its_own_reason(tmp_path):
    asked = []

    def admit(writer, access):
        asked.append((writer.instance.instance_id, access))
        if writer.instance.instance_id == "stranger":
            return "not a commander of this lab"
        if writer.instance.instance_id == "breaker":
            raise ValueError("no such commander")
        return None

    async def setup(params, node_runner):
        node_runner.device_endpoint("drive_link").admit_writers(admit)

    async with _backbone(tmp_path, setup) as (core, device):
        with pytest.raises(WriteAccessRefused, match="not a commander of this lab"):
            await _soon(device.writer_as("stranger", WriteAccess.OnDemand))
        with pytest.raises(WriteAccessRefused, match="no such commander"):
            await _soon(device.writer_as("breaker", WriteAccess.OnDemand))
        navigator = await _soon(device.writer_as("navigator", WriteAccess.WhileLinked))
        assert device.writer() == navigator.identity()
        assert asked == [
            ("stranger", WriteAccess.OnDemand),
            ("breaker", WriteAccess.OnDemand),
            ("navigator", WriteAccess.WhileLinked),
        ]
        await navigator.stop()
        assert device.writer() is None
        with pytest.raises(RuntimeError, match="ended"):
            await navigator.acquire()
        await core.shutdown()


@pytest.mark.asyncio
async def test_a_device_whose_setup_fails_takes_no_writer(tmp_path):
    async def setup(params, node_runner):
        raise RuntimeError("setup boom")

    async with _backbone(tmp_path, setup) as (core, device):
        with pytest.raises(RuntimeError, match="did not return"):
            await _soon(device.writer_as("headset", WriteAccess.OnDemand))
        with pytest.raises(RuntimeError, match="setup boom"):
            await core.shutdown()


@pytest.mark.asyncio
async def test_an_on_demand_node_writes_under_its_grant_until_it_ends(tmp_path):
    manifest = _consumer("emits", ', write_access: "on_demand"')
    async with _writing_to_a_mock(tmp_path, manifest, WriteAccess.OnDemand) as (
        node_runner,
        mock,
        commands,
    ):
        publisher = node_runner.declare_granted_publisher(
            "base", TOPIC, QoSProfile.Reliable
        )
        with pytest.raises(ValueError, match="stranger"):
            await node_runner.endpoint_writer(
                "base", ProducerRef("other", "stranger", "drive_link")
            )
        writer = await node_runner.endpoint_writer("base", mock.device)

        grant = await writer.acquire()
        assert (grant.device, grant.link_id) == (mock.device, "base")
        assert mock.turn() == grant.turn
        await publisher.publish(grant, b"forward")
        turn, message = await _soon(commands.on_next_message())
        assert (turn, message.payload) == (grant.turn, b"forward")

        await mock.free()
        await _soon(grant.ended())
        assert not grant.is_active()
        with pytest.raises(NoWriteAccess):
            await publisher.publish(grant, b"after the end")

        grant = await writer.acquire()
        await grant.release()
        with pytest.raises(NoWriteAccess):
            await publisher.publish(grant, b"after the release")
        assert mock.writer() is None


@pytest.mark.asyncio
async def test_a_grant_that_nobody_holds_any_more_is_released(tmp_path):
    manifest = _consumer("emits", ', write_access: "on_demand"')
    async with _writing_to_a_mock(tmp_path, manifest, WriteAccess.OnDemand) as (
        node_runner,
        mock,
        _,
    ):
        writer = await node_runner.endpoint_writer("base", mock.device)
        writers = mock.watch_writer()
        held = [await writer.acquire()]
        assert await _soon(writers.changed()) is not None

        # The last reference ends on a thread that runs no event loop.
        def drop():
            held.clear()
            gc.collect()

        thread = threading.Thread(target=drop)
        thread.start()
        thread.join()
        assert await _soon(writers.changed()) is None


@pytest.mark.asyncio
async def test_a_linked_node_may_write_from_its_first_message_on(tmp_path):
    async with _writing_to_a_mock(
        tmp_path, _consumer("emits"), WriteAccess.WhileLinked
    ) as (node_runner, mock, commands):
        publisher = node_runner.declare_linked_publisher(
            "base", TOPIC, QoSProfile.Reliable
        )
        await publisher.publish(mock.device, b"forward")
        turn, message = await _soon(commands.on_next_message())
        assert (turn, message.payload) == (mock.turn(), b"forward")
        writer = await node_runner.endpoint_writer("base", mock.device)
        assert await _soon(writer.wait_linked())
        with pytest.raises(WriteAccessRefused, match="navigator"):
            await mock.writer_as("headset", WriteAccess.OnDemand)

        await mock.free()
        assert await _soon(writer.wait_unlinked())
        with pytest.raises(NoWriteAccess):
            await publisher.publish(mock.device, b"too late")


@pytest.mark.asyncio
async def test_a_reader_sees_the_commands_that_the_device_takes_and_who_sends_them(
    tmp_path,
):
    async with _writing_to_a_mock(tmp_path, _consumer("consumes")) as (
        node_runner,
        mock,
        _,
    ):
        written = await node_runner.subscribe_written(
            "base", TOPIC, QoSProfile.Reliable
        )
        writers = await node_runner.watch_writer("base", mock.device)
        assert writers.writer() is None
        busy = await node_runner.watch_writer("base", mock.device)

        headset = await mock.writer_as("headset", WriteAccess.OnDemand)
        commands = await headset.publisher(TOPIC, QoSProfile.Reliable)
        grant = await headset.acquire()
        assert await _soon(writers.changed()) == headset.identity()
        assert busy.writer() == headset.identity()
        after_headset = busy.changed()
        await commands.publish_in_turn(grant.turn, b"forward")
        device, message = await _soon(written.on_next_message())
        assert (device, message.payload) == (mock.device, b"forward")

        await grant.release()
        assert await _soon(writers.changed()) is None
        assert await _soon(after_headset) is None
        await commands.publish_in_turn(grant.turn, b"late")
        async with await headset.acquire() as next_grant:
            await commands.publish_in_turn(next_grant.turn, b"back")
            _, message = await _soon(written.on_next_message())
            assert message.payload == b"back"


@pytest.mark.asyncio
async def test_a_slot_that_the_node_does_not_implement_says_so(tmp_path):
    async def setup(params, node_runner):
        pass

    async with _backbone(tmp_path, setup) as (core, _):
        with pytest.raises(ValueError, match="nowhere"):
            core.node_runner.device_endpoint("nowhere")
        await core.shutdown()
