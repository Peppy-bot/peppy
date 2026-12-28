//! End-to-end proof of the generated code of named endpoints (Python): one
//! generated node offers the cameras and the base of two robots, and reads a
//! set of cameras of one instance. Its checks drive each role through the
//! generated harness and mocks, over a real router. Twin of
//! `rust/named_endpoints.rs`.

use crate::endpoint_fixtures::{endpoint_node_config, register_endpoint_node};
use crate::helpers::{PYTHON_STUB_EXECUTION, generate_node_project, run_python_check};
use std::fs;

const NODE: &str = r#"
import asyncio

from peppygen import consumed_topics, emitted_topics
from peppygen.consumed_actions.feeds import pan as feed_pan
from peppygen.consumed_services.feeds import set_exposure as feed_exposure
from peppygen.emitted_topics import status
from peppygen.exposed_actions.cameras import pan
from peppygen.exposed_services import toggle_robot
from peppygen.exposed_services.cameras import set_exposure
from peppylib import EndpointWithdrawn

CALL_BOUND = 10.0
# What each robot has: its named endpoints at each slot.
PARTS = {
    "cameras": ["left", "right"],
    "wide_cameras": ["left"],
    "bases": ["wheels"],
}
PIXELS = {"cameras": 3, "wide_cameras": 5}

_tasks = []


def _spawn(coroutine):
    _tasks.append(asyncio.create_task(coroutine))


async def setup_simulator(_parameters, node_runner):
    """Simulates the robots `alpha` and `beta`, and detaches or attaches one
    when the service is called."""
    reports = await status.declare_publisher(node_runner)
    lives = {"alpha": 1, "beta": 1}
    robots = {
        robot: await attach(node_runner, robot, life, reports)
        for robot, life in lives.items()
    }
    asked = asyncio.Queue()

    async def follow():
        while True:
            robot = await asked.get()
            group = robots.pop(robot, None)
            if group is None:
                lives[robot] += 1
                robots[robot] = await attach(node_runner, robot, lives[robot], reports)
                await report(reports, f"{robot} is attached")
            else:
                await group.withdraw()
                await report(reports, f"{robot} is detached")

    def ask(request):
        asked.put_nowait(request.data.robot)

    _spawn(toggle_robot.handle_requests(node_runner, ask))
    _spawn(follow())


async def attach(node_runner, robot, life, reports):
    group = node_runner.open_endpoints(robot, PARTS)
    for endpoint in group.endpoints():
        slot = endpoint.name.slot
        if slot == "bases":
            await drive(node_runner, endpoint, reports)
            continue
        topic = getattr(emitted_topics, slot).frames
        frames = await topic.declare_publisher(node_runner, endpoint)
        frame = topic.build_message(str(endpoint.name), life, bytes(PIXELS[slot]))
        _spawn(render(endpoint, frames, frame, reports))
        if slot == "cameras":
            await serve_camera(node_runner, endpoint)
    await group.offer()
    return group


async def report(reports, line):
    await reports.publish(status.build_message(line))


async def render(endpoint, frames, frame, reports):
    """Renders a camera while it has a reader, and does nothing while it has
    none."""
    links = endpoint.watch_links()
    while True:
        while not links.is_linked():
            await links.changed()
        await report(reports, f"{endpoint.name} renders")
        while links.is_linked():
            try:
                await frames.publish(frame)
            except EndpointWithdrawn:
                return
            await asyncio.sleep(0.005)
        await report(reports, f"{endpoint.name} rests")


async def serve_camera(node_runner, endpoint):
    camera = str(endpoint.name)
    action = await pan.ActionHandle.expose(node_runner, endpoint)

    async def turn():
        while True:
            goal = await action.handle_goal_next_request(lambda _request: pan.GoalDecision.accept())
            if goal is None:
                return
            angle = goal.request().data.angle
            await goal.publish_feedback(angle)
            if angle >= 0.0:
                await goal.complete(camera)
                continue
            await goal.cancel_signal()
            assert goal.cancel_cause() == "endpoint_withdrawn", goal.cancel_cause()
            await goal.complete_cancelled(goal.cancel_reason(), camera)

    def answer(_request):
        return set_exposure.Response(camera=camera)

    _spawn(set_exposure.handle_requests(node_runner, endpoint, answer))
    _spawn(turn())


async def drive(node_runner, endpoint, reports):
    setpoints = await consumed_topics.bases.drive_setpoints.subscribe(node_runner, endpoint)

    async def follow():
        async for _turn, setpoint in setpoints:
            await report(reports, f"{endpoint.name} drives at {setpoint.linear:g}")

    _spawn(follow())


async def setup_mixed_up(_parameters, node_runner):
    """Serves the camera of one slot at an endpoint of another."""
    group = node_runner.open_endpoints("alpha", PARTS)
    wide = group.endpoint("wide_cameras", "left")
    await emitted_topics.cameras.frames.declare_publisher(node_runner, wide)


async def setup_reader(_parameters, node_runner):
    """Reads the frames of every camera of the slot `feeds`, and calls each
    camera once with its place in the slot."""
    reports = await status.declare_publisher(node_runner)
    frames = await consumed_topics.feeds.frames.subscribe(node_runner)

    async def watch():
        async for camera, frame in frames:
            await report(reports, f"{camera.link_target()} shows {frame.camera}")

    _spawn(watch())
    cameras = consumed_topics.feeds.frames.bound_producers(node_runner)
    for place, camera in enumerate(cameras):
        _spawn(call(node_runner, camera, float(place), reports))


async def call(node_runner, camera, place, reports):
    request = feed_exposure.Request(exposure=place)
    answer = await feed_exposure.poll(node_runner, camera, request, CALL_BOUND)
    request = feed_pan.GoalRequest(angle=place)
    goal = await feed_pan.ActionHandle.fire_goal(node_runner, camera, request, CALL_BOUND)
    feedback = await goal.on_next_feedback_message()
    result = await goal.get_result(CALL_BOUND)
    assert result.status is feed_pan.ResultStatus.COMPLETED, result
    exposed, panned = answer.data.camera, result.data.camera
    await report(
        reports,
        f"{camera.link_target()} exposed {exposed}, panned {panned} to {feedback.angle:g}",
    )
"#;

const CHECK: &str = r#"
import asyncio

import node
from peppygen.fixtures import harness
from peppygen.fixtures.consumed_topics.bases import drive_setpoints as commands
from peppygen.fixtures.emitted_topics.cameras import frames as camera_frames
from peppygen.fixtures.emitted_topics.wide_cameras import frames as wide_camera_frames
from peppygen.fixtures.exposed_actions.cameras import pan
from peppygen.fixtures.exposed_services import toggle_robot
from peppygen.fixtures.exposed_services.cameras import set_exposure
from peppygen.mock.deps import feeds
from peppylib import WriteAccess

PATIENCE = 10.0


async def soon(awaitable):
    return await asyncio.wait_for(awaitable, PATIENCE)


async def lines_until(running, line):
    """The lines of the node up to `line`, which is the last of them."""
    lines = []
    while not lines or lines[-1] != line:
        try:
            lines.append((await soon(running.emitted.status.next())).line)
        except TimeoutError:
            raise AssertionError(f"no line `{line}` in {lines}") from None
    return lines


async def toggle(running, robot):
    await toggle_robot.poll(running, toggle_robot.RequestData(robot=robot), PATIENCE)


async def exposure_of(running, endpoint, timeout=PATIENCE):
    request = set_exposure.RequestData(exposure=0.5)
    return (await set_exposure.poll(running, endpoint, request, timeout)).camera


async def a_camera_renders_for_its_own_readers_only():
    async with harness.start(node.setup_simulator) as running:
        alpha = await camera_frames.subscribe(running, "alpha.left")
        beta = await camera_frames.subscribe(running, "beta.left")
        for _ in range(10):
            assert (await soon(alpha.next())).camera == "cameras/alpha.left"
            assert (await soon(beta.next())).camera == "cameras/beta.left"

        alpha.stop()
        lines = await lines_until(running, "cameras/alpha.left rests")
        await soon(beta.next())
        wide = await wide_camera_frames.subscribe(running, "alpha.left")
        frame = await soon(wide.next())
        assert (frame.camera, bytes(frame.pixels)) == ("wide_cameras/alpha.left", bytes(5)), frame
        lines += await lines_until(running, "wide_cameras/alpha.left renders")
        assert sorted(lines) == [
            "cameras/alpha.left renders",
            "cameras/alpha.left rests",
            "cameras/beta.left renders",
            "wide_cameras/alpha.left renders",
        ], lines


async def a_call_and_a_command_reach_the_endpoint_that_they_name():
    async with harness.start(node.setup_simulator) as running:
        for place, endpoint in enumerate(["alpha.left", "alpha.right", "beta.left"]):
            assert await exposure_of(running, endpoint) == f"cameras/{endpoint}"
            request = pan.GoalRequestData(angle=float(place))
            goal = await pan.send_goal(running, endpoint, request, PATIENCE)
            assert (await soon(goal.on_next_feedback())).angle == place
            result = await goal.get_result(PATIENCE)
            assert result.status is pan.ResultStatus.COMPLETED, result
            assert result.data.camera == f"cameras/{endpoint}", result

        for robot, linear in [("alpha", 1.0), ("beta", 2.0)]:
            base = running.device(f"bases/{robot}.wheels")
            driver = await base.writer_as(robot, WriteAccess.OnDemand)
            driving = await commands.Publisher.declare(driver)
            async with await driver.acquire() as grant:
                await driving.publish_in_turn(grant.turn, commands.Message(linear=linear))
                line = f"bases/{robot}.wheels drives at {linear:g}"
                assert await lines_until(running, line) == [line], "no other base drives"


async def a_robot_that_leaves_ends_what_its_endpoints_serve_and_no_other_robot_sees_it():
    async with harness.start(node.setup_simulator) as running:
        alpha = await camera_frames.subscribe(running, "alpha.left")
        beta = await camera_frames.subscribe(running, "beta.left")
        assert (await soon(beta.next())).life == 1
        request = pan.GoalRequestData(angle=-1.0)
        goal = await pan.send_goal(running, "beta.left", request, PATIENCE)
        await soon(goal.on_next_feedback())

        await toggle(running, "beta")
        await lines_until(running, "beta is detached")
        try:
            answer = await exposure_of(running, "beta.left", timeout=0.3)
        except Exception as error:
            print(f"refused as expected: {error}", flush=True)
        else:
            raise AssertionError(f"a robot that left answers {answer}")
        try:
            running.device("bases/beta.wheels")
        except Exception as error:
            print(f"refused as expected: {error}", flush=True)
        else:
            raise AssertionError("a robot that left has a base")
        await soon(alpha.next())

        await toggle(running, "beta")
        await lines_until(running, "beta is attached")
        frame = await soon(beta.next())
        while frame.life == 1:
            frame = await soon(beta.next())
        for _ in range(5):
            assert frame.life == 2, "no frame of the first life comes after one of the second"
            frame = await soon(beta.next())
        assert await exposure_of(running, "beta.left") == "cameras/beta.left"
        assert (await soon(alpha.next())).life == 1


async def the_module_of_a_slot_refuses_the_endpoint_of_another():
    running = await harness.start(node.setup_mixed_up)
    try:
        await running.shutdown()
    except ValueError as error:
        assert "cameras" in str(error), error
    else:
        raise AssertionError("the setup should fail")


async def a_reader_tells_the_cameras_of_one_instance_apart():
    targets = ["sim/rgb/alpha.left", "sim/rgb/beta.left"]
    async with harness.start(node.setup_reader, feeds_targets=targets) as running:
        for place, (target, camera) in enumerate(zip(targets, running.mocks.deps.feeds)):
            name = f"camera {place}"
            request, responder = await camera.set_exposure.next_request(PATIENCE)
            assert request.exposure == place, request
            await responder.respond(feeds.SetExposureResponseData(camera=name))

            pending = await camera.pan.next_goal(PATIENCE)
            assert pending.request.angle == place, pending.request
            goal = await pending.accept()
            angle = 10.0 + place
            await goal.publish_feedback(feeds.PanFeedbackMessage(angle=angle))
            await goal.complete(feeds.PanResultResponseData(camera=name))
            line = f"{target} exposed {name}, panned {name} to {angle:g}"
            assert await lines_until(running, line) == [line]

            frame = feeds.FramesMessage(camera=name, life=1, pixels=bytes(3))
            await camera.frames.publish(frame)
            line = f"{target} shows {name}"
            assert await lines_until(running, line) == [line]


async def main():
    for check in [
        a_camera_renders_for_its_own_readers_only,
        a_call_and_a_command_reach_the_endpoint_that_they_name,
        a_robot_that_leaves_ends_what_its_endpoints_serve_and_no_other_robot_sees_it,
        the_module_of_a_slot_refuses_the_endpoint_of_another,
        a_reader_tells_the_cameras_of_one_instance_apart,
    ]:
        print(check.__name__, flush=True)
        await check()


asyncio.run(main())
"#;

#[test]
fn a_generated_node_offers_and_reads_named_endpoints() {
    let temp_dir = tempfile::TempDir::new_in(config_test_support::test_tmp_root()).unwrap();
    let user_node = generate_node_project::<generator::PythonGenerator>(
        &temp_dir,
        &endpoint_node_config(PYTHON_STUB_EXECUTION),
        |generator| {
            generator.set_node_identity("generated_node", "v1");
            register_endpoint_node(generator);
        },
    );
    fs::write(user_node.join("node.py"), NODE).unwrap();
    run_python_check(
        &user_node,
        CHECK,
        "the named endpoints of the generated node",
    );
}
