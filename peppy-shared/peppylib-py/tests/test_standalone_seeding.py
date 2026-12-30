"""
Tests for the daemon-less seeding builders on StandaloneConfig.

A standalone node has no daemon to hand it a boot config, so
`with_bound_producer`, `with_bound_producer_in_copy` and
`with_vacant_producer_slot` stand in for the links that a launch would resolve.
Python exposes the same set as Rust, so a node developed in either language
runs standalone on the same terms.

Python equivalent of the standalone seeding tests in
peppy-shared/peppylib-rs/src/runtime/processor.rs.
"""

import asyncio
import queue
import tempfile
from pathlib import Path

import pytest
from common import start_runner_thread

from peppylib import HonezdInstance
from peppylib.config import NODE_CONFIG_FILE, RUNTIME_CONFIG_VAR_NAME
from peppylib.runtime import NodeBuilder, StandaloneConfig

# One consumer slot of each cardinality whose seeding rules differ.
SEEDED_SLOTS_CONFIG = """{
  peppy_schema: "node/v1",
  manifest: {
    name: "test_node",
    tag: "v1",
    description: ["A test node."],
    depends_on: {
      nodes: [
        { name: "camera", tag: "v1", link_id: "main" },
        { name: "camera", tag: "v1", link_id: "wrist_camera", cardinality: "zero_or_one" },
        { name: "camera", tag: "v1", link_id: "spare_cameras", cardinality: "zero_or_more" }
      ]
    }
  },
  execution: {
    language: "python",
    parameters: {
      frequency_hz: "f64"
    },
    run_cmd: ["uv", "run"]
  },
}"""


def _seeded_config(router) -> StandaloneConfig:
    """A producer for each slot that needs one, and one slot written vacant."""
    return (
        StandaloneConfig()
        .with_parameters({"frequency_hz": 10.0})
        .with_messaging(router.host, router.port)
        .with_instance_id("standalone_1")
        .with_bound_producer("main", "core_x", "camera_1")
        .with_vacant_producer_slot("wrist_camera")
    )


def _run_standalone(peppy_config_path: str, standalone_config, setup_fn):
    """Run a node on its own thread and hand back its result and error queues."""
    result_queue: queue.Queue = queue.Queue()

    def run_node():
        def wrapped(params, node_runner):
            try:
                setup_fn(params, node_runner, result_queue)
            finally:
                result_queue.put(("token", node_runner.cancellation_token()))

        (
            NodeBuilder()
            .with_config_path(peppy_config_path)
            .standalone(standalone_config)
            .run(wrapped)
        )

    thread, error_queue = start_runner_thread(run_node)
    return thread, result_queue, error_queue


async def _collect(thread, results: queue.Queue) -> dict:
    """Every value the setup put on `results`, keyed as it put them, then the
    runner joined. The cancellation token is put in a `finally`, so it always
    arrives last: draining until it does never hangs or truncates as slots
    are added."""
    seen = {}
    while True:
        key, value = await asyncio.to_thread(results.get, timeout=10.0)
        if key == "token":
            value.cancel()
            break
        seen[key] = value
    thread.join(timeout=10.0)
    return seen


@pytest.mark.asyncio
async def test_standalone_bound_members_carry_their_copy(monkeypatch):
    """A producer seeded in a copy reads back with that copy, beside one seeded
    outside any, in call order."""
    monkeypatch.delenv(RUNTIME_CONFIG_VAR_NAME, raising=False)
    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            peppy_config_path = str(Path(temp_dir) / NODE_CONFIG_FILE)
            Path(peppy_config_path).write_text(SEEDED_SLOTS_CONFIG)
            seeded = (
                _seeded_config(router)
                .with_bound_producer("spare_cameras", "core_x", "hub_cam")
                .with_bound_producer_in_copy("spare_cameras", "core_y", "bravo", "cam")
            )

            def setup_fn(params, node_runner, results):
                results.put(("producers", node_runner.bound_producers("spare_cameras")))
                results.put(("members", node_runner.bound_members("spare_cameras")))

            thread, results, errors = _run_standalone(
                peppy_config_path, seeded, setup_fn
            )
            seen = await _collect(thread, results)

    assert errors.empty(), f"Runner error: {errors.get_nowait()}"
    assert [cam.instance_id for cam in seen["producers"]] == ["hub_cam", "bravo_cam"]
    assert [
        (m.producer.instance_id, m.copy and (m.copy.name, m.copy.instance_id))
        for m in seen["members"]
    ] == [
        ("hub_cam", None),
        ("bravo_cam", ("bravo", "cam")),
    ]


@pytest.mark.asyncio
async def test_standalone_seeds_every_slot(monkeypatch):
    """Each slot reads back what it seeded."""
    monkeypatch.delenv(RUNTIME_CONFIG_VAR_NAME, raising=False)
    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            peppy_config_path = str(Path(temp_dir) / NODE_CONFIG_FILE)
            Path(peppy_config_path).write_text(SEEDED_SLOTS_CONFIG)

            def setup_fn(params, node_runner, results):
                assert params.frequency_hz == 10.0

                # The sole producer, the vacant slot, and the zero_or_more slot
                # left unseeded entirely.
                results.put(("main", node_runner.bound_producer("main")))
                results.put(
                    ("wrist", node_runner.optional_bound_producer("wrist_camera"))
                )
                results.put(
                    ("spare_cams", node_runner.bound_producers("spare_cameras"))
                )
                results.put(
                    ("spare_members", node_runner.bound_members("spare_cameras"))
                )

            thread, results, errors = _run_standalone(
                peppy_config_path, _seeded_config(router), setup_fn
            )

            seen = await _collect(thread, results)

    assert errors.empty(), f"Runner error: {errors.get_nowait()}"

    assert seen["main"].instance_id == "camera_1"
    assert seen["wrist"] is None, "a vacant zero_or_one slot binds nothing"
    assert seen["spare_cams"] == [], "an unseeded zero_or_more slot binds nothing"
    assert seen["spare_members"] == [], "and holds no member"


@pytest.mark.asyncio
async def test_standalone_unseeded_one_slot_fails_startup(monkeypatch):
    """A `one` slot has no empty state, so leaving it unseeded is fatal.

    The same rule a daemon launch enforces at plan time, applied to the builder
    that stands in for it.
    """
    monkeypatch.delenv(RUNTIME_CONFIG_VAR_NAME, raising=False)
    async with await HonezdInstance.start_ephemeral("127.0.0.1") as router:
        with tempfile.TemporaryDirectory() as temp_dir:
            peppy_config_path = str(Path(temp_dir) / NODE_CONFIG_FILE)
            Path(peppy_config_path).write_text(SEEDED_SLOTS_CONFIG)

            unseeded = (
                StandaloneConfig()
                .with_parameters({"frequency_hz": 10.0})
                .with_messaging(router.host, router.port)
                .with_instance_id("standalone_1")
                .with_vacant_producer_slot("wrist_camera")
            )

            def setup_fn(params, node_runner, results):  # pragma: no cover
                raise AssertionError("setup must not run when startup fails")

            thread, _results, errors = _run_standalone(
                peppy_config_path, unseeded, setup_fn
            )
            thread.join(timeout=10.0)

    assert not thread.is_alive(), "the runner should have exited"
    assert not errors.empty(), "an unseeded `one` slot must fail startup"
    message = str(errors.get_nowait())
    assert "main" in message, message
