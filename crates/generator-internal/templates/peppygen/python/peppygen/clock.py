"""Pre-bound clock for the generated peppygen module.

Wraps :func:`peppylib.clock.for_node`: ``init`` answers the instance's
clock and binds the module's ``now_ns`` and ``now`` to it, so code that only
stamps messages reads the time with a single call::

    clock = await peppygen.clock.init(node_runner)
    t = peppygen.clock.now()
    steps = clock.steps(period_s)

``init`` must run before any ``now_ns`` or ``now`` call, and each call answers
a clock of its own. Initializing a different node rebinds the module. The
rules of the clock: https://docs.peppy.bot/advanced_guides/system_clock/
"""

from typing import Optional

import peppylib
from peppylib.clock import PeppyClock, Step, Steps

__all__ = ["PeppyClock", "Step", "Steps", "init", "now", "now_ns"]

#: The clock ``now_ns`` and ``now`` read: the one the newest ``init`` bound.
_clock: Optional[PeppyClock] = None


async def init(node_runner: "peppylib.NodeRunner") -> PeppyClock:
    """Answer a clock of ``node_runner``'s instance and bind ``now_ns`` and
    ``now`` to it."""
    global _clock
    _clock = await peppylib.clock.for_node(node_runner)
    return _clock


def _bound() -> PeppyClock:
    if _clock is None:
        raise RuntimeError(
            "await peppygen.clock.init(node_runner) must run before now_ns and now"
        )
    return _clock


def now_ns() -> int:
    """The current time in nanoseconds since the Unix epoch. Raises
    ``RuntimeError`` before a simulated domain's first tick."""
    return _bound().now_ns()


def now() -> float:
    """``now_ns`` in seconds, the type of a message's ``time`` field."""
    return _bound().now()
