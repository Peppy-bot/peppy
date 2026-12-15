"""Probe of the generated ``peppygen.clock``: it re-exports peppylib's
``PeppyClock``, ``Step`` and ``Steps``; ``init`` answers a clock of its own
per call and binds ``now_ns`` and ``now``; a wall clock reads the machine's
clocks; a domain's clock reads and waits on the ticks the harness clock
supplies. peppylib's suite covers each method of the clock under both
bindings.

The wall check takes one real step, one period long, since a wall step
happens on the machine's clock."""

import asyncio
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
#: A wall loop's period: short, since its step is a real wait.
PERIOD_S = 0.01
#: How far a stamp may stand from the OS realtime clock read beside it: the
#: realtime clock can step between two readings, and a stamp from any other
#: clock stands days or years away.
REALTIME_WINDOW_S = 1.0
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


async def probe_wall(router, config_dir):
    runner = await runner_on(router, config_dir, clock.ClockBinding.wall())
    wall = await peppygen.clock.init(runner)
    assert isinstance(wall, peppygen.clock.PeppyClock)
    assert await peppygen.clock.init(runner) is not wall, "each init answers a clock"
    before = time.monotonic()
    assert before <= wall.monotonic() <= time.monotonic()
    assert abs(peppygen.clock.now_ns() - time.time_ns()) <= REALTIME_WINDOW_S * 1e9
    assert abs(peppygen.clock.now() - time.time()) <= REALTIME_WINDOW_S
    steps = wall.steps(PERIOD_S)
    assert isinstance(steps, peppygen.clock.Steps)
    assert isinstance(await steps.next_step(), peppygen.clock.Step)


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
    assert peppygen.clock.PeppyClock is clock.PeppyClock
    assert peppygen.clock.Step is clock.Step
    assert peppygen.clock.Steps is clock.Steps
    refuses(RuntimeError, "init", peppygen.clock.now)
    with tempfile.TemporaryDirectory() as config_dir:
        async with await peppy_testing.EphemeralRouter.start() as router:
            await probe_wall(router, config_dir)
        async with await peppy_testing.EphemeralRouter.start() as router:
            await probe_domain(router, config_dir)
    print("the generated clock answers a clock per init and paces both bindings")


asyncio.run(main())
