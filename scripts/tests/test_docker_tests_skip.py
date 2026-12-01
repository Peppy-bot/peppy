"""Tests of the rule that skips the tests that need Docker.

The rule asks the `docker` command of the machine. Each test here puts a
directory first on PATH that holds a stand-in for that command, or no
command, so no test needs the Docker of this machine.
"""

from __future__ import annotations

from dataclasses import dataclass, field
from pathlib import Path

import pytest

from .helpers import (
    DOCKER_MARK,
    DOCKER_REQUIRED_VARIABLE,
    docker_fault,
    install_stand_in,
    skip_docker_tests,
)

# A `docker` that answers `docker info`, and one that does not, as a stopped
# daemon. Each writes the command it got into the file `calls` next to it,
# with the shell alone: PATH holds no other command.
_DOCKER_ANSWERS = '#!/bin/sh\necho "$*" >> "${0%/*}/calls"\n'
_DOCKER_DOES_NOT_ANSWER = _DOCKER_ANSWERS + "exit 1\n"
# A `docker` that the system cannot start: its interpreter does not exist.
_DOCKER_DOES_NOT_START = "#!/no/such/interpreter\n"

_NO_DOCKER = "this machine has no Docker"
_DOCKER_DOES_NOT_ANSWER_FAULT = (
    "the Docker of this machine does not answer `docker info`"
)


@dataclass
class _CollectedTest:
    """A collected test, as far as the skip rule reads it and marks it."""

    marks: frozenset[str]
    added: list[pytest.MarkDecorator] = field(default_factory=list)

    def get_closest_marker(self, name: str) -> str | None:
        return name if name in self.marks else None

    def add_marker(self, marker: pytest.MarkDecorator) -> None:
        self.added.append(marker)

    @property
    def skip_reasons(self) -> list[str]:
        assert all(marker.name == "skip" for marker in self.added)
        return [marker.kwargs["reason"] for marker in self.added]


def _docker_test() -> _CollectedTest:
    return _CollectedTest(frozenset({DOCKER_MARK}))


def _mocked_test() -> _CollectedTest:
    return _CollectedTest(frozenset())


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


def test_a_docker_that_does_not_answer_cannot_run_a_container(bin_dir: Path) -> None:
    install_stand_in(bin_dir, "docker", _DOCKER_DOES_NOT_ANSWER)

    assert docker_fault() == _DOCKER_DOES_NOT_ANSWER_FAULT
    assert _docker_calls(bin_dir) == ["info"]


def test_a_docker_command_that_does_not_start_cannot_run_a_container(
    bin_dir: Path,
) -> None:
    install_stand_in(bin_dir, "docker", _DOCKER_DOES_NOT_START)

    fault = docker_fault()

    assert fault is not None
    assert fault.startswith("the `docker` command of this machine does not start (")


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
def test_the_docker_tests_skip_on_a_machine_that_cannot_run_a_container(
    bin_dir: Path, docker: str | None, fault: str
) -> None:
    if docker is not None:
        install_stand_in(bin_dir, "docker", docker)
    docker_test, mocked_test = _docker_test(), _mocked_test()

    skip_docker_tests([docker_test, mocked_test])

    assert docker_test.skip_reasons == [
        f"{fault}; {DOCKER_REQUIRED_VARIABLE}=1 makes these tests fail in place "
        "of a skip"
    ]
    assert mocked_test.added == []


def test_the_docker_tests_run_on_a_machine_whose_docker_answers(bin_dir: Path) -> None:
    install_stand_in(bin_dir, "docker", _DOCKER_ANSWERS)
    docker_test = _docker_test()

    skip_docker_tests([docker_test])

    assert docker_test.added == []


@pytest.mark.parametrize(
    "docker",
    [None, _DOCKER_DOES_NOT_ANSWER],
    ids=["no docker command", "docker does not answer"],
)
def test_where_the_docker_tests_must_run_they_do_not_skip(
    bin_dir: Path, monkeypatch: pytest.MonkeyPatch, docker: str | None
) -> None:
    if docker is not None:
        install_stand_in(bin_dir, "docker", docker)
    monkeypatch.setenv(DOCKER_REQUIRED_VARIABLE, "1")
    docker_test = _docker_test()

    skip_docker_tests([docker_test])

    assert docker_test.added == []
    # The tests run and fail there, so nothing asks Docker first.
    assert _docker_calls(bin_dir) == []


def test_a_collection_with_no_docker_test_does_not_ask_docker(bin_dir: Path) -> None:
    install_stand_in(bin_dir, "docker", _DOCKER_DOES_NOT_ANSWER)
    mocked_test = _mocked_test()

    skip_docker_tests([mocked_test])

    assert mocked_test.added == []
    assert _docker_calls(bin_dir) == []
