"""Clock helpers: align a node's notion of time with the core node.

This module is the Python face of `peppylib::clock`. It exposes the one-shot
NTP-style `synchronize`, the long-lived `subscribe` to the periodic ``clock``
topic, `for_node` (which builds a `PeppyClock` that reads the daemon-resolved
time, reads the monotonic time behavior times itself on, waits on it and
paces a loop's `Steps`, without caring whether the node runs in wall or sim
mode), and `ClockPublisher` (the instance that supplies one simulated clock
domain), plus the clock wire/value types. ``ClockPublisher.for_node`` returns ``None``
on a node whose deployment did not name it a domain's publisher, so holding a
publisher is the same fact as being one.
"""

from __future__ import annotations

import asyncio
import contextlib
import logging
import math
import threading
import time
from collections.abc import Awaitable, Callable, Iterator
from typing import Generic, TypeVar

from ._peppylib.core_node import (  # type: ignore[import-not-found]
    ClockBinding,
    ClockPublisher,
    ClockRequest,
    ClockResponse,
    ClockSubscription,
    ClockSync,
    ClockTick,
    Step,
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


def _sleep_blocking_until(deadline_s: float) -> None:
    """Sleep the calling thread until ``time.monotonic()`` reaches
    ``deadline_s``."""
    while (remaining_s := deadline_s - time.monotonic()) > 0.0:
        time.sleep(remaining_s)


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
    """A wall loop's steps: deadlines one period apart from one period after
    the steps were made. A step on time comes at its deadline, with ``at``
    the deadline and ``late`` zero. A deadline that has passed when the loop
    asks gives the step at once, to a task after one turn of the event loop,
    with ``at`` the time the loop asked and ``late`` how far past, and the
    deadlines start again from then. The deadlines move only when a step is
    returned."""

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
        _sleep_blocking_until(step.at)
        self._last_s = step.at
        return step


class _DomainSteps:
    """A domain loop's steps, through the native steps: each call takes the
    next point of the grid the newest tick reached, and the step a
    cancelled call took goes to the next call."""

    def __init__(self, native_next_step: Callable[[], Awaitable[Step]]) -> None:
        self.next_step: Callable[[], Awaitable[Step]] = _Held(native_next_step)

    def next_step_blocking(self) -> Step:
        raise RuntimeError(
            "the steps of a simulated domain come at its ticks, in the node's event "
            "loop: await steps.next_step() there, or pace a thread on the machine's "
            "clock with PeppyClock.wall().steps(period_s).next_step_blocking()"
        )


class _LateSteps:
    """The late steps of a loop that steps every ``period_s``: how many came
    past their point since the last report and the worst lateness among
    them, logged as one warning at most once every
    ``_LATE_STEPS_REPORT_PERIOD_S`` of the machine's clock, the first one
    report period after the steps were made."""

    def __init__(self, period_s: float) -> None:
        self._period_s = period_s
        self._count = 0
        self._worst_s = 0.0
        self._reported_at_s = time.monotonic()

    def record(self, late_s: float) -> None:
        """Tally a step ``late_s`` past its point, nothing for a step on time,
        then log the tally when a report is due. A report starts the tally
        again."""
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
    """Wall time, read and waited on in Python: the OS realtime clock for
    stamps, ``time.monotonic()`` for behavior, asyncio's timers for waits."""

    def now_ns(self) -> int:
        return time.time_ns()

    def now(self) -> float:
        return time.time()

    def monotonic(self) -> float:
        return time.monotonic()

    def origin(self) -> None:
        return None

    async def sleep_until(self, deadline_s: float) -> None:
        if not math.isfinite(deadline_s):
            raise ValueError(
                f"deadline_s must be a finite number of seconds, got {deadline_s}"
            )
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
    """A simulated domain's clock, read and waited on through the native
    ``_DomainClock``; its next tick and its loops' next steps are
    :class:`_Held`."""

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
    """The steps of a loop that runs every period on a :class:`PeppyClock`'s
    ``monotonic()``, from :meth:`PeppyClock.steps`. Mirrors
    ``peppylib::clock::Steps``.

    Under wall time the deadlines lie one period apart from one period after
    the steps were made, on ``time.monotonic()`` and asyncio's timers. A step
    on time comes at its deadline, with ``at`` the deadline and ``late``
    zero; a deadline that has passed when the loop asks gives the step after
    one turn of the event loop, so the node's other tasks run while the loop
    overruns, with ``at`` the time the loop asked and ``late`` how far past,
    and the deadlines start again from then. In a simulated domain each call
    takes the next point of the grid the newest tick reached, and a loop
    that runs behind its ticks still lets the node's other tasks run.

    A cancelled ``next_step`` loses no step: under wall time it moves
    nothing, and in a domain the step it took goes to the next call. One
    task at a time waits on it; a second task that waits raises
    ``RuntimeError``.

    The steps report their late steps themselves: a step with a ``late``
    above zero counts toward one warning of the ``peppylib.clock`` logger,
    logged at most once a second of the machine's clock, the first a second
    after the steps were made, with how many steps came late since the last
    warning, the worst lateness among them and the period.
    """

    def __init__(self, period_s: float, steps: _WallSteps | _DomainSteps) -> None:
        self._period_s = period_s
        self._steps = steps
        self._late_steps = _LateSteps(period_s)
        self._wait = _OneWait(
            "another task waits on these steps' next_step; each loop takes steps "
            "of its own from clock.steps(period_s)"
        )
        self._blocking_wait = threading.Lock()

    @property
    def period(self) -> float:
        """The period the loop steps on, in seconds."""
        return self._period_s

    async def next_step(self) -> Step:
        """Wait for the loop's next step."""
        with self._wait.waiting():
            step = await self._steps.next_step()
        self._late_steps.record(step.late)
        return step

    def next_step_blocking(self) -> Step:
        """Block the calling thread until the loop's next step, on the
        machine's clock: the steps of :meth:`PeppyClock.wall`, which a
        thread that paces blocking I/O takes. A step on time comes at its
        deadline; a deadline that has passed gives the step at once with
        its lateness, and the deadlines start again from then. One thread at
        a time waits on it; a second thread that waits raises
        ``RuntimeError``. The steps of a simulated domain come at its ticks
        through the async :meth:`next_step`, and raise ``RuntimeError``
        here."""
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
    """The instance's clock. Mirrors ``peppylib::clock::PeppyClock``: the
    time to stamp a message with, the monotonic reading behavior times
    itself on, in seconds, and the waits on that reading. Every handle of a
    node reads the instance's clock.

    Under wall time ``now`` and ``now_ns`` read the OS realtime clock,
    ``monotonic()`` is ``time.monotonic()``, and the waits run on asyncio's
    timers. Bound to a simulated domain, ``now`` and ``now_ns`` read the
    newest tick and raise ``RuntimeError`` before the first, ``monotonic()``
    counts the simulated seconds passed since the first tick, ``0.0``
    before it, and a wait resolves at a tick.

    ``next_tick`` moves this handle's place in the ticks, so one task at a
    time waits on it; a second task that waits raises ``RuntimeError`` and
    takes a handle of its own from :func:`for_node` or
    ``peppygen.clock.init``.
    """

    def __init__(self, source: _WallTime | _Domain) -> None:
        self._source = source
        self._next_tick_wait = _OneWait(
            "another task waits on this clock's next_tick; each task takes a clock "
            "of its own from peppygen.clock.init(node_runner)"
        )

    @classmethod
    def wall(cls) -> PeppyClock:
        """A handle on the machine's clock with every method of the
        instance's clock: a node times its transport and compute bounds and
        steps its device and UI loops on it, and its behavior on the
        instance's clock, which :func:`for_node` gives it."""
        return cls(_WallTime())

    def now_ns(self) -> int:
        """The current time in nanoseconds since the Unix epoch."""
        return self._source.now_ns()

    def now(self) -> float:
        """The current time in seconds since the Unix epoch, the type a
        message's ``time`` field carries."""
        return self._source.now()

    def monotonic(self) -> float:
        """The monotonic reading in seconds. It never runs backwards."""
        return self._source.monotonic()

    def origin(self) -> float | None:
        """The ``monotonic()`` reading of a simulated domain before its first
        tick, which is ``0.0``: a domain's reading counts the simulated
        seconds after it. ``None`` under wall time, so ``origin() is not
        None`` tells a handle on a simulated domain from one on wall time."""
        return self._source.origin()

    async def sleep_until(self, deadline_s: float) -> None:
        """Wait until ``monotonic()`` reaches ``deadline_s``; in a domain, at
        the first tick that brings it within a microsecond. Raises
        ``ValueError`` on a deadline that is not finite."""
        await self._source.sleep_until(deadline_s)

    async def timeout_at(self, deadline_s: float, awaitable: Awaitable[_T]) -> _T:
        """Await ``awaitable`` until ``monotonic()`` reaches ``deadline_s``, as
        ``sleep_until`` reaches it. Answers its result when it completes
        first, a result already there when the deadline comes included;
        else cancels it and raises ``TimeoutError``. Raises ``ValueError`` on
        a deadline that is not finite."""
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
        """Wait until the clock has time to give: at once under wall time and
        in a domain that has ticked, else at the domain's first tick."""
        await self._source.started()

    def steps_back(self) -> int:
        """How many ticks so far came before the tick before them: ``0``
        under wall time."""
        return self._source.steps_back()

    async def next_tick(self) -> int:
        """Wait for the domain's next tick and answer its time in
        nanoseconds, whether or not it moved the time. A tick that landed
        since this handle last answered answers at once, with the newest
        tick, and the tick a cancelled call took goes to the next call. Pends
        under wall time, which has no ticks."""
        with self._next_tick_wait.waiting():
            return await self._source.next_tick()

    def steps(self, period_s: float) -> Steps:
        """The steps of a loop that runs every ``period_s`` seconds on this
        clock. Raises ``ValueError`` on a period that is not a finite number
        of seconds longer than zero."""
        step_period_s = _step_period(period_s)
        return Steps(step_period_s, self._source.steps(step_period_s))


async def for_node(node_runner: NodeRunner) -> PeppyClock:
    """The clock of ``node_runner``'s instance, reading whichever clock its
    deployment bound it to. A consumer's first call starts the node's one
    feed of its domain's ticks; ticks that stop reaching the running node
    end it with a failure, which ``NodeBuilder.run`` raises as a
    ``RuntimeError``."""
    domain = await _domain_clock_for_node(node_runner)
    return PeppyClock.wall() if domain is None else PeppyClock(_Domain(domain))
