"""
Tests for peppylib NodeBuilder runner lifecycle.

Python equivalent of peppy-shared/peppylib-rs/tests/runner.rs.
"""

import asyncio
import faulthandler
import os
import queue
import sys
import tempfile
import threading
from collections.abc import Callable
from pathlib import Path

import pytest

from peppylib import (
    MessengerHandle,
    ProducerRef,
    QoSProfile,
    SenderTarget,
    ServiceMessenger,
    TopicMessenger,
    TopicRetention,
    HonezdInstance,
)

# Dump a per-thread traceback if a fatal signal kills the test process, so a
# regression in the shutdown teardown surfaces as a stack trace, not a bare
# SIGSEGV.
faulthandler.enable()
from common import (
    PEPPY_CONFIG,
    TEST_FREQUENCY_HZ,
    TEST_INSTANCE_ID,
    TEST_NODE_NAME,
    TEST_NODE_TAG,
    create_codegen_fingerprint,
    create_runtime_config,
    start_runner_thread,
    wait_for_service,
    write_peppygen_stub,
)

from peppylib.config import (
    NODE_CONFIG_FILE,
    NODE_HEALTH_SERVICE,
    NODE_READY_SERVICE,
    PEPPYGEN_OUTPUT_PATH,
    RUNTIME_CONFIG_VAR_NAME,
    SHUTDOWN_SERVICE,
)
from peppylib.runtime import (
    CancellationToken,
    NodeBuilder,
    NodeRunner,
    StandaloneConfig,
)

TEST_CORE_NODE = "test_core"
SHUTDOWN_SENDER_INSTANCE_ID = "test_shutdown_sender"


async def _wait_for_service(
    messenger,
    service_name: str,
    runner_thread: threading.Thread,
    error_queue: queue.Queue,
    timeout_secs: float = 10.0,
):
    """Poll until a service becomes reachable, or fail."""
    await wait_for_service(
        messenger,
        service_name,
        TEST_CORE_NODE,
        SHUTDOWN_SENDER_INSTANCE_ID,
        TEST_NODE_NAME,
        ProducerRef(TEST_CORE_NODE, TEST_INSTANCE_ID),
        runner_thread,
        error_queue,
        timeout_secs,
    )


async def _poll_test_node(
    messenger: MessengerHandle, service_name: str, payload: bytes, timeout_secs: float
):
    """Call the test node's `service_name` as the shutdown sender, pinned to
    the test instance."""
    return await ServiceMessenger.poll(
        messenger,
        TEST_CORE_NODE,
        SHUTDOWN_SENDER_INSTANCE_ID,
        SenderTarget.node(TEST_NODE_NAME, TEST_NODE_TAG),
        service_name,
        ProducerRef(TEST_CORE_NODE, TEST_INSTANCE_ID),
        payload,
        timeout_secs,
    )


async def _connect_control_messenger(router: HonezdInstance) -> MessengerHandle:
    """Open the test's control session on `router`. The runner opens its
    session under the `local` workspace namespace; this control messenger must
    too, or its probes never route to it."""
    return await MessengerHandle.from_host_port_with_namespace(router.host, router.port)


def _write_node_config(temp_dir: str) -> str:
    """Write the test node's `peppy.json5` into `temp_dir` and return its path."""
    peppy_config_path = str(Path(temp_dir) / NODE_CONFIG_FILE)
    Path(peppy_config_path).write_text(PEPPY_CONFIG)
    return peppy_config_path


def _parameters_as_dict() -> dict:
    return {"frequency_hz": TEST_FREQUENCY_HZ}


def _write_daemon_mode_config(
    temp_dir: str,
    router: HonezdInstance,
    monkeypatch: pytest.MonkeyPatch,
    shutdown_grace_secs: int | None = None,
    setup_timeout_secs: int | None = None,
    daemon_scopes: dict | None = None,
) -> None:
    """Prepare `temp_dir` the way the daemon prepares a node it launches: the
    manifest, its codegen fingerprint and the runtime config, with the runtime
    config variable pointing at that config and `temp_dir` as the working
    directory. `shutdown_grace_secs`, `setup_timeout_secs` and `daemon_scopes`,
    when set, go into the runtime config as `create_runtime_config` describes.
    """
    peppy_config_path = _write_node_config(temp_dir)
    create_codegen_fingerprint(peppy_config_path, PEPPYGEN_OUTPUT_PATH)

    runtime_config_path = str(Path(temp_dir) / "peppy_runtime.json5")
    create_runtime_config(
        runtime_config_path,
        router.host,
        router.port,
        TEST_NODE_NAME,
        TEST_CORE_NODE,
        TEST_INSTANCE_ID,
        _parameters_as_dict(),
        shutdown_grace_secs=shutdown_grace_secs,
        setup_timeout_secs=setup_timeout_secs,
        daemon_scopes=daemon_scopes,
    )

    monkeypatch.setenv(RUNTIME_CONFIG_VAR_NAME, runtime_config_path)
    monkeypatch.chdir(temp_dir)


def _standalone_config(
    router: HonezdInstance, parameters: object | None = None
) -> StandaloneConfig:
    """The standalone seeding of the test node: its parameters, the router,
    and the test instance id. `parameters` defaults to the dict form of the
    test node's parameters."""
    if parameters is None:
        parameters = _parameters_as_dict()
    return (
        StandaloneConfig()
        .with_parameters(parameters)
        .with_messaging(router.host, router.port)
        .with_instance_id(TEST_INSTANCE_ID)
    )


class NonCoroutineAwaitable:
    """Awaitable that is not a coroutine object. A shutdown hook returning one
    exercises the runtime's coercion path: asyncio's schedulers accept only
    coroutines, so the runtime must wrap other awaitables before scheduling."""

    def __init__(self, markers: list, label: str):
        self._markers = markers
        self._label = label

    def __await__(self):
        async def record():
            self._markers.append(self._label)

        return record().__await__()


DAEMON_SCOPES = {
    "stack": {
        "max_copies": 4,
        "options": [{"option": "so101_sim", "description": "A simulated SO-101"}],
    },
}


@pytest.mark.asyncio
async def test_daemon_runner_succeed(monkeypatch):
    """Node starts in daemon mode, parameters are deserialized, the daemon scopes of
    its runtime config reach it, services work, shutdown exits."""
    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            _write_daemon_mode_config(
                temp_dir, router, monkeypatch, daemon_scopes=DAEMON_SCOPES
            )

            result_queue: queue.Queue = queue.Queue()

            def run_node():
                def setup_fn(params, node_runner):
                    result_queue.put((params.frequency_hz, node_runner.daemon_scopes()))

                NodeBuilder().run(setup_fn)

            runner_thread, error_queue = start_runner_thread(run_node)

            frequency_hz, daemon_scopes = await asyncio.to_thread(
                result_queue.get, timeout=5.0
            )
            assert frequency_hz == TEST_FREQUENCY_HZ
            assert daemon_scopes == DAEMON_SCOPES

            messenger = await _connect_control_messenger(router)

            # Wait for shutdown service to become reachable
            await _wait_for_service(
                messenger,
                SHUTDOWN_SERVICE,
                runner_thread,
                error_queue,
            )

            # Poll health service
            health_response = await _poll_test_node(
                messenger, NODE_HEALTH_SERVICE, b"health", 2.0
            )
            assert health_response is not None

            # Send shutdown
            shutdown_response = await _poll_test_node(
                messenger, SHUTDOWN_SERVICE, b"shutdown", 2.0
            )
            # Wait for runner to exit
            runner_thread.join(timeout=10.0)

    assert shutdown_response.payload == b"shutdown"
    assert shutdown_response.instance_id == TEST_INSTANCE_ID

    assert not runner_thread.is_alive(), "Runner should have exited"
    assert error_queue.empty(), f"Runner error: {error_queue.get_nowait()}"


def _parameters_as_dataclass():
    # Imported here: the session fixture puts the peppygen stub on sys.path
    # only once the tests run.
    from peppygen.parameters import Parameters

    return Parameters(frequency_hz=TEST_FREQUENCY_HZ)


def _sync_setup(token_queue: queue.Queue):
    """A sync setup that checks its parameters and that the node serves no
    daemon target, and hands over the node's cancellation token."""

    def setup_fn(params, node_runner):
        assert params.frequency_hz == TEST_FREQUENCY_HZ
        assert node_runner.daemon_scopes() == {}
        token_queue.put(node_runner.cancellation_token())

    return setup_fn


def _async_setup(token_queue: queue.Queue):
    """An async setup that checks its parameters, awaits, and hands over the
    node's cancellation token."""

    async def setup_fn(params, node_runner):
        assert params.frequency_hz == TEST_FREQUENCY_HZ
        await asyncio.sleep(0.01)
        token_queue.put(node_runner.cancellation_token())

    return setup_fn


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("make_parameters", "make_setup"),
    [
        pytest.param(_parameters_as_dict, _sync_setup, id="dict-parameters"),
        pytest.param(_parameters_as_dataclass, _sync_setup, id="dataclass-parameters"),
        pytest.param(_parameters_as_dict, _async_setup, id="async-setup"),
    ],
)
async def test_standalone_runner_succeed(monkeypatch, make_parameters, make_setup):
    """Node starts in standalone mode, parameters correct, cancellation token
    shuts it down. with_parameters() accepts a dataclass instance, not just a
    dict, and NodeBuilder.run auto-detects and supports async setup callbacks.
    """
    monkeypatch.delenv(RUNTIME_CONFIG_VAR_NAME, raising=False)
    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            peppy_config_path = _write_node_config(temp_dir)
            standalone_config = _standalone_config(router, make_parameters())

            token_queue: queue.Queue = queue.Queue()

            def run_node():
                (
                    NodeBuilder()
                    .with_config_path(peppy_config_path)
                    .standalone(standalone_config)
                    .run(make_setup(token_queue))
                )

            runner_thread, error_queue = start_runner_thread(run_node)

            cancellation_token: CancellationToken = await asyncio.to_thread(
                token_queue.get, timeout=5.0
            )

            # Signal shutdown via cancellation token
            cancellation_token.cancel()

            # Runner should exit after cancellation
            runner_thread.join(timeout=10.0)
    assert not runner_thread.is_alive(), "Runner should have exited"
    assert error_queue.empty(), f"Runner error: {error_queue.get_nowait()}"


@pytest.mark.asyncio
async def test_async_setup_with_background_task(monkeypatch):
    """Async setup with asyncio.create_task() background task survives after setup returns."""
    monkeypatch.delenv(RUNTIME_CONFIG_VAR_NAME, raising=False)
    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            peppy_config_path = _write_node_config(temp_dir)
            standalone_config = _standalone_config(router)

            token_queue: queue.Queue = queue.Queue()
            started_queue: queue.Queue = queue.Queue()

            def run_node():
                async def setup_fn(_params, node_runner):
                    token_queue.put(node_runner.cancellation_token())

                    async def background_task():
                        started_queue.put("started")
                        while not node_runner.cancellation_token().is_cancelled():
                            await asyncio.sleep(0.05)

                    return [asyncio.create_task(background_task())]

                (
                    NodeBuilder()
                    .with_config_path(peppy_config_path)
                    .standalone(standalone_config)
                    .run(setup_fn)
                )

            runner_thread, error_queue = start_runner_thread(run_node)

            await asyncio.to_thread(started_queue.get, timeout=5.0)
            cancellation_token: CancellationToken = await asyncio.to_thread(
                token_queue.get, timeout=5.0
            )

            cancellation_token.cancel()
            runner_thread.join(timeout=10.0)

    assert not runner_thread.is_alive(), "Runner should have exited"
    assert error_queue.empty(), f"Runner error: {error_queue.get_nowait()}"


@pytest.mark.asyncio
@pytest.mark.parametrize("death_delay_s", [0.0, 0.2])
async def test_returned_task_failure_fails_the_node(monkeypatch, death_delay_s):
    """A background task returned by setup that dies with an exception must
    bring the node down by itself and re-raise that exception out of
    NodeBuilder.run().

    The runner holds the returned tasks for the node's lifetime, so asyncio's
    GC-time "Task exception was never retrieved" report (and with it the
    loop exception handler) never fires for them; without the runtime's
    failure watcher the node would keep answering health probes with its real
    work dead. The re-raise makes the process exit non-zero, which the
    daemon's exit watcher records as a terminal Failed instance. Delay 0 dies
    before the watcher is attached (already-done path); 0.2s dies after
    setup completed (live-callback path).
    """
    monkeypatch.delenv(RUNTIME_CONFIG_VAR_NAME, raising=False)
    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            peppy_config_path = _write_node_config(temp_dir)
            standalone_config = _standalone_config(router)

            def run_node():
                async def setup_fn(_params, _node_runner):
                    async def dying_task():
                        if death_delay_s:
                            await asyncio.sleep(death_delay_s)
                        raise FileNotFoundError("scene file missing")

                    return [asyncio.create_task(dying_task())]

                (
                    NodeBuilder()
                    .with_config_path(peppy_config_path)
                    .standalone(standalone_config)
                    .run(setup_fn)
                )

            runner_thread, error_queue = start_runner_thread(run_node)

            # No external cancel: the dying task alone must bring the node down.
            runner_thread.join(timeout=15.0)

    assert not runner_thread.is_alive(), (
        "node must shut itself down when a returned background task dies"
    )
    error = error_queue.get_nowait()
    assert isinstance(error, FileNotFoundError), f"unexpected error: {error!r}"
    assert "scene file missing" in str(error)


@pytest.mark.asyncio
async def test_setup_exception_propagates_to_run(monkeypatch):
    """Exceptions from setup propagate out of NodeBuilder.run."""
    monkeypatch.delenv(RUNTIME_CONFIG_VAR_NAME, raising=False)
    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            peppy_config_path = _write_node_config(temp_dir)
            standalone_config = _standalone_config(router)

            def run_node():
                def setup_fn(_params, _node_runner):
                    raise RuntimeError("setup boom")

                (
                    NodeBuilder()
                    .with_config_path(peppy_config_path)
                    .standalone(standalone_config)
                    .run(setup_fn)
                )

            runner_thread, error_queue = start_runner_thread(run_node)

            error = await asyncio.to_thread(error_queue.get, timeout=5.0)
            assert isinstance(error, RuntimeError)
            assert "setup boom" in str(error)
            runner_thread.join(timeout=10.0)

    assert not runner_thread.is_alive(), "Runner should have exited"


@pytest.mark.asyncio
async def test_node_ready_but_not_healthy(monkeypatch):
    """Ready service available before setup completes; health service only after."""
    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            _write_daemon_mode_config(temp_dir, router, monkeypatch)

            setup_started = threading.Event()
            setup_continue = threading.Event()

            def run_node():
                def setup_fn(_params, _node_runner):
                    setup_started.set()
                    setup_continue.wait(timeout=30.0)

                NodeBuilder().run(setup_fn)

            runner_thread, error_queue = start_runner_thread(run_node)

            await asyncio.to_thread(setup_started.wait, timeout=5.0)
            assert setup_started.is_set(), "Setup should have started"

            messenger = await _connect_control_messenger(router)

            # Wait for ready service
            await _wait_for_service(
                messenger,
                NODE_READY_SERVICE,
                runner_thread,
                error_queue,
            )

            # Poll ready service: should echo back
            ready_response = await _poll_test_node(
                messenger, NODE_READY_SERVICE, b"ready", 2.0
            )
            assert ready_response.payload == b"ready"
            assert ready_response.instance_id == TEST_INSTANCE_ID

            # Wait for shutdown service
            await _wait_for_service(
                messenger,
                SHUTDOWN_SERVICE,
                runner_thread,
                error_queue,
            )

            # Health service should NOT be reachable while setup is blocked
            health_reachable = await ServiceMessenger.is_reachable(
                messenger,
                TEST_CORE_NODE,
                SHUTDOWN_SENDER_INSTANCE_ID,
                SenderTarget.node(TEST_NODE_NAME, TEST_NODE_TAG),
                NODE_HEALTH_SERVICE,
                ProducerRef(TEST_CORE_NODE, TEST_INSTANCE_ID),
            )
            assert not health_reachable, (
                "Health service should not be reachable while setup is blocked"
            )

            # Polling health should fail (service is unreachable)
            with pytest.raises(ConnectionError):
                await _poll_test_node(messenger, NODE_HEALTH_SERVICE, b"health", 0.2)

            # Unblock setup
            setup_continue.set()

            # Wait for health service to become reachable
            await _wait_for_service(
                messenger,
                NODE_HEALTH_SERVICE,
                runner_thread,
                error_queue,
            )

            # Poll health service: should now succeed
            health_response = await _poll_test_node(
                messenger, NODE_HEALTH_SERVICE, b"health", 2.0
            )
            assert health_response is not None

            # Send shutdown
            shutdown_response = await _poll_test_node(
                messenger, SHUTDOWN_SERVICE, b"shutdown", 2.0
            )
            # Wait for runner to exit
            runner_thread.join(timeout=10.0)

    assert shutdown_response.payload == b"shutdown"
    assert shutdown_response.instance_id == TEST_INSTANCE_ID

    assert not runner_thread.is_alive(), "Runner should have exited"
    assert error_queue.empty(), f"Runner error: {error_queue.get_nowait()}"


@pytest.mark.asyncio
async def test_daemon_node_reads_the_setup_budget_of_its_runtime_config(monkeypatch):
    """A node under a daemon reads the setup budget the daemon wrote into its
    runtime config, in whole seconds."""
    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            _write_daemon_mode_config(
                temp_dir, router, monkeypatch, setup_timeout_secs=180
            )

            budget_queue: queue.Queue = queue.Queue()

            def run_node():
                def setup_fn(_params, node_runner):
                    budget_queue.put(node_runner.setup_timeout_secs())

                NodeBuilder().run(setup_fn)

            runner_thread, error_queue = start_runner_thread(run_node)

            budget = await asyncio.to_thread(budget_queue.get, timeout=5.0)
            assert budget == 180
            assert isinstance(budget, int)

            messenger = await _connect_control_messenger(router)
            await _wait_for_service(
                messenger,
                SHUTDOWN_SERVICE,
                runner_thread,
                error_queue,
            )
            await _poll_test_node(messenger, SHUTDOWN_SERVICE, b"shutdown", 2.0)
            runner_thread.join(timeout=10.0)

    assert not runner_thread.is_alive(), "Runner should have exited"
    assert error_queue.empty(), f"Runner error: {error_queue.get_nowait()}"


@pytest.mark.asyncio
async def test_daemon_cancellation_token_cancelled_on_shutdown(monkeypatch):
    """Shutdown causes the cancellation token to be cancelled."""
    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            _write_daemon_mode_config(temp_dir, router, monkeypatch)

            token_queue: queue.Queue = queue.Queue()

            def run_node():
                def setup_fn(_params, node_runner):
                    token_queue.put(node_runner.cancellation_token())

                NodeBuilder().run(setup_fn)

            runner_thread, error_queue = start_runner_thread(run_node)

            cancellation_token: CancellationToken = await asyncio.to_thread(
                token_queue.get, timeout=5.0
            )

            # Token should NOT be cancelled before shutdown
            assert not cancellation_token.is_cancelled(), (
                "Cancellation token should not be cancelled before shutdown"
            )

            messenger = await _connect_control_messenger(router)

            # Wait for shutdown service
            await _wait_for_service(
                messenger,
                SHUTDOWN_SERVICE,
                runner_thread,
                error_queue,
            )

            # Send shutdown
            await _poll_test_node(messenger, SHUTDOWN_SERVICE, b"shutdown", 2.0)

            # Wait for runner to exit
            runner_thread.join(timeout=10.0)
    assert not runner_thread.is_alive(), "Runner should have exited"

    # Token SHOULD be cancelled after shutdown
    assert cancellation_token.is_cancelled(), (
        "Cancellation token should be cancelled after shutdown"
    )
    assert error_queue.empty(), f"Runner error: {error_queue.get_nowait()}"


@pytest.mark.asyncio
async def test_daemon_shutdown_during_setup_exits_after_setup_completes(monkeypatch):
    """A shutdown received while setup is still running is honored once setup
    returns, without needing a second shutdown request.

    Python equivalent of the Rust `daemon_shutdown_during_setup_cancels_token_and_exits`
    test, with one binding-specific difference: the runtime cannot preempt a
    Python callback that is still on the stack, so the node keeps running until
    the setup callback returns, then exits from the already-received shutdown.
    """
    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            _write_daemon_mode_config(temp_dir, router, monkeypatch)

            token_queue: queue.Queue = queue.Queue()
            setup_continue = threading.Event()

            def run_node():
                def setup_fn(_params, node_runner):
                    token_queue.put(node_runner.cancellation_token())
                    setup_continue.wait(timeout=30.0)

                NodeBuilder().run(setup_fn)

            runner_thread, error_queue = start_runner_thread(run_node)

            cancellation_token: CancellationToken = await asyncio.to_thread(
                token_queue.get, timeout=5.0
            )

            messenger = await _connect_control_messenger(router)

            # The shutdown service is registered pre-setup, so it must be
            # reachable while setup is still blocked
            await _wait_for_service(
                messenger,
                SHUTDOWN_SERVICE,
                runner_thread,
                error_queue,
            )

            # Send shutdown while setup is still blocked
            await _poll_test_node(messenger, SHUTDOWN_SERVICE, b"shutdown", 2.0)

            # The runner cannot exit while the setup callback is still on the
            # stack: run() only returns after setup does
            await asyncio.sleep(0.2)
            assert runner_thread.is_alive(), (
                "Runner must keep running while the setup callback is blocked"
            )

            # Unblock setup: the already-received shutdown must now take effect
            # without any further shutdown request
            setup_continue.set()
            runner_thread.join(timeout=10.0)

    assert not runner_thread.is_alive(), (
        "Runner should exit after setup returns, honoring the earlier shutdown"
    )
    assert cancellation_token.is_cancelled(), (
        "Cancellation token should be cancelled by a shutdown received during setup"
    )
    assert error_queue.empty(), f"Runner error: {error_queue.get_nowait()}"


@pytest.mark.asyncio
async def test_daemon_shutdown_interrupts_blocked_async_setup(monkeypatch):
    """A shutdown received while an async setup coroutine is still awaiting
    interrupts the runner immediately. Unlike the sync-setup case above, where
    the Python callback holds the stack, the runner waits on async setup
    without blocking, so it observes the request, cancels the setup at its
    await and waits until the setup has unwound, then runs the hooks
    registered before the stop, and exits without setup ever completing."""
    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            _write_daemon_mode_config(temp_dir, router, monkeypatch)

            token_queue: queue.Queue = queue.Queue()
            hook_markers: list = []

            def run_node():
                async def setup_fn(_params, node_runner):
                    def cleanup_hook():
                        hook_markers.append("cleanup")

                    node_runner.on_shutdown(cleanup_hook)
                    token_queue.put(node_runner.cancellation_token())
                    # Never completes: only the shutdown can end the node,
                    # by cancelling this await. The sentinel below must
                    # stay unreached; it trips the exact-list assertion if
                    # setup ever resumes instead of being interrupted.
                    try:
                        await asyncio.Event().wait()
                    except asyncio.CancelledError:
                        hook_markers.append("setup cancelled")
                        raise
                    hook_markers.append("resumed")

                NodeBuilder().run(setup_fn)

            runner_thread, error_queue = start_runner_thread(run_node)

            cancellation_token: CancellationToken = await asyncio.to_thread(
                token_queue.get, timeout=5.0
            )

            messenger = await _connect_control_messenger(router)
            await _wait_for_service(
                messenger,
                SHUTDOWN_SERVICE,
                runner_thread,
                error_queue,
            )

            await _poll_test_node(messenger, SHUTDOWN_SERVICE, b"shutdown", 2.0)

            runner_thread.join(timeout=10.0)

    assert not runner_thread.is_alive(), (
        "Runner should exit while the async setup coroutine is still blocked"
    )
    assert cancellation_token.is_cancelled(), (
        "Cancellation token should be cancelled by a shutdown received during setup"
    )
    assert hook_markers == ["setup cancelled", "cleanup"], (
        "The setup is cancelled and unwinds before the hook registered during "
        "setup runs"
    )
    assert error_queue.empty(), f"Runner error: {error_queue.get_nowait()}"


@pytest.mark.asyncio
async def test_standalone_cancel_interrupts_blocked_async_setup_before_the_tasks_end(
    monkeypatch,
):
    """A cancel of the token while the async setup of a standalone node is
    still awaiting (a signal, or a cancel of the node's own code) cancels the
    setup at its await, as in daemon mode. The runner waits until the setup
    has unwound, then runs the hooks registered before the cancel while the
    other tasks of the node still run, and cancels these tasks only after the
    hooks."""
    monkeypatch.delenv(RUNTIME_CONFIG_VAR_NAME, raising=False)
    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            peppy_config_path = _write_node_config(temp_dir)
            standalone_config = _standalone_config(router)

            token_queue: queue.Queue = queue.Queue()
            started_queue: queue.Queue = queue.Queue()
            markers: list = []
            # Holds the background task: the event loop keeps only a weak
            # reference to it.
            background_tasks: list = []

            def run_node():
                async def background_task():
                    started_queue.put("started")
                    try:
                        await asyncio.Event().wait()
                    except asyncio.CancelledError:
                        markers.append("background task cancelled")
                        raise

                async def setup_fn(_params, node_runner):
                    def cleanup_hook():
                        markers.append("cleanup")

                    node_runner.on_shutdown(cleanup_hook)
                    background_tasks.append(asyncio.create_task(background_task()))
                    token_queue.put(node_runner.cancellation_token())
                    # Never completes: only the cancel can end the node, by
                    # cancelling this await. The sentinel below must stay
                    # unreached; it trips the exact-list assertion if setup
                    # ever resumes instead of being interrupted.
                    try:
                        await asyncio.Event().wait()
                    except asyncio.CancelledError:
                        markers.append("setup cancelled")
                        raise
                    markers.append("resumed")

                (
                    NodeBuilder()
                    .with_config_path(peppy_config_path)
                    .standalone(standalone_config)
                    .run(setup_fn)
                )

            runner_thread, error_queue = start_runner_thread(run_node)

            await asyncio.to_thread(started_queue.get, timeout=5.0)
            cancellation_token: CancellationToken = await asyncio.to_thread(
                token_queue.get, timeout=5.0
            )
            cancellation_token.cancel()
            runner_thread.join(timeout=10.0)

    assert not runner_thread.is_alive(), (
        "Runner should exit while the async setup coroutine is still blocked"
    )
    assert markers == ["setup cancelled", "cleanup", "background task cancelled"], (
        "The setup unwinds first, the hook runs while the other task still runs, "
        "and the other task is cancelled only after the hook"
    )
    assert error_queue.empty(), f"Runner error: {error_queue.get_nowait()}"


@pytest.mark.asyncio
async def test_cancellation_token_cancelled_awaitable(monkeypatch):
    """token.cancelled() is awaitable: pending until cancel(), resolved after.

    Uses a standalone NodeRunner directly (no NodeBuilder.run) so the await
    runs on the test's own event loop, with no node shutdown machinery
    cancelling tasks underneath the assertions.
    """
    monkeypatch.delenv(RUNTIME_CONFIG_VAR_NAME, raising=False)
    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            peppy_config_path = _write_node_config(temp_dir)
            standalone_config = _standalone_config(router)
            node_runner = await NodeRunner.new_standalone(
                peppy_config_path, standalone_config
            )
            token = node_runner.cancellation_token()

            waiter = asyncio.ensure_future(token.cancelled())
            await asyncio.sleep(0.1)
            assert not waiter.done(), (
                "cancelled() must stay pending while the token is not cancelled"
            )

            token.cancel()
            await asyncio.wait_for(waiter, timeout=5.0)

            # An already-cancelled token resolves immediately, to None like
            # every other void async binding.
            assert await asyncio.wait_for(token.cancelled(), timeout=5.0) is None

            assert await node_runner.run_shutdown_hooks(1.0) is None


@pytest.mark.asyncio
async def test_node_runner_exposes_messenger_and_metadata(monkeypatch):
    """NodeRunner exposes messenger(), bound_core_node(), bound_instance_id(), node_name()."""
    monkeypatch.delenv(RUNTIME_CONFIG_VAR_NAME, raising=False)
    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            peppy_config_path = _write_node_config(temp_dir)
            standalone_config = _standalone_config(router).with_node_name(
                TEST_NODE_NAME
            )

            result_queue: queue.Queue = queue.Queue()

            def run_node():
                def setup_fn(_params, node_runner: NodeRunner):
                    result_queue.put(
                        {
                            "messenger": node_runner.messenger(),
                            "bound_core_node": node_runner.bound_core_node(),
                            "bound_instance_id": node_runner.bound_instance_id(),
                            "node_name": node_runner.node_name(),
                            "token": node_runner.cancellation_token(),
                        }
                    )

                (
                    NodeBuilder()
                    .with_config_path(peppy_config_path)
                    .standalone(standalone_config)
                    .run(setup_fn)
                )

            runner_thread, error_queue = start_runner_thread(run_node)

            result = await asyncio.to_thread(result_queue.get, timeout=5.0)

            assert result["bound_core_node"] == "standalone-core"
            assert result["bound_instance_id"] == TEST_INSTANCE_ID
            assert result["node_name"] == TEST_NODE_NAME

            messenger = result["messenger"]
            assert isinstance(messenger, MessengerHandle)
            port = await messenger.messaging_port()
            assert port == router.port

            # Shut down the runner
            result["token"].cancel()
            runner_thread.join(timeout=10.0)

    assert not runner_thread.is_alive(), "Runner should have exited"
    assert error_queue.empty(), f"Runner error: {error_queue.get_nowait()}"


EVENT_LOOP_THREAD_NAME = "peppy-asyncio-loop"
SHUTDOWN_REPEAT = 5


@pytest.mark.asyncio
async def test_shutdown_joins_event_loop_thread(monkeypatch):
    """run() must cancel background tasks and JOIN the asyncio event-loop
    thread before returning.

    Regression test for a shutdown SIGSEGV: the event loop runs on a daemon
    thread, and a generated emit loop drives native code every tick (pycapnp
    serialization plus a pyo3 future). A daemon thread that is not joined before
    run() returns can be killed mid-native-call during interpreter
    finalization. We assert the thread is gone the instant run() returns, and
    repeat to shake out the race. The finalization crash itself only reproduces
    across a process exit and is covered by
    `test_process_exit_with_pending_service_await` below.
    """
    monkeypatch.delenv(RUNTIME_CONFIG_VAR_NAME, raising=False)
    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            peppy_config_path = _write_node_config(temp_dir)
            standalone_config = _standalone_config(router).with_node_name(
                TEST_NODE_NAME
            )

            # One node run per call, so the closures below bind the queues of
            # their own run rather than variables a later loop pass rebinds.
            async def run_and_shut_down_one_node(iteration: int) -> None:
                token_queue: queue.Queue = queue.Queue()
                started_queue: queue.Queue = queue.Queue()
                lingering_queue: queue.Queue = queue.Queue()

                def run_node():
                    async def setup_fn(_params, node_runner):
                        token = node_runner.cancellation_token()
                        token_queue.put(token)
                        messenger = node_runner.messenger()
                        core_node = node_runner.bound_core_node()
                        instance_id = node_runner.bound_instance_id()
                        node_name = node_runner.node_name()
                        node_tag = node_runner.node_tag()

                        async def emit_loop():
                            started_queue.put("started")
                            publisher = await TopicMessenger.declare_publisher(
                                messenger,
                                core_node,
                                instance_id,
                                SenderTarget.node(node_name, node_tag),
                                "regression_topic",
                                QoSProfile.Reliable,
                                TopicRetention.live_only(),
                            )
                            while not token.is_cancelled():
                                await publisher.publish(b"frame")
                                await asyncio.sleep(0.001)

                        return [asyncio.create_task(emit_loop())]

                    (
                        NodeBuilder()
                        .with_config_path(peppy_config_path)
                        .standalone(standalone_config)
                        .run(setup_fn)
                    )

                    # run() has returned: the daemon event-loop thread must
                    # already be joined, otherwise interpreter finalization
                    # could kill it mid-native-call.
                    lingering_queue.put(
                        [
                            t.name
                            for t in threading.enumerate()
                            if t.name == EVENT_LOOP_THREAD_NAME
                        ]
                    )

                runner_thread, error_queue = start_runner_thread(run_node)

                await asyncio.to_thread(started_queue.get, timeout=5.0)
                token = await asyncio.to_thread(token_queue.get, timeout=5.0)
                token.cancel()
                runner_thread.join(timeout=10.0)

                assert not runner_thread.is_alive(), (
                    f"Runner should have exited (iteration {iteration})"
                )
                assert error_queue.empty(), (
                    f"Runner error (iteration {iteration}): {error_queue.get_nowait()}"
                )
                lingering = await asyncio.to_thread(lingering_queue.get, timeout=5.0)
                assert lingering == [], (
                    f"event-loop thread still alive after run() returned "
                    f"(iteration {iteration}): {lingering}"
                )

            for iteration in range(SHUTDOWN_REPEAT):
                await run_and_shut_down_one_node(iteration)


@pytest.mark.asyncio
async def test_failed_async_setup_does_not_leak_event_loop_thread(monkeypatch):
    """If async setup fails AFTER the event-loop thread has started but before
    the teardown handle is returned, run() must still stop and join that daemon
    thread before raising.

    The loop thread runs native code; left unjoined it can be killed
    mid-native-call during interpreter finalization (the same SIGSEGV
    `test_shutdown_joins_event_loop_thread` guards on the success path). The
    setup function here returns an awaitable that is not a coroutine: the
    runtime starts the loop thread for it, then refuses to submit it as the
    setup task, right after the loop thread is started.
    """
    monkeypatch.delenv(RUNTIME_CONFIG_VAR_NAME, raising=False)

    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            peppy_config_path = _write_node_config(temp_dir)
            standalone_config = _standalone_config(router).with_node_name(
                TEST_NODE_NAME
            )

            lingering_queue: queue.Queue = queue.Queue()

            def run_node():
                def setup_fn(_params, _node_runner):
                    # Never awaited: the runtime refuses to submit it.
                    return NonCoroutineAwaitable([], "setup")

                try:
                    (
                        NodeBuilder()
                        .with_config_path(peppy_config_path)
                        .standalone(standalone_config)
                        .run(setup_fn)
                    )
                finally:
                    # Runs whether or not run() raised: the daemon event-loop
                    # thread must be gone the instant run() returns.
                    lingering_queue.put(
                        [
                            t.name
                            for t in threading.enumerate()
                            if t.name == EVENT_LOOP_THREAD_NAME
                        ]
                    )

            runner_thread, error_queue = start_runner_thread(run_node)
            runner_thread.join(timeout=10.0)

    assert not runner_thread.is_alive(), (
        "run() did not return after a post-start async-setup failure"
    )
    assert not error_queue.empty(), "expected run() to raise the refused submission"
    lingering = lingering_queue.get_nowait()
    assert lingering == [], (
        f"event-loop thread leaked after async setup failed post-start: {lingering}"
    )


PENDING_SERVICE_NODE_SCRIPT = """\
import asyncio
import sys

sys.path.insert(0, sys.argv[3])  # peppygen stub package root

from peppylib import SenderTarget, ServiceMessenger
from peppylib.runtime import NodeBuilder, StandaloneConfig


async def setup(parameters, node_runner):
    token = node_runner.cancellation_token()
    messenger = node_runner.messenger()
    endpoint = await ServiceMessenger.listen(
        messenger,
        node_runner.bound_core_node(),
        node_runner.bound_instance_id(),
        SenderTarget.node(node_runner.node_name(), node_runner.node_tag()),
        "regression_pending_service",
    )

    async def await_request_forever():
        # Never receives a request: at shutdown this task is cancelled while
        # the native future is still pending, the exact shape that raced
        # interpreter finalization.
        await endpoint.handle_next_request(lambda _ctx: b"")

    async def cancel_soon():
        await asyncio.sleep(0.2)
        token.cancel()

    return [
        asyncio.create_task(await_request_forever()),
        asyncio.create_task(cancel_soon()),
    ]


def main():
    config = (
        StandaloneConfig()
        .with_parameters({"frequency_hz": 10.0})
        .with_messaging(sys.argv[1], int(sys.argv[2]))
        .with_instance_id("pending_service_instance")
        .with_node_name("test_node")
    )
    NodeBuilder().with_config_path(sys.argv[4]).standalone(config).run(setup)


if __name__ == "__main__":
    main()
"""

PENDING_AWAIT_EXIT_REPEAT = 5


@pytest.mark.asyncio
async def test_process_exit_with_pending_service_await(tmp_path):
    """A node must exit cleanly when run() returns with a service await still
    pending.

    Regression test for a shutdown SIGSEGV (exit 139): the native half of a
    pending ``handle_next_request`` lives on the pyo3-async-runtimes global
    tokio runtime, and a delivery of its result that the shutdown cancellation
    schedules can try to attach to the interpreter mid-finalization. CPython
    3.13 and older kill such a thread via pthread_exit, which segfaults the
    process, so run()'s shutdown gates every delivery attach (see
    py_future.rs). The race only exists across a real process exit, so the
    node runs as a subprocess; repetition shakes out the timing, though a
    regression makes the failure likely rather than guaranteed.
    """
    script_path = tmp_path / "pending_service_node.py"
    script_path.write_text(PENDING_SERVICE_NODE_SCRIPT)
    config_path = tmp_path / NODE_CONFIG_FILE
    config_path.write_text(PEPPY_CONFIG)
    peppygen_root = tmp_path / "peppygen_root"
    write_peppygen_stub(peppygen_root)

    env = dict(os.environ)
    env.pop(RUNTIME_CONFIG_VAR_NAME, None)  # force standalone mode

    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        for iteration in range(PENDING_AWAIT_EXIT_REPEAT):
            proc = await asyncio.create_subprocess_exec(
                sys.executable,
                str(script_path),
                router.host,
                str(router.port),
                str(peppygen_root),
                str(config_path),
                env=env,
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.PIPE,
            )
            try:
                stdout, stderr = await asyncio.wait_for(
                    proc.communicate(), timeout=30.0
                )
            except TimeoutError:
                proc.kill()
                await proc.communicate()
                pytest.fail(f"node subprocess hung (iteration {iteration})")
            assert proc.returncode == 0, (
                f"node subprocess died with {proc.returncode} (iteration {iteration})\n"
                f"stdout:\n{stdout.decode(errors='replace')}\n"
                f"stderr:\n{stderr.decode(errors='replace')}"
            )


@pytest.mark.asyncio
async def test_daemon_shutdown_hooks_run_lifo_with_messaging(monkeypatch):
    """on_shutdown hooks run on an in-band shutdown, in reverse registration
    order, with one hook's exception contained, a non-coroutine awaitable
    coerced onto the loop, the asyncio loop still serving coroutines, and the
    messenger still connected (the ds_lock_probe pattern: a datastore lock
    release must be able to use messaging)."""
    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            _write_daemon_mode_config(temp_dir, router, monkeypatch)

            setup_done_queue: queue.Queue = queue.Queue()
            hook_markers: list = []

            def run_node():
                async def setup_fn(params, node_runner):
                    token = node_runner.cancellation_token()
                    messenger = node_runner.messenger()

                    def first_hook():
                        hook_markers.append("first")

                    def second_hook_raises():
                        # The marker proves the hook ran before raising;
                        # without it, a hook that never executes would be
                        # indistinguishable from a contained failure.
                        hook_markers.append("second:raised")
                        raise RuntimeError("intentional hook failure")

                    async def third_hook():
                        # The token is already cancelled when hooks run;
                        # awaiting it proves the py_future bridge still
                        # works during the hook phase.
                        await token.cancelled()
                        port = await messenger.messaging_port()
                        hook_markers.append(f"third:port_{port != 0}")

                    def fourth_hook_returns_awaitable():
                        return NonCoroutineAwaitable(hook_markers, "fourth:awaitable")

                    node_runner.on_shutdown(first_hook)
                    node_runner.on_shutdown(second_hook_raises)
                    node_runner.on_shutdown(third_hook)
                    node_runner.on_shutdown(fourth_hook_returns_awaitable)
                    setup_done_queue.put(True)

                NodeBuilder().run(setup_fn)

            runner_thread, error_queue = start_runner_thread(run_node)

            await asyncio.to_thread(setup_done_queue.get, timeout=5.0)

            messenger = await _connect_control_messenger(router)
            await _wait_for_service(
                messenger,
                SHUTDOWN_SERVICE,
                runner_thread,
                error_queue,
            )

            await _poll_test_node(messenger, SHUTDOWN_SERVICE, b"shutdown", 2.0)
            runner_thread.join(timeout=10.0)

    assert not runner_thread.is_alive(), "Runner should have exited"
    assert error_queue.empty(), f"Runner error: {error_queue.get_nowait()}"
    # Reverse registration order; the raising hook runs, its error contained.
    assert hook_markers == [
        "fourth:awaitable",
        "third:port_True",
        "second:raised",
        "first",
    ]


# A grace far larger than the join bound below: a node whose drain hook
# deadlocks blocks for the whole grace and clearly blows the join, while a node
# that drains promptly exits well within it. The gap is the discriminator, not a
# tuned timeout.
DEADLOCK_REGRESSION_GRACE_SECS = 30


@pytest.mark.asyncio
async def test_async_node_shuts_down_promptly_not_at_grace_boundary(monkeypatch):
    """An async-setup node with a live background task must drain and exit
    promptly on a cooperative shutdown, not block until the grace window ends.

    Regression test for the asyncio drain-hook deadlock: a drain that ends with
    `event_loop.stop()` orphans the `run_coroutine_threadsafe` future the
    loop-teardown hook awaits, so shutdown hangs for the entire grace window
    and the daemon force-kills the node. We pin a long grace and assert the
    node exits well inside it after a real SHUTDOWN_SERVICE request. This runs
    end-to-end through the real `make_loop_teardown` (the drain hook awaits the
    drain future; `quiesce` fires the stop trigger); the asyncio mechanic is
    pinned in isolation by `test_shutdown_drain_deadlock.py`.
    """
    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            _write_daemon_mode_config(
                temp_dir,
                router,
                monkeypatch,
                shutdown_grace_secs=DEADLOCK_REGRESSION_GRACE_SECS,
            )

            setup_done_queue: queue.Queue = queue.Queue()
            cleanup_ran = threading.Event()
            background_finally_ran = threading.Event()

            def run_node():
                async def setup_fn(_params, node_runner):
                    async def background_loop():
                        # A long-lived task like a generated emit loop that
                        # does NOT poll the token, so the drain hook is what
                        # cancels it. Its finally must run (cancelled and
                        # gathered) while the loop is still alive, before
                        # quiesce stops the loop.
                        try:
                            while True:
                                await asyncio.sleep(0.01)
                        finally:
                            background_finally_ran.set()

                    async def on_shutdown():
                        # Cooperative cleanup; proves the hook phase ran
                        # before the loop was torn down.
                        cleanup_ran.set()

                    node_runner.on_shutdown(on_shutdown)
                    setup_done_queue.put(True)
                    return [asyncio.create_task(background_loop())]

                NodeBuilder().run(setup_fn)

            runner_thread, error_queue = start_runner_thread(run_node)

            await asyncio.to_thread(setup_done_queue.get, timeout=5.0)

            messenger = await _connect_control_messenger(router)
            await _wait_for_service(
                messenger,
                SHUTDOWN_SERVICE,
                runner_thread,
                error_queue,
            )

            await _poll_test_node(messenger, SHUTDOWN_SERVICE, b"shutdown", 2.0)

            # Well below the grace: a deadlocked drain blocks the full
            # DEADLOCK_REGRESSION_GRACE_SECS and leaves the thread alive here.
            runner_thread.join(timeout=10.0)

    assert not runner_thread.is_alive(), (
        "node did not exit within 10s of a cooperative shutdown despite a "
        f"{DEADLOCK_REGRESSION_GRACE_SECS}s grace: the drain hook likely "
        "deadlocked and shutdown blocked until the grace window elapsed"
    )
    assert error_queue.empty(), f"Runner error: {error_queue.get_nowait()}"
    assert cleanup_ran.is_set(), "cooperative on_shutdown hook did not run"
    assert background_finally_ran.is_set(), (
        "the drain hook must cancel the background task and gather it (running "
        "its finally) while the loop is alive, before quiesce stops the loop"
    )


async def _stop_node_with_hooks(
    register_hooks: Callable[[NodeRunner], None],
    setup_is_async: bool,
    temp_dir: Path,
    monkeypatch: pytest.MonkeyPatch,
    manifest: str = PEPPY_CONFIG,
) -> None:
    """Run a standalone node whose setup calls `register_hooks`, stop it, and
    wait until its runner returned. A node whose setup is async has a running
    asyncio loop for its hooks; a node whose setup is a plain function has
    none."""
    monkeypatch.delenv(RUNTIME_CONFIG_VAR_NAME, raising=False)
    peppy_config_path = temp_dir / NODE_CONFIG_FILE
    peppy_config_path.write_text(manifest)
    token_queue: queue.Queue = queue.Queue()

    def plain_setup(_params, node_runner):
        register_hooks(node_runner)
        token_queue.put(node_runner.cancellation_token())

    async def async_setup(params, node_runner):
        plain_setup(params, node_runner)

    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        builder = (
            NodeBuilder()
            .with_config_path(str(peppy_config_path))
            .standalone(_standalone_config(router))
        )
        setup_fn = async_setup if setup_is_async else plain_setup
        runner_thread, error_queue = start_runner_thread(lambda: builder.run(setup_fn))
        cancellation_token: CancellationToken = await asyncio.to_thread(
            token_queue.get, timeout=5.0
        )
        cancellation_token.cancel()
        await asyncio.to_thread(runner_thread.join, timeout=10.0)

    assert not runner_thread.is_alive(), "Runner should have exited"
    assert error_queue.empty(), f"Runner error: {error_queue.get_nowait()}"


with_and_without_node_loop = pytest.mark.parametrize(
    "setup_is_async", [True, False], ids=["async_setup", "plain_setup"]
)


@with_and_without_node_loop
@pytest.mark.asyncio
async def test_shutdown_hook_may_be_any_kind_of_callable(
    setup_is_async, tmp_path, monkeypatch
):
    """Every kind of callback is called on a running loop, and what it returns
    is awaited there, be it a coroutine or another awaitable."""
    hook_markers: list = []

    def register_hooks(node_runner):
        def plain_hook():
            asyncio.get_running_loop()
            hook_markers.append("plain")

        async def async_hook():
            await asyncio.sleep(0)
            hook_markers.append("async")

        def awaitable_hook():
            return NonCoroutineAwaitable(hook_markers, "awaitable")

        node_runner.on_shutdown(plain_hook)
        node_runner.on_shutdown(async_hook)
        node_runner.on_shutdown(awaitable_hook)

    await _stop_node_with_hooks(register_hooks, setup_is_async, tmp_path, monkeypatch)

    # Reverse registration order: the hook registered last runs first.
    assert hook_markers == ["awaitable", "async", "plain"]


RIG_CONFIG = """{
  peppy_schema: "node/v1",
  manifest: {
    name: "test_node",
    tag: "v1",
    description: ["A test node with named endpoints."],
    implements: [
      { name: "camera", tag: "v1", link_id: "cameras", cardinality: "zero_or_more" },
    ],
  },
  interfaces: { topics: { emits: [{ link_id: "cameras", name: "frames" }] } },
  execution: {
    language: "python",
    parameters: { frequency_hz: "f64" },
    run_cmd: ["uv", "run"],
  },
}"""


@with_and_without_node_loop
@pytest.mark.asyncio
async def test_shutdown_hook_may_be_a_native_async_method(
    setup_is_async, tmp_path, monkeypatch
):
    """An async method of peppylib needs the running loop as soon as it is
    called. `withdraw` is over before the next hook runs, which then opens the
    same endpoints again: a group that is not withdrawn refuses that."""
    cameras = {"cameras": ["left", "right"]}
    # The end of the last reference to a group also withdraws it.
    groups: list = []

    def register_hooks(node_runner):
        def open_again():
            groups.append(node_runner.open_endpoints(None, cameras))

        rig = node_runner.open_endpoints(None, cameras)
        groups.append(rig)
        node_runner.on_shutdown(open_again)
        node_runner.on_shutdown(rig.withdraw)

    await _stop_node_with_hooks(
        register_hooks, setup_is_async, tmp_path, monkeypatch, RIG_CONFIG
    )

    assert len(groups) == 2, "the endpoints were not withdrawn by the hook"


@with_and_without_node_loop
@pytest.mark.asyncio
async def test_shutdown_hook_that_raises_is_reported_and_the_others_run(
    setup_is_async, tmp_path, monkeypatch, capfd
):
    """The error of a hook is printed and ends there, also a `SystemExit`,
    which asyncio passes on to the loop that runs the hook."""
    last_hook_ran = threading.Event()

    def register_hooks(node_runner):
        def plain_hook_raises():
            raise RuntimeError("plain failure")

        async def async_hook_raises():
            raise RuntimeError("async failure")

        def plain_hook_exits():
            sys.exit("plain exit")

        async def async_hook_exits():
            sys.exit("async exit")

        node_runner.on_shutdown(last_hook_ran.set)
        node_runner.on_shutdown(plain_hook_raises)
        node_runner.on_shutdown(async_hook_raises)
        node_runner.on_shutdown(plain_hook_exits)
        node_runner.on_shutdown(async_hook_exits)

    await _stop_node_with_hooks(register_hooks, setup_is_async, tmp_path, monkeypatch)

    assert last_hook_ran.is_set()
    reported = capfd.readouterr().err
    assert reported.count("peppy: shutdown hook raised:") == 4
    for error in (
        "RuntimeError: plain failure",
        "RuntimeError: async failure",
        "SystemExit: plain exit",
        "SystemExit: async exit",
    ):
        assert error in reported
