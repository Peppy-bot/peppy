"""Helpers the release script tests share."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from collections.abc import Callable, Iterable, Mapping, Sequence
from pathlib import Path
from unittest.mock import MagicMock

import pytest

from functions.hub_ci import resolve

# The build context of the base images, which holds apt_snapshot.sh and
# apt_get_retry.sh.
BASE_IMAGES_DIR = Path(__file__).resolve().parent.parent / "base_images"

# The exit status of an apt-get command that failed.
APT_GET_FAILED = 100
# The pauses of base_images/apt_get_retry.sh before its runs 2 to 8, in
# seconds, and the runs of a command at most.
APT_GET_PAUSES = ["5", "10", "20", "30", "30", "30", "30"]
APT_GET_TRIES = len(APT_GET_PAUSES) + 1

# Set to 1 where the tests that need Docker must run: a machine that cannot
# run a container with Docker then fails them. The CI job of the release
# scripts sets it.
DOCKER_REQUIRED_VARIABLE = "PEPPY_DOCKER_TESTS_REQUIRED"
# The mark of the tests that run a container with Docker (see conftest).
DOCKER_MARK = "docker"


def docker_fault() -> str | None:
    """Why this machine cannot run a container with Docker, or None when it
    can. A machine cannot when it has no `docker` command, when that command
    does not start, or when its Docker does not answer `docker info`: the
    daemon does not run, or it refuses the user of the tests."""
    if shutil.which("docker") is None:
        return "this machine has no Docker"
    try:
        answer = subprocess.run(["docker", "info"], capture_output=True, check=False)
    except OSError as error:
        return f"the `docker` command of this machine does not start ({error})"
    if answer.returncode != 0:
        return "the Docker of this machine does not answer `docker info`"
    return None


def docker_tests_skip_reason() -> str | None:
    """Why the tests that need Docker skip on this machine, or None when
    they run. They run where the environment says that they must, also on a
    machine that cannot run a container: they fail there."""
    if os.environ.get(DOCKER_REQUIRED_VARIABLE) == "1":
        return None
    fault = docker_fault()
    if fault is None:
        return None
    return (
        f"{fault}; {DOCKER_REQUIRED_VARIABLE}=1 makes these tests fail in place "
        "of a skip"
    )


def skip_marked(items: Iterable[pytest.Item], mark: str, reason: str) -> None:
    """Skip each test of *items* that has *mark*, with *reason*."""
    skip = pytest.mark.skip(reason=reason)
    for item in items:
        if item.get_closest_marker(mark):
            item.add_marker(skip)


def skip_docker_tests(items: Sequence[pytest.Item]) -> None:
    """Skip the tests of *items* that need Docker when this machine cannot
    run them. A collection with no such test does not ask Docker."""
    if not any(item.get_closest_marker(DOCKER_MARK) for item in items):
        return
    reason = docker_tests_skip_reason()
    if reason is None:
        return
    skip_marked(items, DOCKER_MARK, reason)


def install_stand_in(bin_dir: Path, name: str, script: str) -> None:
    """Write *script* as the command *name* of *bin_dir*: a test puts that
    directory first on PATH to stand in for a command of the system."""
    command = bin_dir / name
    command.write_text(script, encoding="utf-8")
    command.chmod(0o755)


# A commit of its own for each hub, by hub name, in the order of the hubs.
HUB_COMMITS = {
    hub.name: f"{index:x}" * 40 for index, hub in enumerate(resolve.HUBS, start=10)
}


def hub_set_document(refs: Mapping[str, str] | None = None) -> dict:
    """A hub set as the hub-set job records it: every hub at its commit of
    HUB_COMMITS, and at the ref *refs* names for it, else at `main`."""
    refs = refs or {}
    return {
        "hubs": {
            name: {"ref": refs.get(name, "main"), "commit": commit}
            for name, commit in HUB_COMMITS.items()
        }
    }


def ancestry_resolver(
    ancestry: Mapping[tuple[str, str], bool],
) -> Callable[[str, str], bool]:
    """An is_ancestor stub answering the given (ancestor, descendant) pairs;
    any other pair raises KeyError."""
    return lambda ancestor, descendant: ancestry[(ancestor, descendant)]


def claude_answer(structured: object, returncode: int = 0) -> MagicMock:
    """A claude run that exits with *returncode* and whose JSON envelope
    carries *structured* as its structured output."""
    mock = MagicMock()
    mock.returncode = returncode
    mock.stdout = json.dumps(
        {
            "type": "result",
            "result": json.dumps(structured),
            "structured_output": structured,
        }
    )
    mock.stderr = ""
    return mock


def flag_value(cmd: Sequence[str], flag: str) -> str:
    """Return the argv element following *flag* in *cmd*."""
    assert flag in cmd, f"{flag} not in {cmd}"
    return cmd[cmd.index(flag) + 1]


def unwrapped(text: str) -> str:
    """*text* on one line, every run of whitespace a single space: what the
    console printed, without the line breaks it wrapped the text at."""
    return " ".join(text.split())


class FakeTime:
    """A clock that moves only when the code under test sleeps, and the sleep
    that moves it. Each sleep is recorded."""

    def __init__(self) -> None:
        self.now = 0.0
        self.sleeps: list[float] = []

    def clock(self) -> float:
        return self.now

    def sleep(self, seconds: float) -> None:
        self.sleeps.append(seconds)
        self.now += seconds
