"""Clock helpers: align a node's notion of time with the core node.

This module is the Python face of `peppylib::clock`. It exposes the one-shot
NTP-style `synchronize`, the long-lived `subscribe` to the periodic ``clock``
topic, `for_node` (which builds the instance's `PeppyClock`), and
`ClockPublisher` (the instance that supplies one simulated clock domain), plus
the clock wire/value types. ``ClockPublisher.for_node`` returns ``None`` on a
node whose deployment did not name it a domain's publisher, so holding a
publisher is the same fact as being one.

The rules of every read, wait and step under wall time and in a simulated
domain: https://docs.peppy.bot/advanced_guides/system_clock/
"""

from __future__ import annotations

import asyncio
import contextlib
import logging
import math
import threading
import time
from collections.abc import Awaitable, Callable, Iterator
from typing import Generic, NamedTuple, TypeVar

from ._peppylib.core_node import (  # type: ignore[import-not-found]
    ClockBinding,
    ClockPublisher,
    ClockRequest,
    ClockResponse,
    ClockSubscription,
    ClockSync,
    ClockTick,
    _DomainClock,
    synchronize,
)
from ._peppylib.core_node import domain_clock_for_node as _domain_clock_for_node
from ._peppylib.core_node import step_period as _step_period
from ._peppylib.core_node import subscribe_clock as subscribe
from .runtime import NodeRunner

_T = TypeVar("_T")

#: How often, in seconds of the machine's clock, a loop's late steps are
#: reported.
_LATE_STEPS_REPORT_PERIOD_S = 1.0

_log = logging.getLogger(__name__)

__all__ = [
    "ClockBinding",
    "ClockPublisher",
    "ClockRequest",
    "ClockResponse",
    "ClockSubscription",
    "ClockSync",
    "ClockTick",
    "PeppyClock",
    "Step",
    "Steps",
    "for_node",
    "subscribe",
    "synchronize",
]


class Step(NamedTuple):
    """One step of a loop. Mirrors ``peppylib::clock::Step``: ``at`` is the
    time the step stands for, in seconds on its clock's ``monotonic()``
    scale, and ``late`` how far past its point the loop took it, in seconds."""

    at: float
    late: float


class _OneWait:
    """The one task that waits on a place in time. A second waiter is
    refused while the first waits; a waiter whose cancellation was requested
    has finished."""

    def __init__(self, refusal: str) -> None:
        self._refusal = refusal
        self._task: asyncio.Task[object] | None = None

    @contextlib.contextmanager
    def waiting(self) -> Iterator[None]:
        task = self._task
        if task is not None and not task.done() and not task.cancelling():
            raise RuntimeError(self._refusal)
        self._task = asyncio.current_task()
        try:
            yield
        finally:
            if self._task is asyncio.current_task():
                self._task = None


async def _sleep_until(deadline_s: float) -> None:
    """Sleep on asyncio's timers until ``time.monotonic()`` reaches
    ``deadline_s``."""
    while (remaining_s := deadline_s - time.monotonic()) > 0.0:
        await asyncio.sleep(remaining_s)


class _Held(Generic[_T]):
    """A native wait that moves a place in time: the next tick of a handle,
    the next step of a loop. A cancel reaches the native wait a moment after
    its waiter is cancelled, and a tick in that moment moves the place, so a
    cancelled waiter leaves the wait in flight and the next call takes its
    result."""

    def __init__(self, start: Callable[[], Awaitable[_T]]) -> None:
        self._start = start
        self._pending: asyncio.Future[_T] | None = None

    async def __call__(self) -> _T:
        pending = self._pending
        if pending is None:
            pending = self._pending = asyncio.ensure_future(self._start())
        try:
            result = await asyncio.shield(pending)
        except asyncio.CancelledError:
            # A cancelled waiter leaves the wait in flight; a wait cancelled
            # itself is over.
            if pending.cancelled():
                self._pending = None
            raise
        except BaseException:
            self._pending = None
            raise
        self._pending = None
        return result


class _WallSteps:
    """A wall loop's steps. The deadlines move only when a step is returned."""

    def __init__(self, period_s: float) -> None:
        self._period_s = period_s
        self._last_s = time.monotonic()

    def _due(self) -> Step:
        """The next step as of now: at its deadline, or now with its
        lateness once the deadline has passed."""
        deadline_s = self._last_s + self._period_s
        now_s = time.monotonic()
        if deadline_s < now_s:
            return Step(now_s, now_s - deadline_s)
        return Step(deadline_s, 0.0)

    async def next_step(self) -> Step:
        step = self._due()
        if step.late > 0.0:
            # The turn lets the node's other tasks run while the loop's body
            # overruns its period.
            await asyncio.sleep(0)
        else:
            await _sleep_until(step.at)
        self._last_s = step.at
        return step

    def next_step_blocking(self) -> Step:
        step = self._due()
        # A late step stands at the time the loop asked, which has passed.
        time.sleep(max(0.0, step.at - time.monotonic()))
        self._last_s = step.at
        return step


class _DomainSteps:
    """A domain loop's steps, through the native steps."""

    def __init__(
        self, native_next_step: Callable[[], Awaitable[tuple[float, float]]]
    ) -> None:
        self._native_next_step = _Held(native_next_step)

    async def next_step(self) -> Step:
        return Step(*await self._native_next_step())

    def next_step_blocking(self) -> Step:
        raise RuntimeError(
            "the steps of a simulated domain come at its ticks, in the node's event "
            "loop: await steps.next_step() there, or pace a thread on the machine's "
            "clock with PeppyClock.wall().steps(period_s).next_step_blocking()"
        )


class _LateSteps:
    """The late steps of a loop since their last report."""

    def __init__(self, period_s: float) -> None:
        self._period_s = period_s
        self._count = 0
        self._worst_s = 0.0
        self._reported_at_s = time.monotonic()

    def record(self, late_s: float) -> None:
        """Count a step taken ``late_s`` late, and log the count, which then
        starts again, when a report is due."""
        if late_s > 0.0:
            self._count += 1
            self._worst_s = max(self._worst_s, late_s)
        now_s = time.monotonic()
        if (
            self._count == 0
            or now_s - self._reported_at_s < _LATE_STEPS_REPORT_PERIOD_S
        ):
            return
        self._reported_at_s = now_s
        _log.warning(
            "%d late step(s) of a %gms loop since the last report (worst %gms late)",
            self._count,
            self._period_s * 1e3,
            self._worst_s * 1e3,
        )
        self._count = 0
        self._worst_s = 0.0


class _WallTime:
    """Wall time, read and waited on in Python."""

    def now_ns(self) -> int:
        return time.time_ns()

    def now(self) -> float:
        return time.time()

    def monotonic(self) -> float:
        return time.monotonic()

    def origin(self) -> None:
        return None

    async def sleep_until(self, deadline_s: float) -> None:
        await _sleep_until(deadline_s)

    async def started(self) -> None:
        return None

    def steps_back(self) -> int:
        return 0

    async def next_tick(self) -> int:
        # Wall time has no ticks: this future never resolves.
        return await asyncio.get_running_loop().create_future()

    def steps(self, period_s: float) -> _WallSteps:
        return _WallSteps(period_s)


class _Domain:
    """A simulated domain's clock, through the native ``_DomainClock``."""

    def __init__(self, native: _DomainClock) -> None:
        self._native = native
        self.next_tick: Callable[[], Awaitable[int]] = _Held(native.next_tick)

    def now_ns(self) -> int:
        return self._native.now_ns()

    def now(self) -> float:
        return self._native.now()

    def monotonic(self) -> float:
        return self._native.monotonic()

    def origin(self) -> float:
        # The binding reads a domain's instants as seconds after its origin.
        return 0.0

    async def sleep_until(self, deadline_s: float) -> None:
        await self._native.sleep_until(deadline_s)

    async def started(self) -> None:
        await self._native.started()

    def steps_back(self) -> int:
        return self._native.steps_back()

    def steps(self, period_s: float) -> _DomainSteps:
        return _DomainSteps(self._native.steps(period_s).next_step)


class Steps:
    """The steps of a loop that runs every period, from
    :meth:`PeppyClock.steps`. They log the loop's late steps, at most once a
    second of the machine's clock."""

    def __init__(self, period_s: float, steps: _WallSteps | _DomainSteps) -> None:
        self._steps = steps
        self._late_steps = _LateSteps(period_s)
        self._wait = _OneWait(
            "another task waits on these steps' next_step; each loop takes steps "
            "of its own from clock.steps(period_s)"
        )
        self._blocking_wait = threading.Lock()

    async def next_step(self) -> Step:
        """Wait for the loop's next step. A cancelled wait loses no step."""
        with self._wait.waiting():
            step = await self._steps.next_step()
        self._late_steps.record(step.late)
        return step

    def next_step_blocking(self) -> Step:
        """Block the calling thread until the next step of a loop on
        :meth:`PeppyClock.wall`, such as one that paces blocking I/O."""
        if not self._blocking_wait.acquire(blocking=False):
            raise RuntimeError(
                "another thread waits on these steps' next_step_blocking; each "
                "thread takes steps of its own from PeppyClock.wall().steps(period_s)"
            )
        try:
            step = self._steps.next_step_blocking()
        finally:
            self._blocking_wait.release()
        self._late_steps.record(step.late)
        return step


class PeppyClock:
    """A handle on the instance's clock, from :func:`for_node`: the time to
    stamp a message with, the monotonic reading behavior times itself on, and
    the waits on that reading. Mirrors ``peppylib::clock::PeppyClock``."""

    def __init__(self, source: _WallTime | _Domain) -> None:
        self._source = source
        self._next_tick_wait = _OneWait(
            "another task waits on this clock's next_tick; each task takes a clock "
            "of its own from peppygen.clock.init(node_runner)"
        )

    @classmethod
    def wall(cls) -> PeppyClock:
        """A handle on the machine's clock: for bounds on transport and
        compute, and for the loops of a device or a UI."""
        return cls(_WallTime())

    def now_ns(self) -> int:
        """The current time in nanoseconds since the Unix epoch. Raises
        ``RuntimeError`` before a domain's first tick, as ``now`` does."""
        return self._source.now_ns()

    def now(self) -> float:
        """``now_ns`` in seconds, the type of a message's ``time`` field."""
        return self._source.now()

    def monotonic(self) -> float:
        """The reading behavior times itself on, in seconds. It never runs
        backwards."""
        return self._source.monotonic()

    def origin(self) -> float | None:
        """The ``monotonic()`` reading of a simulated domain before its first
        tick, ``0.0``, or ``None`` under wall time."""
        return self._source.origin()

    async def sleep_until(self, deadline_s: float) -> None:
        """Wait until ``monotonic()`` reaches ``deadline_s``. Raises
        ``ValueError`` on a deadline that is not finite."""
        if not math.isfinite(deadline_s):
            raise ValueError(
                f"deadline_s must be a finite number of seconds, got {deadline_s}"
            )
        await self._source.sleep_until(deadline_s)

    async def timeout_at(self, deadline_s: float, awaitable: Awaitable[_T]) -> _T:
        """The result of ``awaitable``, or ``TimeoutError`` and a cancel of it
        when ``monotonic()`` reaches ``deadline_s`` first."""
        work = asyncio.ensure_future(awaitable)
        deadline = asyncio.ensure_future(self.sleep_until(deadline_s))
        try:
            await asyncio.wait((work, deadline), return_when=asyncio.FIRST_COMPLETED)
            if not work.done():
                # Raises the ValueError of a deadline that is not finite.
                deadline.result()
                work.cancel()
                await asyncio.wait((work,))
        finally:
            deadline.cancel()
            work.cancel()
        if work.cancelled():
            raise TimeoutError(f"monotonic() reached the deadline {deadline_s} first")
        return work.result()

    async def started(self) -> None:
        """Wait until the clock has time to give: a domain's first tick."""
        await self._source.started()

    def steps_back(self) -> int:
        """How many ticks so far came before the tick before them."""
        return self._source.steps_back()

    async def next_tick(self) -> int:
        """Wait for a tick this handle has not answered and answer the newest
        tick's time in nanoseconds. Pends under wall time, which has no
        ticks."""
        with self._next_tick_wait.waiting():
            return await self._source.next_tick()

    def steps(self, period_s: float) -> Steps:
        """The steps of a loop that runs every ``period_s`` seconds on this
        clock. Raises ``ValueError`` on a period that is not a finite number
        of seconds longer than zero."""
        step_period_s = _step_period(period_s)
        return Steps(step_period_s, self._source.steps(step_period_s))


async def for_node(node_runner: NodeRunner) -> PeppyClock:
    """The clock the deployment of ``node_runner`` bound it to."""
    domain = await _domain_clock_for_node(node_runner)
    return PeppyClock.wall() if domain is None else PeppyClock(_Domain(domain))
