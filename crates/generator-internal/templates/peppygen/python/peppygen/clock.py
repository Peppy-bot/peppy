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
reads its machine's clock. A consumer of a simulated domain reads the ticks
its node's one subscription to that domain delivers, so the first
``now_ns`` after a tick is delivered returns immediately. The instance
publishing a domain reads back the instant it last committed.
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
