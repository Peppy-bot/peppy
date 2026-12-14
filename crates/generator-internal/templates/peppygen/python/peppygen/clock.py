"""Pre-bound clock for the generated peppygen module.

Wraps :func:`peppylib.clock.for_node`: ``init`` answers the instance's
clock and binds the module's ``now_ns`` and ``now`` to it, so code that only
stamps messages reads the time with a single call::

    clock = await peppygen.clock.init(node_runner)
    t = peppygen.clock.now()
    steps = clock.steps(period_s)

``init`` must run before any ``now_ns`` or ``now`` call. Each call answers a
clock of its own on the node's one clock and binds the module to that node,
so it is safe to call from both top-level setup and the helpers that need a
clock. Initializing a different node rebinds, which is how consecutive
test-harness boots in one process each read their own clock; the harness
serializes boots, so a rebind never races a live node.

``init`` reads whichever clock the instance is bound to. A wall instance
reads its machine's clock: its monotonic reading is ``time.monotonic()``,
and it sleeps and steps on asyncio's timers. A consumer of a simulated
domain reads the ticks its node's one subscription to that domain delivers,
so the first ``now_ns`` after a tick is delivered returns immediately. The
instance publishing a domain reads back the instant it last committed.
"""

import asyncio
import contextlib
import math
import time
from typing import Iterator, Optional

import peppylib


class _OneWait:
    """The one task that waits on a place in time. A second waiter is
    refused while the first waits; a waiter whose cancellation was requested
    has finished."""

    def __init__(self, refusal: str) -> None:
        self._refusal = refusal
        self._task: Optional[asyncio.Task] = None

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


class _WallSteps:
    """The steps of a wall loop, by ``control_core``'s ``Pacer`` rule, as
    :class:`peppylib.clock.Steps` takes them under wall time: the deadlines
    lie one period apart from one period after the steps were made. A step
    on time comes at its deadline, with ``at`` the deadline and ``late``
    zero. A deadline that has passed when the loop asks gives the step at
    once, with ``at`` now and ``late`` how far past, and the deadlines start
    again from now. A cancelled ``next_step`` moves nothing."""

    def __init__(self, period_s: float) -> None:
        self._period_s = period_s
        self._last_s = time.monotonic()
        self._wait = _OneWait(
            "another task waits on these steps' next_step; each loop takes steps "
            "of its own from clock.steps(period_s)"
        )

    async def next_step(self) -> "peppylib.clock.Step":
        with self._wait.waiting():
            deadline_s = self._last_s + self._period_s
            now_s = time.monotonic()
            if deadline_s < now_s:
                self._last_s = now_s
                return peppylib.clock.Step(now_s, now_s - deadline_s)
            await _sleep_until(deadline_s)
            self._last_s = deadline_s
            return peppylib.clock.Step(deadline_s, 0.0)


class Clock:
    """The instance's clock: the methods of
    :class:`peppylib.clock.PeppyClock`, whose ``monotonic``, ``sleep_until``
    and ``steps`` run on ``time.monotonic()`` and asyncio's timers under
    wall time."""

    def __init__(self, handle: "peppylib.clock.PeppyClock") -> None:
        self._handle = handle
        self._wall = handle.origin() is None

    def now_ns(self) -> int:
        return self._handle.now_ns()

    def now(self) -> float:
        return self._handle.now()

    def origin(self) -> Optional[float]:
        return self._handle.origin()

    def monotonic(self) -> float:
        if self._wall:
            return time.monotonic()
        return self._handle.monotonic()

    async def sleep_until(self, deadline_s: float) -> None:
        if not self._wall:
            await self._handle.sleep_until(deadline_s)
            return
        if not math.isfinite(deadline_s):
            raise ValueError(
                f"deadline_s must be a finite number of seconds, got {deadline_s}"
            )
        await _sleep_until(deadline_s)

    async def started(self) -> None:
        await self._handle.started()

    def steps_back(self) -> int:
        return self._handle.steps_back()

    async def next_tick(self) -> int:
        return await self._handle.next_tick()

    def steps(self, period_s: float):
        # The handle parses the period, under either binding.
        steps = self._handle.steps(period_s)
        if self._wall:
            return _WallSteps(period_s)
        return steps


#: The clock ``now_ns`` and ``now`` read: the one the newest ``init`` bound.
_clock: Optional[Clock] = None


async def init(node_runner: "peppylib.NodeRunner") -> Clock:
    """Answer a clock of ``node_runner``'s instance and bind ``now_ns`` and
    ``now`` to it."""
    global _clock
    _clock = Clock(await peppylib.clock.for_node(node_runner))
    return _clock


def _bound() -> Clock:
    if _clock is None:
        raise RuntimeError(
            "await peppygen.clock.init(node_runner) must run before now_ns and now"
        )
    return _clock


def now_ns() -> int:
    """Read the current time in nanoseconds since the Unix epoch, on the
    clock this instance is bound to.

    Raises ``RuntimeError`` when ``init`` has not run, when a consumer has
    seen no tick of its domain, and when a publisher has committed no
    instant.
    """
    return _bound().now_ns()


def now() -> float:
    """Read the current time in seconds since the Unix epoch, the type a
    message's ``time`` field carries, on the clock this instance is bound
    to. Raises as ``now_ns`` does."""
    return _bound().now()
