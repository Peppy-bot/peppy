"""
peppylib - The Peppy control library
"""

import sys

from . import encoding

# Force line-buffered stdout/stderr when not connected to a TTY (e.g., when
# spawned by the daemon with piped I/O). Without this, Python defaults to full
# buffering, delaying log capture in .peppy/logs/run/.
if hasattr(sys.stdout, "reconfigure") and not sys.stdout.isatty():
    sys.stdout.reconfigure(line_buffering=True)
if hasattr(sys.stderr, "reconfigure") and not sys.stderr.isatty():
    sys.stderr.reconfigure(line_buffering=True)

# Import the native module and register submodules in sys.modules
# This is required for PyO3 submodules to be importable with dot notation
from . import _peppylib  # type: ignore[import-not-found]

__version__ = _peppylib.__version__

# Public module aliases
sys.modules["peppylib.messaging"] = _peppylib.messaging
sys.modules["peppylib.messaging.services"] = _peppylib.messaging.services
sys.modules["peppylib.messaging.actions"] = _peppylib.messaging.actions

# Internal/native module aliases
sys.modules["peppylib._peppylib.messaging"] = _peppylib.messaging
sys.modules["peppylib._peppylib.config"] = _peppylib.config
sys.modules["peppylib._peppylib.names"] = _peppylib.names
sys.modules["peppylib._peppylib.runtime"] = _peppylib.runtime
sys.modules["peppylib._peppylib.messaging.services"] = _peppylib.messaging.services
sys.modules["peppylib._peppylib.messaging.actions"] = _peppylib.messaging.actions
sys.modules["peppylib._peppylib.services"] = _peppylib.services
sys.modules["peppylib._peppylib.testing"] = _peppylib.testing
sys.modules["peppylib._peppylib.core_node"] = _peppylib.core_node
sys.modules["peppylib._peppylib.codec"] = _peppylib.codec

# Expose as attribute for `from peppylib import messaging`
messaging = _peppylib.messaging

# Re-export the Rust-implemented functions/types from the native module, and
# the namespaced core-node helper modules: `peppylib.datastore`,
# `peppylib.clock`, `peppylib.stack`. They are imported after the sys.modules
# aliasing above so their `from ._peppylib.core_node import ...` re-exports
# resolve.
from . import clock, datastore, stack
from ._peppylib.config import (  # type: ignore[import-not-found]
    QoSProfile,
    TopicRetention,
)

# `info` is the one core-node helper that stays flat (a single verb-less call),
# so it and its response types live at the top level. The datastore, clock, and
# stack helpers are namespaced in their own submodules (imported above).
from ._peppylib.core_node import (  # type: ignore[import-not-found]
    ContainerInfo,
    InfoResponse,
    info,
)
from ._peppylib.messaging import (  # type: ignore[import-not-found]
    BoundMember,
    BoundSetSubscription,
    CommandSubscription,
    CopyTag,
    DeviceEndpoint,
    DropWait,
    EndpointGroup,
    EndpointRef,
    EndpointWithdrawn,
    EndpointWriter,
    FailureError,
    FeedbackOverflowError,
    GrantedPublisher,
    LinkWatch,
    LinkedPublisher,
    MessengerHandle,
    NoWriteAccess,
    ObservationSlot,
    ObservationSlotSet,
    ObservedSource,
    ObservedSubscription,
    PeerInfo,
    PeerMember,
    PeerPublisher,
    PeerSlot,
    PeerSlotSet,
    PeerSubscription,
    ProducerRef,
    SenderTarget,
    ServedTarget,
    TopicBuffer,
    TopicMessenger,
    TopicPublisher,
    Turn,
    TurnPermit,
    WriteAccess,
    WriteAccessHeld,
    WriteAccessRefused,
    WriteGrant,
    WriterRef,
    WriterWatch,
    WrittenSubscription,
    HonezdInstance,
)
from ._peppylib.messaging.actions import (  # type: ignore[import-not-found]
    ActionMessenger,
    ConcurrentAction,
    GoalContext,
    PendingGoal,
)
from ._peppylib.messaging.services import (  # type: ignore[import-not-found]
    ServiceMessenger,
)
from ._peppylib.runtime import (  # type: ignore[import-not-found]
    CancellationToken,
    NodeBuilder,
    NodeRunner,
    StandaloneConfig,
)

__all__ = [
    "ActionMessenger",
    "BoundMember",
    "BoundSetSubscription",
    "CancellationToken",
    "CommandSubscription",
    "ConcurrentAction",
    "ContainerInfo",
    "CopyTag",
    "DeviceEndpoint",
    "DropWait",
    "EndpointGroup",
    "EndpointRef",
    "EndpointWithdrawn",
    "EndpointWriter",
    "FailureError",
    "FeedbackOverflowError",
    "GoalContext",
    "GrantedPublisher",
    "InfoResponse",
    "LinkWatch",
    "LinkedPublisher",
    "MessengerHandle",
    "NoWriteAccess",
    "NodeBuilder",
    "NodeRunner",
    "ObservationSlot",
    "ObservationSlotSet",
    "ObservedSource",
    "ObservedSubscription",
    "PeerInfo",
    "PeerMember",
    "PeerPublisher",
    "PeerSlot",
    "PeerSlotSet",
    "PeerSubscription",
    "PendingGoal",
    "ProducerRef",
    "QoSProfile",
    "SenderTarget",
    "ServedTarget",
    "ServiceMessenger",
    "StandaloneConfig",
    "TopicBuffer",
    "TopicMessenger",
    "TopicPublisher",
    "TopicRetention",
    "Turn",
    "TurnPermit",
    "WriteAccess",
    "WriteAccessHeld",
    "WriteAccessRefused",
    "WriteGrant",
    "WriterRef",
    "WriterWatch",
    "WrittenSubscription",
    "HonezdInstance",
    "__version__",
    "clock",
    "datastore",
    "encoding",
    "info",
    "messaging",
    "stack",
]
