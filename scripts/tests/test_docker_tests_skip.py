"""Tests of the rule that skips the tests that need Docker.

The rule asks the `docker` command of the machine. Each test here puts a
directory on PATH that holds a stand-in for that command, or no command, so
no test needs the Docker of this machine.
"""

from __future__ import annotations

import os
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

import pytest

from .helpers import (
    DOCKER_MARK,
    DOCKER_REQUIRED_VARIABLE,
    docker_fault,
    install_stand_in,
    skip_unless_docker_runs,
)
from .install_helpers import linux_only

# Where the suite runs from (see run_tests.sh).
_SCRIPTS_DIR = Path(__file__).resolve().parent.parent
# The file of the Docker tests, from that directory.
_DOCKER_TESTS = "tests/test_apt_snapshot_in_docker.py"

# A `docker` that answers `docker info`, and one that does not, as a stopped
# daemon. Each writes the command it got into the file `calls` next to it,
# with the shell alone: PATH can hold no other command.
_DOCKER_ANSWERS = '#!/bin/sh\necho "$*" >> "${0%/*}/calls"\n'
_DOCKER_DOES_NOT_ANSWER = _DOCKER_ANSWERS + "exit 1\n"
# A `docker` that the system cannot start: its interpreter does not exist.
_DOCKER_DOES_NOT_START = "#!/no/such/interpreter\n"

_NO_DOCKER = "this machine has no Docker"
_DOCKER_DOES_NOT_ANSWER_FAULT = (
    "the Docker of this machine does not answer `docker info`"
)


def _skip_reason(fault: str) -> str:
    return (
        f"{fault}; {DOCKER_REQUIRED_VARIABLE}=1 makes these tests fail in place "
        "of a skip"
    )


@dataclass(frozen=True)
class _Test:
    """A test, as far as the skip rule reads it."""

    marks: frozenset[str]

    def get_closest_marker(self, name: str) -> str | None:
        return name if name in self.marks else None


_DOCKER_TEST = _Test(frozenset({DOCKER_MARK}))
_MOCKED_TEST = _Test(frozenset())


def _docker_calls(bin_dir: Path) -> list[str]:
    """The commands that the stand-in `docker` of *bin_dir* got."""
    calls = bin_dir / "calls"
    return calls.read_text(encoding="utf-8").splitlines() if calls.exists() else []


@pytest.fixture()
def bin_dir(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    """The only directory on PATH, empty: a machine with no Docker. The
    tests may run where the environment says that the Docker tests must run,
    so the variable is not set."""
    monkeypatch.setenv("PATH", str(tmp_path))
    monkeypatch.delenv(DOCKER_REQUIRED_VARIABLE, raising=False)
    return tmp_path


def test_a_machine_with_no_docker_command_cannot_run_a_container(
    bin_dir: Path,
) -> None:
    assert docker_fault() == _NO_DOCKER


def test_a_docker_command_that_does_not_start_cannot_run_a_container(
    bin_dir: Path,
) -> None:
    install_stand_in(bin_dir, "docker", _DOCKER_DOES_NOT_START)

    fault = docker_fault()

    assert fault is not None
    assert fault.startswith("the `docker` command of this machine does not start (")


def test_a_docker_that_does_not_answer_cannot_run_a_container(bin_dir: Path) -> None:
    install_stand_in(bin_dir, "docker", _DOCKER_DOES_NOT_ANSWER)

    assert docker_fault() == _DOCKER_DOES_NOT_ANSWER_FAULT
    assert _docker_calls(bin_dir) == ["info"]


def test_a_docker_that_answers_can_run_a_container(bin_dir: Path) -> None:
    install_stand_in(bin_dir, "docker", _DOCKER_ANSWERS)

    assert docker_fault() is None
    assert _docker_calls(bin_dir) == ["info"]


@pytest.mark.parametrize(
    ("docker", "fault"),
    [
        (None, _NO_DOCKER),
        (_DOCKER_DOES_NOT_ANSWER, _DOCKER_DOES_NOT_ANSWER_FAULT),
    ],
    ids=["no docker command", "docker does not answer"],
)
def test_a_docker_test_skips_on_a_machine_that_cannot_run_a_container(
    bin_dir: Path, docker: str | None, fault: str
) -> None:
    if docker is not None:
        install_stand_in(bin_dir, "docker", docker)

    with pytest.raises(pytest.skip.Exception) as skipped:
        skip_unless_docker_runs(_DOCKER_TEST)

    assert str(skipped.value) == _skip_reason(fault)


def test_a_docker_test_runs_on_a_machine_whose_docker_answers(bin_dir: Path) -> None:
    install_stand_in(bin_dir, "docker", _DOCKER_ANSWERS)

    skip_unless_docker_runs(_DOCKER_TEST)

    assert _docker_calls(bin_dir) == ["info"]


@pytest.mark.parametrize(
    "docker",
    [None, _DOCKER_DOES_NOT_ANSWER],
    ids=["no docker command", "docker does not answer"],
)
def test_where_the_docker_tests_must_run_a_docker_test_does_not_skip(
    bin_dir: Path, monkeypatch: pytest.MonkeyPatch, docker: str | None
) -> None:
    if docker is not None:
        install_stand_in(bin_dir, "docker", docker)
    monkeypatch.setenv(DOCKER_REQUIRED_VARIABLE, "1")

    skip_unless_docker_runs(_DOCKER_TEST)

    # The test runs and fails there, so nothing asks Docker first.
    assert _docker_calls(bin_dir) == []


def test_a_test_that_needs_no_docker_does_not_ask_docker(bin_dir: Path) -> None:
    install_stand_in(bin_dir, "docker", _DOCKER_DOES_NOT_ANSWER)

    skip_unless_docker_runs(_MOCKED_TEST)

    assert _docker_calls(bin_dir) == []


def _run_the_docker_tests_file(
    bin_dir: Path, selection: str
) -> subprocess.CompletedProcess[str]:
    """Run pytest on the file of the Docker tests with the marks *selection*,
    as the suite runs, on a machine whose `docker` is the stand-in of
    *bin_dir*. The other commands of this machine stay on PATH."""
    environment = {
        name: value
        for name, value in os.environ.items()
        if name != DOCKER_REQUIRED_VARIABLE
    }
    environment["PATH"] = f"{bin_dir}{os.pathsep}{os.environ['PATH']}"
    return subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            _DOCKER_TESTS,
            "-m",
            selection,
            "-rs",
            "-p",
            "no:cacheprovider",
        ],
        cwd=_SCRIPTS_DIR,
        env=environment,
        capture_output=True,
        text=True,
        check=False,
    )


def test_a_run_that_deselects_the_docker_tests_does_not_ask_docker(
    tmp_path: Path,
) -> None:
    install_stand_in(tmp_path, "docker", _DOCKER_DOES_NOT_ANSWER)

    finished = _run_the_docker_tests_file(tmp_path, f"not {DOCKER_MARK}")

    output = finished.stdout + finished.stderr
    assert finished.returncode == pytest.ExitCode.NO_TESTS_COLLECTED, output
    assert _docker_calls(tmp_path) == []


# On another system the mark `linux_only` skips each Docker test, and such a
# test does not ask Docker.
@linux_only
def test_a_run_of_the_docker_tests_skips_each_one_when_docker_does_not_answer(
    tmp_path: Path,
) -> None:
    install_stand_in(tmp_path, "docker", _DOCKER_DOES_NOT_ANSWER)

    finished = _run_the_docker_tests_file(tmp_path, DOCKER_MARK)

    output = finished.stdout + finished.stderr
    assert finished.returncode == pytest.ExitCode.OK, output
    assert _skip_reason(_DOCKER_DOES_NOT_ANSWER_FAULT) in finished.stdout, output
    summary = finished.stdout.strip().splitlines()[-1]
    assert "skipped" in summary, output
    assert "passed" not in summary and "failed" not in summary, output
    # Each Docker test asked Docker, and no test started a container.
    assert set(_docker_calls(tmp_path)) == {"info"}
