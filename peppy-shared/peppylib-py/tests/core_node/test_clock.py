"""Integration tests for `peppylib.clock.synchronize`, `peppylib.clock.subscribe`
and an instance's own clock, `peppylib.clock.for_node`.

Python equivalent of `peppy-shared/peppylib-rs/tests/core_node/clock.rs`,
exercised through the high-level Python helpers.
"""

import asyncio
import contextlib
import logging
import math
import threading
import time

import pytest

import peppylib.testing as peppy_testing
from peppylib import (
    MessengerHandle,
    NodeRunner,
    QoSProfile,
    SenderTarget,
    StandaloneConfig,
    TopicBuffer,
    TopicMessenger,
    TopicRetention,
    clock,
)

from .common import (
    CLIENT_INSTANCE,
    CORE_NODE,
    CORE_NODE_TAG,
    SERVER_INSTANCE,
    call_against_stub_service,
    start_router_and_runner,
    write_standalone_peppy_config,
)


@pytest.mark.asyncio
async def test_synchronize_computes_offset_and_delay(tmp_path):
    """`clock.synchronize()` performs the NTP exchange and returns a typed ClockSync.

    The stub listener replies with a hand-picked (t1, t2) so we can assert the
    NTP math without depending on real wall-clock readings. Symmetric link with
    100 ns offset, 20 ns total round-trip; the math test in
    `peppy-shared/peppylib-rs/src/clock.rs` covers the same scenario.
    """
    # Plausible nanosecond timestamps. The exact t0 the client stamps is racy,
    # so we set t1 / t2 to values *much* larger than any realistic offset would
    # produce; the assertions below check structure, not exact magnitudes.
    canned_response = clock.ClockResponse(
        client_send_time=0,  # echoed t0; `synchronize` ignores it and uses the live one
        server_recv_time=2_000_000_000_000,
        server_send_time=2_000_000_000_005,
    )

    sync = await call_against_stub_service(
        tmp_path,
        "clock",
        canned_response.encode(),
        lambda runner: clock.synchronize(runner, 3.0),
    )

    # The raw response is exposed; t1/t2 must be exactly the canned values.
    assert sync.raw.server_recv_time == 2_000_000_000_000
    assert sync.raw.server_send_time == 2_000_000_000_005
    # Round-trip delay must be non-negative: the helper saturates negatives to
    # zero (see `compute_sync` in peppy-shared/peppylib-rs/src/clock.rs).
    assert sync.round_trip_delay_ns >= 0
    # Offset between local and the canned (huge) server timestamps must be
    # roughly the difference between t1≈t2 and t0≈t3. With t0 stamped from
    # SystemTime::now() (UNIX nanoseconds, ~1.7e18 today) and t1=2e12, the
    # offset is large and negative: local clock leads the canned server time.
    assert sync.offset_ns < 0


@pytest.mark.asyncio
async def test_subscribe_clock_yields_typed_ticks(tmp_path):
    """`clock.subscribe(node_runner, buffer)` decodes published ClockTicks for the caller.

    Mirrors `subscribe_clock_yields_typed_ticks` from the Rust integration
    test. Subscribes via the helper *before* publishing so the subscription is
    in place by the time the tick is emitted.
    """
    router, node_runner, server_handle = await start_router_and_runner(tmp_path)
    try:
        sub = await clock.subscribe(node_runner, TopicBuffer.Backpressure)
        # Brief settle for honez discovery, the same idiom as test_topics.py.
        await asyncio.sleep(0.05)

        canned = clock.ClockTick(time=1_700_000_000_123_456_789)
        publisher = await TopicMessenger.declare_publisher(
            server_handle,
            CORE_NODE,
            SERVER_INSTANCE,
            SenderTarget.node(CORE_NODE, CORE_NODE_TAG),
            "clock",
            QoSProfile.SensorData,
            TopicRetention.live_only(),
        )
        await publisher.publish(canned.encode())

        tick = await asyncio.wait_for(sub.on_next_tick(), timeout=2.0)
    finally:
        await router.stop()

    assert tick is not None, "subscription closed before tick arrived"
    assert tick.time == 1_700_000_000_123_456_789


# The instance a domain declaration names as its publisher, and the domain it
# supplies on this test's machine.
SOURCE_INSTANCE = "sim_inst"
DOMAIN = "robot"


def _link_id(incarnation: int) -> str:
    """The wire segment a domain's ticks ride under, matching Rust's
    ``ClockDomainId::link_id``."""
    return f"{DOMAIN}_{incarnation:016x}"


async def _runner_with_clock(router, tmp_path, binding):
    """A standalone runner bound to ``binding``, the daemon-less spelling of
    what a launch or a `peppy node run` would have stamped on it."""
    standalone_config = (
        StandaloneConfig()
        .with_messaging(router.host, router.port)
        .with_instance_id(CLIENT_INSTANCE)
        .with_clock(binding)
    )
    return await NodeRunner.new_standalone(
        str(write_standalone_peppy_config(tmp_path)), standalone_config
    )


@pytest.mark.asyncio
async def test_a_consumer_reads_the_ticks_of_its_domain(tmp_path):
    """A consumer reads the instants its domain's publisher supplies, and
    reads nothing before the first one. Python twin of
    `a_consumer_reads_the_ticks_of_its_domain`."""
    sim_ns = 42_000_000_000
    router = await peppy_testing.EphemeralRouter.start()
    try:
        observer = await MessengerHandle.from_host_port_with_namespace(
            router.host, router.port
        )
        binding = clock.ClockBinding.consumer(
            DOMAIN, CORE_NODE, 1, CORE_NODE, SOURCE_INSTANCE
        )
        node_runner = await _runner_with_clock(router, tmp_path, binding)

        node_clock = await clock.for_node(node_runner)
        with pytest.raises(RuntimeError):
            node_clock.now_ns()

        # Waits for a subscriber on this exact key, the domain's link_id
        # included, before its first publish: a tick sent into an unrouted
        # stream would be dropped and the test would read a hang as a bug.
        publisher = await peppy_testing.TestTopicPublisher.declare(
            observer,
            CORE_NODE,
            SOURCE_INSTANCE,
            SenderTarget.node(CORE_NODE, CORE_NODE_TAG),
            "clock",
            QoSProfile.SensorData,
            TopicRetention.live_only(),
            link_id=_link_id(1),
        )
        await publisher.publish(clock.ClockTick(time=sim_ns).encode())

        deadline = asyncio.get_running_loop().time() + 5.0
        while True:
            try:
                assert node_clock.now_ns() == sim_ns
                break
            except RuntimeError:
                if asyncio.get_running_loop().time() >= deadline:
                    raise AssertionError(
                        "the domain's tick never reached the node"
                    ) from None
                await asyncio.sleep(0.01)
    finally:
        await router.stop()


@pytest.mark.asyncio
async def test_a_consumer_of_an_earlier_lifetime_reads_nothing_from_the_replacement(
    tmp_path,
):
    """Reusing a domain name mints a new lifetime, whose ticks address a
    stream the old consumer never subscribed to. This is what stops a
    replacement from silently rebinding the consumers it replaces."""
    router = await peppy_testing.EphemeralRouter.start()
    try:
        observer = await MessengerHandle.from_host_port_with_namespace(
            router.host, router.port
        )
        binding = clock.ClockBinding.consumer(
            DOMAIN, CORE_NODE, 1, CORE_NODE, SOURCE_INSTANCE
        )
        node_runner = await _runner_with_clock(router, tmp_path, binding)
        node_clock = await clock.for_node(node_runner)

        # The replacement publishes under the same name on the same machine.
        publisher = await TopicMessenger.declare_publisher(
            observer,
            CORE_NODE,
            SOURCE_INSTANCE,
            SenderTarget.node(CORE_NODE, CORE_NODE_TAG),
            "clock",
            QoSProfile.SensorData,
            TopicRetention.live_only(),
            _link_id(2),
        )
        await publisher.publish(clock.ClockTick(time=99_000_000_000).encode())
        await asyncio.sleep(0.5)

        with pytest.raises(RuntimeError):
            node_clock.now_ns()
    finally:
        await router.stop()


@pytest.mark.asyncio
async def test_a_publisher_reads_its_committed_time_and_its_domain_carries_it(tmp_path):
    """The instance a domain names supplies its time: it reads back what it
    committed before anything returns through the transport, and its domain
    carries that same instant."""
    sim_ns = 7_000_000_000
    router = await peppy_testing.EphemeralRouter.start()
    try:
        binding = clock.ClockBinding.publisher(DOMAIN, CORE_NODE, 1)
        node_runner = await _runner_with_clock(router, tmp_path, binding)

        publisher = await clock.ClockPublisher.for_node(node_runner)
        assert publisher is not None, "the binding names this instance the publisher"
        assert publisher.domain == f"{DOMAIN}@{CORE_NODE}"

        reader = await clock.for_node(node_runner)
        with pytest.raises(RuntimeError):
            reader.now_ns()

        subscription = await clock.subscribe(node_runner, TopicBuffer.Backpressure)
        assert await publisher.publish(sim_ns) is None

        assert reader.now_ns() == sim_ns, (
            "a source reads its own clock without waiting for a transport echo"
        )
        tick = await asyncio.wait_for(subscription.on_next_tick(), timeout=5.0)
        assert tick is not None and tick.time == sim_ns
    finally:
        await router.stop()


@pytest.mark.asyncio
async def test_an_instance_named_no_domain_cannot_publish(tmp_path):
    """An instance whose deployment named it no domain gets no publisher, and
    with it no way to drive anyone's time."""
    router, node_runner, _server_handle = await start_router_and_runner(tmp_path)
    try:
        assert await clock.ClockPublisher.for_node(node_runner) is None
    finally:
        await router.stop()


@pytest.mark.asyncio
async def test_a_consumer_cannot_publish_its_domain(tmp_path):
    """A consumer is bound to a domain, not granted authority over it."""
    router = await peppy_testing.EphemeralRouter.start()
    try:
        binding = clock.ClockBinding.consumer(
            DOMAIN, CORE_NODE, 1, CORE_NODE, SOURCE_INSTANCE
        )
        node_runner = await _runner_with_clock(router, tmp_path, binding)
        assert await clock.ClockPublisher.for_node(node_runner) is None
    finally:
        await router.stop()


# --- The instance's clock handle ------------------------------------------------

#: How far a wall reading may stand from ``time.monotonic()`` read around
#: it: the pairing of the two clocks is good to a microsecond, and the margin
#: keeps a slow host from failing the comparison.
WALL_SCALE_MARGIN_S = 1e-3

#: How far two float readings of one instant may differ by rounding alone.
ROUNDING_S = 1e-9

#: How far a stamp may stand from the OS realtime clock read beside it: the
#: realtime clock can step between two readings, and a stamp from any other
#: clock stands days or years away.
REALTIME_WINDOW_S = 1.0

#: A wall loop's period in these tests: short, since each step is a real
#: wait on the machine's clock.
WALL_PERIOD_S = 0.01

#: The bound on a wait that resolves on a delivery; it prices only a failure.
DELIVERY_TIMEOUT_S = 10.0

#: The harness domain's first tick, in nanoseconds since the Unix epoch.
FIRST_TICK_NS = 1_000_000_000_000
SECOND_NS = 1_000_000_000


@contextlib.asynccontextmanager
async def _wall_node(tmp_path):
    """A runner on wall time and a handle of its clock."""
    async with await peppy_testing.EphemeralRouter.start() as router:
        node_runner = await _runner_with_clock(
            router, tmp_path, clock.ClockBinding.wall()
        )
        yield node_runner, await clock.for_node(node_runner)


@contextlib.asynccontextmanager
async def _wall_clock(tmp_path, handle):
    """A handle on wall time: the clock of a node bound to wall time, or the
    machine's clock, which needs no node."""
    if handle == "machine":
        yield clock.PeppyClock.wall()
        return
    async with _wall_node(tmp_path) as (_node_runner, node_clock):
        yield node_clock


#: Each wall test runs on the instance's clock of a node bound to wall time
#: and on the machine's clock.
WALL_HANDLES = pytest.mark.parametrize("handle", ["node", "machine"])


class _Domain:
    """A runner bound to the harness's simulated domain, whose ticks the
    test supplies through the harness clock, which returns once the
    instance's clock has read each one."""

    def __init__(self, harness_clock, node_runner):
        self._harness_clock = harness_clock
        self.node_runner = node_runner

    async def tick_at(self, secs: float) -> None:
        """Tick the domain ``secs`` seconds after its first tick."""
        await self._harness_clock.tick(FIRST_TICK_NS + round(secs * SECOND_NS))


@contextlib.asynccontextmanager
async def _domain_node(tmp_path):
    async with await peppy_testing.EphemeralRouter.start() as router:
        harness_clock = await peppy_testing.MockClock.start(
            await router.connect(),
            peppy_testing.STANDALONE_CORE_NODE,
            peppy_testing.MOCK_CLOCK_INSTANCE_ID,
            "consumer",
        )
        try:
            node_runner = await _runner_with_clock(
                router, tmp_path, harness_clock.binding()
            )
            await harness_clock.attach(node_runner)
            yield _Domain(harness_clock, node_runner)
        finally:
            await harness_clock.close()


def _deadline(step) -> float:
    """The grid point or deadline a step stands for, on or after time."""
    return step.at - step.late


async def _cancelled(wait) -> None:
    """Let ``wait`` start, then cancel it and let the cancellation land."""
    await asyncio.sleep(0)
    wait.cancel()
    with pytest.raises(asyncio.CancelledError):
        await wait


@pytest.mark.asyncio
@WALL_HANDLES
async def test_a_wall_clock_reads_the_machine_on_time_monotonic_scale(
    tmp_path, handle
):
    """Under wall time the reading is ``time.monotonic()``'s and has no
    origin, the clock has time at once and never steps back, and its stamps
    are the OS realtime clock's."""
    async with _wall_clock(tmp_path, handle) as node_clock:
        assert isinstance(node_clock, clock.PeppyClock)
        before = time.monotonic()
        reading = node_clock.monotonic()
        after = time.monotonic()
        assert before - WALL_SCALE_MARGIN_S <= reading <= after + WALL_SCALE_MARGIN_S
        assert node_clock.origin() is None
        await asyncio.wait_for(node_clock.started(), DELIVERY_TIMEOUT_S)
        assert node_clock.steps_back() == 0
        assert abs(node_clock.now_ns() - time.time_ns()) <= REALTIME_WINDOW_S * 1e9
        assert abs(node_clock.now() - time.time()) <= REALTIME_WINDOW_S


@pytest.mark.asyncio
@WALL_HANDLES
async def test_a_wall_sleep_resolves_once_the_reading_reaches_its_deadline(
    tmp_path, handle
):
    """A real wait, one period long: a wall sleep runs on the machine's
    clock."""
    async with _wall_clock(tmp_path, handle) as node_clock:
        deadline = node_clock.monotonic() + WALL_PERIOD_S
        await asyncio.wait_for(node_clock.sleep_until(deadline), DELIVERY_TIMEOUT_S)
        assert node_clock.monotonic() >= deadline
        # A deadline already passed resolves at once.
        await asyncio.wait_for(
            node_clock.sleep_until(deadline - 60.0), DELIVERY_TIMEOUT_S
        )


@pytest.mark.asyncio
@WALL_HANDLES
async def test_wall_steps_keep_their_rule(tmp_path, handle):
    """Real waits of a few periods: a wall step happens on the machine's
    clock. Each deadline lies one period after the step before it; a step
    on time stands at its deadline, and a deadline the loop missed gives the
    step after one turn of the event loop, as late as it missed by, and the
    deadlines start again from then. The checks hold whether or not a slow host makes a step
    late."""
    async with _wall_clock(tmp_path, handle) as node_clock:
        before_made = node_clock.monotonic()
        steps = node_clock.steps(WALL_PERIOD_S)
        after_made = node_clock.monotonic()

        first = await asyncio.wait_for(steps.next_step(), DELIVERY_TIMEOUT_S)
        assert (
            before_made + WALL_PERIOD_S - ROUNDING_S
            <= _deadline(first)
            <= after_made + WALL_PERIOD_S + ROUNDING_S
        )
        assert node_clock.monotonic() >= first.at

        # Hold the loop past two deadlines.
        time.sleep(3 * WALL_PERIOD_S)
        before = node_clock.monotonic()
        overrun = await asyncio.wait_for(steps.next_step(), DELIVERY_TIMEOUT_S)
        assert before <= overrun.at <= node_clock.monotonic()
        assert _deadline(overrun) == pytest.approx(
            first.at + WALL_PERIOD_S, abs=ROUNDING_S
        )
        assert overrun.late >= 2 * WALL_PERIOD_S

        again = await asyncio.wait_for(steps.next_step(), DELIVERY_TIMEOUT_S)
        assert _deadline(again) == pytest.approx(
            overrun.at + WALL_PERIOD_S, abs=ROUNDING_S
        )
        assert isinstance(steps, clock.Steps) and isinstance(again, clock.Step)


class _SetMonotonic:
    """The ``time`` module as peppylib's wall clock reads it, with a
    ``monotonic()`` the test sets and a ``sleep`` that moves it."""

    def __init__(self, now_s: float) -> None:
        self.now_s = now_s

    def monotonic(self) -> float:
        return self.now_s

    def sleep(self, seconds: float) -> None:
        self.now_s += seconds


@pytest.mark.asyncio
async def test_a_cancelled_wall_step_moves_nothing(monkeypatch):
    """A wall step whose wait is cancelled moves no deadline, on time or
    late: the next step, asked for past the first deadline, is late from
    that deadline."""
    machine_time = _SetMonotonic(100.0)
    monkeypatch.setattr(clock, "time", machine_time)
    steps = clock.PeppyClock.wall().steps(1.0)
    await _cancelled(asyncio.ensure_future(steps.next_step()))
    machine_time.now_s = 105.0
    await _cancelled(asyncio.ensure_future(steps.next_step()))
    step = await asyncio.wait_for(steps.next_step(), DELIVERY_TIMEOUT_S)
    assert (step.at, step.late) == (105.0, 4.0)


class _OtherTask:
    """Another task of the event loop that counts the turns it gets while
    the ``async with`` block runs. A loop under test awaits its steps in the
    test's own task, so the other task's turns are the steps' own."""

    def __init__(self) -> None:
        self.turns = 0
        self._task: asyncio.Future[None] | None = None

    async def _count(self) -> None:
        while True:
            self.turns += 1
            await asyncio.sleep(0)

    async def __aenter__(self) -> "_OtherTask":
        self._task = asyncio.ensure_future(self._count())
        return self

    async def __aexit__(self, *_exc_info) -> None:
        assert self._task is not None
        self._task.cancel()
        with contextlib.suppress(asyncio.CancelledError):
            await self._task


@pytest.mark.asyncio
async def test_a_wall_loop_whose_body_overruns_still_lets_other_tasks_run(
    monkeypatch,
):
    """A late wall step comes after one turn of the event loop: a loop whose
    body holds the event loop past every deadline still gives another task
    a turn at each step."""
    machine_time = _SetMonotonic(100.0)
    monkeypatch.setattr(clock, "time", machine_time)
    steps = clock.PeppyClock.wall().steps(1.0)
    turns_at_each_step = []
    async with _OtherTask() as other:
        for _ in range(3):
            # The body runs for two periods without awaiting.
            machine_time.now_s += 2.0
            step = await steps.next_step()
            assert step.late > 0.0
            turns_at_each_step.append(other.turns)
    assert turns_at_each_step == [1, 2, 3]


def _late_step_lines(caplog) -> list[str]:
    """The lines peppylib logs of a loop's late steps."""
    return [
        message
        for name, level, message in caplog.record_tuples
        if (name, level) == ("peppylib.clock", logging.WARNING)
    ]


@pytest.mark.asyncio
async def test_late_wall_steps_are_logged_once_a_second_of_the_machines_clock(
    monkeypatch, caplog
):
    """Steps that come late are tallied and logged in one line a second of
    the machine's clock, with their count, the worst lateness and the
    period; the line after it waits a second more."""
    machine_time = _SetMonotonic(100.0)
    monkeypatch.setattr(clock, "time", machine_time)
    steps = clock.PeppyClock.wall().steps(0.25)
    # Two bodies run past their deadlines, by 125 and 62.5 ms.
    for now_s, late_s in ((100.375, 0.125), (100.6875, 0.0625)):
        machine_time.now_s = now_s
        assert (await steps.next_step()).late == late_s
    assert _late_step_lines(caplog) == []

    # The step a second after the steps were made logs the tally, its own
    # lateness included.
    machine_time.now_s = 101.0
    assert (await steps.next_step()).late == 0.0625
    assert _late_step_lines(caplog) == [
        "3 late step(s) of a 250ms loop since the last report (worst 125ms late)"
    ]

    # The tally starts again: a late step, then steps on time, log a second
    # after the line.
    machine_time.now_s = 101.5
    assert (await steps.next_step()).late == 0.25
    machine_time.now_s = 101.75
    assert (await steps.next_step()).late == 0.0
    assert len(_late_step_lines(caplog)) == 1
    machine_time.now_s = 102.0
    assert (await steps.next_step()).late == 0.0
    assert _late_step_lines(caplog)[1:] == [
        "1 late step(s) of a 250ms loop since the last report (worst 250ms late)"
    ]


@pytest.mark.asyncio
async def test_a_wall_loop_on_time_logs_nothing(monkeypatch, caplog):
    machine_time = _SetMonotonic(100.0)
    monkeypatch.setattr(clock, "time", machine_time)
    steps = clock.PeppyClock.wall().steps(0.5)
    for step_index in range(1, 5):
        machine_time.now_s = 100.0 + 0.5 * step_index
        assert (await steps.next_step()).late == 0.0
    assert _late_step_lines(caplog) == []


def test_a_blocking_wall_step_keeps_the_wall_rule_and_logs_its_late_steps(
    monkeypatch, caplog
):
    """A thread's step sleeps on the machine's clock to its deadline; a
    deadline that has passed gives the step at once with its lateness, and
    the deadlines start again from then. Its late steps are logged as an
    awaited step's are."""
    machine_time = _SetMonotonic(100.0)
    monkeypatch.setattr(clock, "time", machine_time)
    steps = clock.PeppyClock.wall().steps(0.25)
    step = steps.next_step_blocking()
    assert (step.at, step.late, machine_time.now_s) == (100.25, 0.0, 100.25)

    # The body runs past the next deadline, at 100.5, by 125 ms.
    machine_time.now_s = 100.625
    step = steps.next_step_blocking()
    assert (step.at, step.late, machine_time.now_s) == (100.625, 0.125, 100.625)
    step = steps.next_step_blocking()
    assert (step.at, step.late, machine_time.now_s) == (100.875, 0.0, 100.875)
    assert _late_step_lines(caplog) == []

    step = steps.next_step_blocking()
    assert (step.at, machine_time.now_s) == (101.125, 101.125)
    assert _late_step_lines(caplog) == [
        "1 late step(s) of a 250ms loop since the last report (worst 125ms late)"
    ]


def test_one_thread_waits_on_blocking_steps(monkeypatch):
    """A second thread that waits on the steps a thread waits on is
    refused; the steps are free again once the first step returns."""
    machine_time = _SetMonotonic(100.0)
    monkeypatch.setattr(clock, "time", machine_time)
    asleep = threading.Event()
    wake = threading.Event()

    def sleep_until_woken(seconds: float) -> None:
        asleep.set()
        wake.wait(DELIVERY_TIMEOUT_S)
        machine_time.now_s += seconds

    monkeypatch.setattr(machine_time, "sleep", sleep_until_woken)
    steps = clock.PeppyClock.wall().steps(0.25)
    first = threading.Thread(target=steps.next_step_blocking)
    first.start()
    assert asleep.wait(DELIVERY_TIMEOUT_S)
    with pytest.raises(RuntimeError, match="next_step_blocking"):
        steps.next_step_blocking()
    wake.set()
    first.join(DELIVERY_TIMEOUT_S)
    assert steps.next_step_blocking().at == 100.5


@pytest.mark.asyncio
async def test_a_domain_refuses_a_blocking_step(tmp_path):
    async with _domain_node(tmp_path) as domain:
        node_clock = await clock.for_node(domain.node_runner)
        with pytest.raises(RuntimeError, match=r"await steps\.next_step\(\)"):
            node_clock.steps(0.5).next_step_blocking()


@pytest.mark.asyncio
@WALL_HANDLES
async def test_a_wall_clock_has_no_ticks(tmp_path, handle):
    """A real wait, one period long: a tick that never comes is only seen
    to stay away for some time."""
    async with _wall_clock(tmp_path, handle) as node_clock:
        with pytest.raises(TimeoutError):
            await asyncio.wait_for(node_clock.next_tick(), WALL_PERIOD_S)


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("period_s", "refusal"),
    [
        (0.0, "longer than zero"),
        (1e-12, "longer than zero"),
        (-1.0, "period_s"),
        (math.nan, "period_s"),
        (math.inf, "period_s"),
    ],
)
async def test_steps_refuse_a_period_that_is_not_finite_and_longer_than_zero(
    tmp_path, period_s, refusal
):
    async with _wall_node(tmp_path) as (_node_runner, node_clock):
        with pytest.raises(ValueError, match=refusal):
            node_clock.steps(period_s)


@pytest.mark.asyncio
async def test_steps_answer_the_period_they_were_made_with_on_every_binding(tmp_path):
    assert clock.PeppyClock.wall().steps(WALL_PERIOD_S).period == WALL_PERIOD_S
    async with _domain_node(tmp_path) as domain:
        node_clock = await clock.for_node(domain.node_runner)
        assert node_clock.steps(0.5).period == 0.5


@pytest.mark.asyncio
@pytest.mark.parametrize("deadline_s", [math.nan, math.inf, -math.inf])
async def test_a_sleep_refuses_a_deadline_that_is_not_finite(tmp_path, deadline_s):
    async with _wall_node(tmp_path) as (_node_runner, node_clock):
        with pytest.raises(ValueError, match="deadline_s"):
            await node_clock.sleep_until(deadline_s)
    async with _domain_node(tmp_path) as domain:
        node_clock = await clock.for_node(domain.node_runner)
        with pytest.raises(ValueError, match="deadline_s"):
            await node_clock.sleep_until(deadline_s)


@pytest.mark.asyncio
async def test_one_task_waits_on_a_handle_and_a_cancelled_wait_frees_it(tmp_path):
    """``next_tick`` and ``next_step`` move a place in time, so a second
    waiter on the same handle is refused while the first waits. A waiter
    whose cancellation was requested has finished, so the next call goes
    through in the same turn of the event loop, and another handle of the
    node waits on its own. Real waits of one period each: the calls that go
    through wait on wall time, which gives neither a tick nor, within the
    period, a step."""
    async with _wall_node(tmp_path) as (node_runner, node_clock):
        steps = node_clock.steps(60.0)
        for start_wait, refusal in (
            (node_clock.next_tick, "next_tick"),
            (steps.next_step, "next_step"),
        ):
            first = asyncio.ensure_future(start_wait())
            await asyncio.sleep(0)
            with pytest.raises(RuntimeError, match=refusal):
                await start_wait()
            first.cancel()
            with pytest.raises(TimeoutError):
                await asyncio.wait_for(start_wait(), WALL_PERIOD_S)
            with pytest.raises(asyncio.CancelledError):
                await first

        other = await clock.for_node(node_runner)
        pending = asyncio.ensure_future(node_clock.next_tick())
        await asyncio.sleep(0)
        with pytest.raises(TimeoutError):
            await asyncio.wait_for(other.next_tick(), WALL_PERIOD_S)
        await _cancelled(pending)


@pytest.mark.asyncio
async def test_a_domain_reads_nothing_and_stands_at_its_origin_before_its_first_tick(
    tmp_path,
):
    async with _domain_node(tmp_path) as domain:
        node_clock = await clock.for_node(domain.node_runner)
        assert node_clock.monotonic() == 0.0
        assert node_clock.origin() == 0.0
        assert node_clock.steps_back() == 0
        for read in (node_clock.now_ns, node_clock.now):
            with pytest.raises(RuntimeError):
                read()
        started = asyncio.ensure_future(node_clock.started())

        await domain.tick_at(0.0)
        await asyncio.wait_for(started, DELIVERY_TIMEOUT_S)
        assert node_clock.now_ns() == FIRST_TICK_NS
        assert node_clock.now() == FIRST_TICK_NS / SECOND_NS
        assert node_clock.monotonic() == 0.0, "the first tick passes no time"

        await domain.tick_at(2.5)
        assert node_clock.monotonic() == 2.5
        assert node_clock.origin() == 0.0, "the origin stays where the reading began"
        assert node_clock.now_ns() == FIRST_TICK_NS + 2_500_000_000


@pytest.mark.asyncio
async def test_a_tick_before_the_tick_before_it_passes_no_time_and_counts_a_step_back(
    tmp_path,
):
    async with _domain_node(tmp_path) as domain:
        node_clock = await clock.for_node(domain.node_runner)
        for secs in (5.0, 7.0, 3.0):
            await domain.tick_at(secs)
        assert node_clock.steps_back() == 1
        assert node_clock.monotonic() == 2.0
        await domain.tick_at(4.0)
        assert node_clock.monotonic() == 3.0


@pytest.mark.asyncio
async def test_a_domain_sleep_resolves_at_the_tick_that_reaches_its_deadline(tmp_path):
    async with _domain_node(tmp_path) as domain:
        node_clock = await clock.for_node(domain.node_runner)
        await domain.tick_at(0.0)
        sleep = asyncio.ensure_future(node_clock.sleep_until(2.0))
        await domain.tick_at(1.0)
        assert not sleep.done()
        await domain.tick_at(2.0)
        await asyncio.wait_for(sleep, DELIVERY_TIMEOUT_S)
        # The origin and anything before it are reached at once.
        await asyncio.wait_for(node_clock.sleep_until(-1.0), DELIVERY_TIMEOUT_S)


@pytest.mark.asyncio
async def test_next_tick_answers_each_tick_the_handle_has_not_seen(tmp_path):
    async with _domain_node(tmp_path) as domain:
        node_clock = await clock.for_node(domain.node_runner)
        await domain.tick_at(1.0)
        assert await asyncio.wait_for(
            node_clock.next_tick(), DELIVERY_TIMEOUT_S
        ) == (FIRST_TICK_NS + SECOND_NS)
        # Two ticks since the last answer: the newest answers.
        await domain.tick_at(2.0)
        await domain.tick_at(3.0)
        assert await asyncio.wait_for(
            node_clock.next_tick(), DELIVERY_TIMEOUT_S
        ) == (FIRST_TICK_NS + 3 * SECOND_NS)
        # A tick that does not move the time is still a tick.
        pending = asyncio.ensure_future(node_clock.next_tick())
        await domain.tick_at(3.0)
        assert await asyncio.wait_for(pending, DELIVERY_TIMEOUT_S) == (
            FIRST_TICK_NS + 3 * SECOND_NS
        )
        # A new handle of a domain that ticked answers its first call at once.
        fresh = await clock.for_node(domain.node_runner)
        assert await asyncio.wait_for(fresh.next_tick(), DELIVERY_TIMEOUT_S) == (
            FIRST_TICK_NS + 3 * SECOND_NS
        )


@pytest.mark.asyncio
async def test_domain_steps_take_the_grid_points_the_ticks_reach(tmp_path):
    """A step's ``at`` is its grid point on ``monotonic()``'s scale; a loop
    more than 100 ms behind takes one step at the reading, with the simulated
    seconds it skipped as ``late``."""
    async with _domain_node(tmp_path) as domain:
        node_clock = await clock.for_node(domain.node_runner)
        await domain.tick_at(0.0)
        steps = node_clock.steps(0.5)
        pending = asyncio.ensure_future(steps.next_step())
        await domain.tick_at(0.5)
        step = await asyncio.wait_for(pending, DELIVERY_TIMEOUT_S)
        assert (step.at, step.late) == (0.5, 0.0)

        await domain.tick_at(1.0)
        await domain.tick_at(1.5)
        step = await asyncio.wait_for(steps.next_step(), DELIVERY_TIMEOUT_S)
        assert (step.at, step.late) == (1.5, 0.5)
        assert repr(step) == "Step(at=1.5, late=0.5)"
        assert isinstance(steps, clock.Steps) and isinstance(step, clock.Step)


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("tick_s", "next_at_s"), [(0.125, 0.1), (0.0, 0.175)], ids=["repeat", "step back"]
)
async def test_a_step_back_drops_the_points_untaken_and_a_repeat_drops_none(
    tmp_path, tick_s, next_at_s
):
    async with _domain_node(tmp_path) as domain:
        node_clock = await clock.for_node(domain.node_runner)
        await domain.tick_at(0.0)
        steps = node_clock.steps(0.05)
        # One tick reaches the points at 0.05 and 0.1.
        await domain.tick_at(0.125)
        step = await asyncio.wait_for(steps.next_step(), DELIVERY_TIMEOUT_S)
        assert (step.at, step.late) == (0.05, 0.0)
        await domain.tick_at(tick_s)
        # One period of simulated time passes.
        await domain.tick_at(tick_s + 0.05)
        step = await asyncio.wait_for(steps.next_step(), DELIVERY_TIMEOUT_S)
        assert (step.at, step.late) == (next_at_s, 0.0)


@pytest.mark.asyncio
async def test_a_domain_loop_logs_the_span_a_step_skips_as_its_lateness(
    tmp_path, monkeypatch, caplog
):
    """A domain step that skips grid points counts as late by the span it
    skipped, logged a second of the machine's clock after the steps were
    made."""
    machine_time = _SetMonotonic(100.0)
    monkeypatch.setattr(clock, "time", machine_time)
    async with _domain_node(tmp_path) as domain:
        node_clock = await clock.for_node(domain.node_runner)
        await domain.tick_at(0.0)
        steps = node_clock.steps(0.5)
        await domain.tick_at(0.5)
        await domain.tick_at(1.0)
        step = await asyncio.wait_for(steps.next_step(), DELIVERY_TIMEOUT_S)
        assert (step.at, step.late) == (1.0, 0.5)
        assert _late_step_lines(caplog) == []

        machine_time.now_s = 101.0
        await domain.tick_at(1.5)
        step = await asyncio.wait_for(steps.next_step(), DELIVERY_TIMEOUT_S)
        assert (step.at, step.late) == (1.5, 0.0)
        assert _late_step_lines(caplog) == [
            "1 late step(s) of a 500ms loop since the last report (worst 500ms late)"
        ]


@pytest.mark.asyncio
async def test_a_domain_loop_behind_its_ticks_still_lets_other_tasks_run(tmp_path):
    """A domain step comes through the native wait, which answers on a turn
    of the event loop: a loop whose every step is due when it asks still
    gives another task a turn at each step."""
    async with _domain_node(tmp_path) as domain:
        node_clock = await clock.for_node(domain.node_runner)
        await domain.tick_at(0.0)
        steps = node_clock.steps(0.05)
        # One tick reaches the loop's next three points.
        await domain.tick_at(0.15)
        turns_at_each_step = []
        async with _OtherTask() as other:
            for _ in range(3):
                await asyncio.wait_for(steps.next_step(), DELIVERY_TIMEOUT_S)
                turns_at_each_step.append(other.turns)
        assert all(
            before < after
            for before, after in zip([0, *turns_at_each_step], turns_at_each_step)
        ), turns_at_each_step


def _pending():
    """A future of the running loop that nothing resolves but the test."""
    return asyncio.get_running_loop().create_future()


def _done(result):
    """A future of the running loop, done with ``result``."""
    future = _pending()
    future.set_result(result)
    return future


@pytest.mark.asyncio
async def test_a_wall_timeout_at_answers_what_comes_first(monkeypatch):
    """On a ``monotonic()`` the test sets: work that completes before the
    deadline answers its result; a deadline that comes first cancels the
    work and raises ``TimeoutError``; a result already there when the
    deadline comes wins."""
    machine_time = _SetMonotonic(100.0)
    monkeypatch.setattr(clock, "time", machine_time)
    wall = clock.PeppyClock.wall()

    pending = _pending()
    first = asyncio.ensure_future(wall.timeout_at(200.0, pending))
    await asyncio.sleep(0)
    pending.set_result(7)
    assert await asyncio.wait_for(first, DELIVERY_TIMEOUT_S) == 7

    never = _pending()
    with pytest.raises(TimeoutError):
        await asyncio.wait_for(wall.timeout_at(100.0, never), DELIVERY_TIMEOUT_S)
    assert never.cancelled()

    async def done_as_the_deadline_comes():
        # Completes in the turn of the event loop that the deadline does.
        await asyncio.sleep(0)
        return 9

    assert await wall.timeout_at(100.0, done_as_the_deadline_comes()) == 9

    never = _pending()
    with pytest.raises(ValueError, match="deadline_s"):
        await wall.timeout_at(math.nan, never)
    assert never.cancelled()


@pytest.mark.asyncio
async def test_a_domain_timeout_at_answers_what_comes_first(tmp_path):
    """On a domain's ticks: work that completes before the deadline answers
    its result; the tick that reaches the deadline first cancels the work
    and raises ``TimeoutError``; a result already there when the deadline
    comes wins."""
    async with _domain_node(tmp_path) as domain:
        node_clock = await clock.for_node(domain.node_runner)
        await domain.tick_at(0.0)

        pending = _pending()
        first = asyncio.ensure_future(node_clock.timeout_at(1.0, pending))
        await asyncio.sleep(0)
        pending.set_result(3)
        assert await asyncio.wait_for(first, DELIVERY_TIMEOUT_S) == 3

        never = _pending()
        timing_out = asyncio.ensure_future(node_clock.timeout_at(1.0, never))
        await asyncio.sleep(0)
        await domain.tick_at(1.0)
        with pytest.raises(TimeoutError):
            await asyncio.wait_for(timing_out, DELIVERY_TIMEOUT_S)
        assert never.cancelled()

        assert await asyncio.wait_for(
            node_clock.timeout_at(1.0, _done(9)), DELIVERY_TIMEOUT_S
        ) == 9


async def _cancel_then_take(waiter, take_again):
    """Cancel ``waiter`` and answer what it took: its own result when it had
    returned it already, else what the next call takes."""
    if not waiter.cancel():
        return waiter.result()
    with pytest.raises(asyncio.CancelledError):
        await waiter
    return await asyncio.wait_for(take_again(), DELIVERY_TIMEOUT_S)


@pytest.mark.asyncio
async def test_a_cancelled_domain_step_goes_to_the_next_call(tmp_path):
    """A cancel reaches the native wait a moment after its waiter, and the
    tick that lands in that moment moves the grid: the step it gives goes to
    the next call."""
    async with _domain_node(tmp_path) as domain:
        node_clock = await clock.for_node(domain.node_runner)
        await domain.tick_at(0.0)
        steps = node_clock.steps(0.5)
        waiter = asyncio.ensure_future(steps.next_step())
        await asyncio.sleep(0)
        await domain.tick_at(0.5)
        step = await _cancel_then_take(waiter, steps.next_step)
        assert (step.at, step.late) == (0.5, 0.0)


@pytest.mark.asyncio
async def test_a_cancelled_domain_next_tick_goes_to_the_next_call(tmp_path):
    """A cancel reaches the native wait a moment after its waiter, and the
    tick that lands in that moment moves the handle's place: the tick goes
    to the next call."""
    async with _domain_node(tmp_path) as domain:
        node_clock = await clock.for_node(domain.node_runner)
        await domain.tick_at(0.0)
        assert await asyncio.wait_for(node_clock.next_tick(), DELIVERY_TIMEOUT_S) == (
            FIRST_TICK_NS
        )
        waiter = asyncio.ensure_future(node_clock.next_tick())
        await asyncio.sleep(0)
        await domain.tick_at(1.0)
        tick = await _cancel_then_take(waiter, node_clock.next_tick)
        assert tick == FIRST_TICK_NS + SECOND_NS


@pytest.mark.asyncio
async def test_a_publishers_waits_resolve_as_it_commits(tmp_path):
    """The instance that supplies its domain reads what it committed: its
    reading moves, and its waits resolve, on its own publish."""
    async with await peppy_testing.EphemeralRouter.start() as router:
        binding = clock.ClockBinding.publisher(DOMAIN, CORE_NODE, 1)
        node_runner = await _runner_with_clock(router, tmp_path, binding)
        publisher = await clock.ClockPublisher.for_node(node_runner)
        node_clock = await clock.for_node(node_runner)
        await publisher.publish(FIRST_TICK_NS)
        sleep = asyncio.ensure_future(node_clock.sleep_until(1.0))
        await publisher.publish(FIRST_TICK_NS + SECOND_NS)
        await asyncio.wait_for(sleep, DELIVERY_TIMEOUT_S)
        assert node_clock.monotonic() == 1.0
