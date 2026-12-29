//! End-to-end proof of the generated write access (Python): the node of
//! `command_fixtures` takes commands, sends them under a grant and under a
//! link, and reads what another device is commanded, each through the
//! generated harness and mocks over a real router.

use crate::command_fixtures::{command_node_config, register_command_node};
use crate::helpers::{PYTHON_STUB_EXECUTION, generate_node_project, run_python_check};
use std::fs;

const NODE: &str = r#"
import asyncio

from peppygen.consumed_topics.drive import drive_setpoints as taken
from peppygen.consumed_topics.watched import drive_setpoints as watched
from peppygen.emitted_topics import status
from peppygen.emitted_topics.base import drive_setpoints as linked_setpoints
from peppygen.emitted_topics.bases import drive_setpoints as granted_setpoints
from peppygen.exposed_services import drive_base
from peppygen.write_access import base as base_access
from peppygen.write_access import bases as bases_access
from peppygen.write_access import drive as drive_access
from peppygen.write_access import watched as watched_access
from peppylib import WriteAccessHeld

_tasks = []


def _spawn(coroutine):
    _tasks.append(asyncio.create_task(coroutine))


async def setup_device(_parameters, node_runner):
    """Takes the commands of every driver but the one named `intruder`."""

    def admit(writer, _access):
        if writer.instance.instance_id == "intruder":
            return "only drivers of the lab"
        return None

    drive_access.admit_writers(node_runner, admit)
    reports = await status.declare_publisher(node_runner)
    setpoints = await taken.subscribe(node_runner)

    async def follow():
        async for turn, setpoint in setpoints:
            permit = turn.try_apply()
            if permit is None:
                continue
            with permit:
                driver = turn.writer.instance.instance_id
                line = f"{driver} drives at {setpoint.linear:g}"
            await reports.publish(status.build_message(line))

    _spawn(follow())


async def setup_on_demand(_parameters, node_runner):
    """Drives a base of the slot `bases` each time that the service is called,
    and reports how that went."""
    reports = await status.declare_publisher(node_runner)
    setpoints = await granted_setpoints.declare_publisher(node_runner)
    asked = asyncio.Queue()

    async def drive_once(request):
        (base,) = [
            base
            for base in bases_access.bound_producers(node_runner)
            if base.instance_id == request.base
        ]
        try:
            grant = await bases_access.acquire(node_runner, base)
        except WriteAccessHeld as held:
            return f"held by {held.holder.instance.instance_id}"
        async with grant:
            message = granted_setpoints.build_message(request.linear)
            await setpoints.publish(grant, message)
        return "driven"

    async def drive():
        while True:
            line = await drive_once(await asked.get())
            await reports.publish(status.build_message(line))

    def ask(request):
        asked.put_nowait(request.data)

    _spawn(drive_base.handle_requests(node_runner, ask))
    _spawn(drive())


async def setup_while_linked(_parameters, node_runner):
    """Drives the base of the slot `base` as soon as it is linked."""
    base = base_access.bound_producer(node_runner)
    setpoints = await linked_setpoints.declare_publisher(node_runner)
    reports = await status.declare_publisher(node_runner)

    async def drive():
        if await base_access.wait_linked(node_runner, base):
            await setpoints.publish(base, linked_setpoints.build_message(0.5))
        if await base_access.wait_unlinked(node_runner, base):
            await reports.publish(status.build_message("lost the base"))

    _spawn(drive())


async def setup_reader(_parameters, node_runner):
    """Reports what the base of the slot `watched` is commanded, and by whom."""
    base = watched_access.bound_producer(node_runner)
    reports = await status.declare_publisher(node_runner)
    setpoints = await watched.subscribe(node_runner)
    writers = await watched_access.watch_writer(node_runner, base)

    async def follow():
        async for device, setpoint in setpoints:
            line = f"{device.instance_id} is driven at {setpoint.linear:g}"
            await reports.publish(status.build_message(line))

    async def name_writers():
        writer = writers.writer() or await writers.changed()
        while True:
            line = "no writer" if writer is None else f"writer {writer.instance.instance_id}"
            await reports.publish(status.build_message(line))
            writer = await writers.changed()

    _spawn(follow())
    _spawn(name_writers())
"#;

const CHECK: &str = r#"
import asyncio

import node
from peppygen.fixtures import harness
from peppygen.fixtures.consumed_topics.drive import drive_setpoints as commands
from peppygen.fixtures.exposed_services import drive_base
from peppygen.mock.deps import watched as watched_mock
from peppylib import WriteAccess, WriteAccessHeld, WriteAccessRefused

PATIENCE = 10.0


async def soon(awaitable):
    return await asyncio.wait_for(awaitable, PATIENCE)


async def next_line(running):
    return (await soon(running.emitted.status.next())).line


async def the_node_takes_the_commands_of_one_writer_at_a_time():
    async with harness.start(node.setup_device) as running:
        base = running.devices.drive
        try:
            await soon(base.writer_as("intruder", WriteAccess.OnDemand))
        except WriteAccessRefused as refused:
            assert "only drivers of the lab" in str(refused), refused
        else:
            raise AssertionError("the intruder is refused")

        first = await base.writer_as("first", WriteAccess.OnDemand)
        second = await base.writer_as("second", WriteAccess.OnDemand)
        first_commands = await commands.Publisher.declare(first)
        second_commands = await commands.Publisher.declare(second)

        grant = await first.acquire()
        turn = grant.turn
        await first_commands.publish_in_turn(turn, commands.Message(linear=1.0))
        assert await next_line(running) == "first drives at 1"
        try:
            await second.acquire()
        except WriteAccessHeld as held:
            assert held.holder.instance.instance_id == "first", held
        else:
            raise AssertionError("the first writer holds the base")

        await grant.release()
        async with await second.acquire() as grant:
            await first_commands.publish_in_turn(turn, commands.Message(linear=2.0))
            await second_commands.publish_in_turn(grant.turn, commands.Message(linear=3.0))
            assert await next_line(running) == "second drives at 3"


async def the_node_drives_a_base_under_a_grant():
    async def drive(running, base, linear):
        request = drive_base.RequestData(base=base, linear=linear)
        await drive_base.poll(running, request, PATIENCE)
        return await next_line(running)

    async with harness.start(
        node.setup_on_demand, bases_targets=["left", "right"]
    ) as running:
        left, right = running.mocks.deps.bases
        other = await right.device.writer_as("other", WriteAccess.OnDemand)
        async with await other.acquire():
            assert await drive(running, "right", 1.0) == "held by other"

        turns = []
        for linear in [2.0, 3.0]:
            assert await drive(running, "left", linear) == "driven"
            turn, command = await soon(left.drive_setpoints.next())
            assert command.linear == linear
            assert left.device.writer() is None, "the node released its grant"
            turns.append(turn)
        assert turns[0] < turns[1], f"each grant is a turn of its own: {turns}"
        assert await drive(running, "right", 4.0) == "driven"


async def a_linked_node_drives_its_base_without_asking():
    async with harness.start(node.setup_while_linked) as running:
        base = running.mocks.deps.base
        turn, command = await soon(base.drive_setpoints.next())
        assert command.linear == 0.5
        assert base.device.turn() == turn
        try:
            await base.device.writer_as("other", WriteAccess.OnDemand)
        except WriteAccessRefused as refused:
            assert running.instance_id in str(refused), refused
        else:
            raise AssertionError("a linked writer excludes every other one")

        await base.device.free()
        assert await next_line(running) == "lost the base"


async def the_node_reads_what_another_writer_commands():
    Message = watched_mock.DriveSetpointsMessage
    async with harness.start(node.setup_reader) as running:
        base = running.mocks.deps.watched.device
        driver = await base.writer_as("driver", WriteAccess.OnDemand)
        driver_commands = await watched_mock.DriveSetpointsPublisher.declare(driver)

        grant = await driver.acquire()
        assert await next_line(running) == "writer driver"
        turn = grant.turn
        await driver_commands.publish_in_turn(turn, Message(linear=1.5))
        assert await next_line(running) == "mock-watched is driven at 1.5"

        await grant.release()
        assert await next_line(running) == "no writer"
        await driver_commands.publish_in_turn(turn, Message(linear=9.0))
        async with await driver.acquire() as grant:
            assert await next_line(running) == "writer driver"
            await driver_commands.publish_in_turn(grant.turn, Message(linear=2.5))
            assert await next_line(running) == "mock-watched is driven at 2.5"


async def main():
    for check in [
        the_node_takes_the_commands_of_one_writer_at_a_time,
        the_node_drives_a_base_under_a_grant,
        a_linked_node_drives_its_base_without_asking,
        the_node_reads_what_another_writer_commands,
    ]:
        print(check.__name__, flush=True)
        await check()


asyncio.run(main())
"#;

#[test]
fn a_generated_node_takes_sends_and_reads_commands() {
    let temp_dir = tempfile::TempDir::new_in(config_test_support::test_tmp_root()).unwrap();
    let user_node = generate_node_project::<generator::PythonGenerator>(
        &temp_dir,
        &command_node_config(PYTHON_STUB_EXECUTION),
        |generator| {
            generator.set_node_identity("generated_node", "v1");
            register_command_node(generator);
        },
    );
    fs::write(user_node.join("node.py"), NODE).unwrap();
    run_python_check(&user_node, CHECK, "the write access of the generated node");
}
