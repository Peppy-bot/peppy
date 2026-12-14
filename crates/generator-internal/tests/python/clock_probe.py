"""Probe of the generated ``peppygen.clock``: ``init`` answers a clock of
its own per call and binds ``now_ns`` and ``now``; a wall clock reads
``time.monotonic()`` and steps on asyncio's timers by ``Pacer``'s rule; a
domain's clock reads and waits on the ticks the harness clock supplies.

The wall checks make real waits of a few periods, since a wall step happens
on the machine's clock, and hold whether or not a slow host makes a step
late."""

import asyncio
import contextlib
import math
import tempfile
import time
from pathlib import Path

import peppygen.clock
import peppylib.testing as peppy_testing
from peppylib import NodeRunner, StandaloneConfig, clock

CONFIG = """{
    peppy_schema: "node/v1",
    manifest: { name: "clock_probe", tag: "v1", description: ["A clock probe."] },
    execution: { language: "python", run_cmd: ["uv", "run"] },
}"""
#: A wall loop's period: short, since each step is a real wait.
PERIOD_S = 0.01
#: How far two float readings of one instant may differ by rounding alone.
ROUNDING_S = 1e-9
#: The same for seconds since the Unix epoch.
EPOCH_ROUNDING_S = 1e-6
#: The bound on a wait that resolves on a delivery; it prices only a failure.
DELIVERY_TIMEOUT_S = 10.0
FIRST_TICK_NS = 1_000_000_000_000
SECOND_NS = 1_000_000_000


async def runner_on(router, config_dir, binding):
    config_path = Path(config_dir) / "peppy.json5"
    config_path.write_text(CONFIG)
    standalone = (
        StandaloneConfig()
        .with_messaging(router.host, router.port)
        .with_instance_id("clock_probe")
        .with_clock(binding)
    )
    return await NodeRunner.new_standalone(str(config_path), standalone)


def refuses(error, match, call):
    try:
        call()
    except error as raised:
        assert match in str(raised), raised
    else:
        raise AssertionError(f"{call} raised no {error.__name__}")


async def refuses_wait(error, match, wait):
    try:
        await wait
    except error as raised:
        assert match in str(raised), raised
    else:
        raise AssertionError(f"{wait} raised no {error.__name__}")


def deadline(step):
    return step.at - step.late


async def probe_wall(router, config_dir):
    runner = await runner_on(router, config_dir, clock.ClockBinding.wall())
    wall = await peppygen.clock.init(runner)
    assert await peppygen.clock.init(runner) is not wall, "each init answers a clock"
    assert wall.origin() is None
    before = time.monotonic()
    assert before <= wall.monotonic() <= time.monotonic()
    before_ns = time.time_ns()
    assert before_ns <= peppygen.clock.now_ns() <= time.time_ns()
    before_s = time.time()
    assert before_s - EPOCH_ROUNDING_S <= peppygen.clock.now() <= time.time() + EPOCH_ROUNDING_S
    await asyncio.wait_for(wall.started(), DELIVERY_TIMEOUT_S)
    assert wall.steps_back() == 0

    sleep_deadline = wall.monotonic() + PERIOD_S
    await wall.sleep_until(sleep_deadline)
    assert wall.monotonic() >= sleep_deadline
    await refuses_wait(ValueError, "deadline_s", wall.sleep_until(math.nan))
    refuses(ValueError, "longer than zero", lambda: wall.steps(0.0))

    before_made = time.monotonic()
    steps = wall.steps(PERIOD_S)
    after_made = time.monotonic()
    first = await steps.next_step()
    assert before_made + PERIOD_S <= deadline(first) <= after_made + PERIOD_S
    assert time.monotonic() >= first.at

    # Hold the loop past two deadlines.
    time.sleep(3 * PERIOD_S)
    before = time.monotonic()
    overrun = await steps.next_step()
    assert before <= overrun.at <= time.monotonic()
    assert abs(deadline(overrun) - (first.at + PERIOD_S)) <= ROUNDING_S
    assert overrun.late >= 2 * PERIOD_S
    again = await steps.next_step()
    assert abs(deadline(again) - (overrun.at + PERIOD_S)) <= ROUNDING_S

    # One task waits on the steps; a waiter whose cancellation was requested
    # has finished, and its cancelled step moved nothing.
    waiting = asyncio.ensure_future(steps.next_step())
    await asyncio.sleep(0)
    await refuses_wait(RuntimeError, "next_step", steps.next_step())
    waiting.cancel()
    after_cancel = await steps.next_step()
    assert abs(deadline(after_cancel) - (again.at + PERIOD_S)) <= ROUNDING_S
    with contextlib.suppress(asyncio.CancelledError):
        await waiting


async def probe_domain(router, config_dir):
    harness_clock = await peppy_testing.MockClock.start(
        await router.connect(),
        peppy_testing.STANDALONE_CORE_NODE,
        peppy_testing.MOCK_CLOCK_INSTANCE_ID,
        "consumer",
    )
    try:
        runner = await runner_on(router, config_dir, harness_clock.binding())
        await harness_clock.attach(runner)
        domain = await peppygen.clock.init(runner)
        assert domain.origin() == 0.0
        assert domain.monotonic() == 0.0
        refuses(RuntimeError, "", peppygen.clock.now)

        await harness_clock.tick(FIRST_TICK_NS)
        steps = domain.steps(0.5)
        sleep = asyncio.ensure_future(domain.sleep_until(1.0))
        pending_step = asyncio.ensure_future(steps.next_step())
        await harness_clock.tick(FIRST_TICK_NS + SECOND_NS // 2)
        step = await asyncio.wait_for(pending_step, DELIVERY_TIMEOUT_S)
        assert (step.at, step.late) == (0.5, 0.0)
        assert not sleep.done()

        await harness_clock.tick(FIRST_TICK_NS + SECOND_NS)
        await asyncio.wait_for(sleep, DELIVERY_TIMEOUT_S)
        assert domain.monotonic() == 1.0
        assert peppygen.clock.now_ns() == FIRST_TICK_NS + SECOND_NS
        assert peppygen.clock.now() == (FIRST_TICK_NS + SECOND_NS) / SECOND_NS
        assert await asyncio.wait_for(domain.next_tick(), DELIVERY_TIMEOUT_S) == (
            FIRST_TICK_NS + SECOND_NS
        )
    finally:
        await harness_clock.close()


async def main():
    refuses(RuntimeError, "init", peppygen.clock.now)
    with tempfile.TemporaryDirectory() as config_dir:
        async with await peppy_testing.EphemeralRouter.start() as router:
            await probe_wall(router, config_dir)
        async with await peppy_testing.EphemeralRouter.start() as router:
            await probe_domain(router, config_dir)
    print("the generated clock answers a clock per init and paces both bindings")


asyncio.run(main())
