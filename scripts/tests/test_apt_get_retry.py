"""Tests of base_images/apt_get_retry.sh, the apt-get of a base image.

The script runs the apt-get of Ubuntu and runs it again when a download of
the command failed. Each test gives it a stand-in for that apt-get, which
plays one run after the other from the plan of the test, and a stand-in for
`sleep`, which records the pause and returns at once: no test waits.
test_apt_snapshot_in_docker.py runs the script with the apt-get of Ubuntu.
"""

from __future__ import annotations

import fcntl
import os
import select
import signal
import subprocess
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path

import pytest

from .helpers import (
    APT_GET_FAILED,
    APT_GET_PAUSES,
    APT_GET_TRIES,
    BASE_IMAGES_DIR,
    install_stand_in,
)
from .install_helpers import linux_only

APT_GET_RETRY_SCRIPT = BASE_IMAGES_DIR / "apt_get_retry.sh"
# No run of the script with the stand-ins waits: each ends in milliseconds.
_SCRIPT_MUST_END_SECONDS = 120

_DOWNLOAD_FAILURE = (
    "E: Failed to fetch https://snapshot.ubuntu.com/ubuntu/20261110T073833Z/pool/"
    "main/h/hello/hello_2.10_amd64.deb  503  Service Unavailable\n"
    "E: Unable to fetch some archives, maybe run apt-get update or try with "
    "--fix-missing?\n"
)
_UNKNOWN_PACKAGE = "E: Unable to locate package no-such-package\n"
# What apt prints for a mirror that refuses the connection.
_REFUSED_CONNECTION = (
    "Could not connect to archive.ubuntu.com:80 (185.125.190.81). - "
    "connect (111: Connection refused)"
)


def _failed_download(answer: str) -> str:
    """The line of apt for a package that the archive answered with *answer*."""
    return (
        "E: Failed to fetch http://archive.ubuntu.com/ubuntu/pool/main/h/hello/"
        f"hello_2.10_amd64.deb  {answer} [IP: 185.125.190.81 80]\n"
    )


# Stands in for the apt-get of Ubuntu. It records the arguments of each run,
# one argument per line, and plays the run of that number from the plan: what
# it writes on each output, and its exit status. With PEPPY_APT_CACHE, it
# records whether another process held the lock of that directory during
# the run.
_FAKE_APT_GET = """\
#!/bin/sh
run=$(($(cat "$FAKE_APT_RUNS") + 1))
echo "$run" > "$FAKE_APT_RUNS"
printf '%s\\n' "$@" > "$FAKE_APT_PLAN/arguments_$run"
if [ -n "${PEPPY_APT_CACHE:-}" ]; then
    if flock --nonblock "$PEPPY_APT_CACHE" true; then
        echo free > "$FAKE_APT_PLAN/lock_$run"
    else
        echo held > "$FAKE_APT_PLAN/lock_$run"
    fi
fi
cat "$FAKE_APT_PLAN/stdout_$run"
cat "$FAKE_APT_PLAN/stderr_$run" >&2
if [ -n "$FAKE_APT_LEAVES_A_PROCESS" ]; then
    # As a package that starts a service: the process keeps the error output
    # of apt-get, and lives after it.
    tail -f /dev/null > /dev/null < /dev/null &
    echo "$!" > "$FAKE_APT_LEAVES_A_PROCESS"
fi
exit "$(cat "$FAKE_APT_PLAN/status_$run")"
"""

# Stands in for sleep: records the pause, and returns at once.
_FAKE_SLEEP = """\
#!/bin/sh
echo "$1" >> "$FAKE_PAUSES"
"""


@dataclass(frozen=True)
class AptRun:
    """What one run of the stand-in for apt-get does."""

    status: int = 0
    stdout: str = ""
    stderr: str = ""


@dataclass(frozen=True)
class RetryResult:
    """What apt_get_retry.sh did with a plan of runs."""

    status: int
    stdout: str
    stderr: str
    runs: int
    pauses: list[str]
    arguments_of_each_run: list[list[str]]


@dataclass(frozen=True)
class StandIns:
    """The stand-ins of one test, and the environment of the script that
    runs them."""

    env: dict[str, str]
    plan_dir: Path
    runs_file: Path
    pauses_file: Path

    def runs(self) -> int:
        return int(self.runs_file.read_text(encoding="utf-8"))

    def result(self, status: int, stdout: str, stderr: str) -> RetryResult:
        runs = self.runs()
        return RetryResult(
            status=status,
            stdout=stdout,
            stderr=stderr,
            runs=runs,
            pauses=self.pauses_file.read_text(encoding="utf-8").split(),
            arguments_of_each_run=[
                (self.plan_dir / f"arguments_{number}")
                .read_text(encoding="utf-8")
                .splitlines()
                for number in range(1, runs + 1)
            ],
        )


def _stand_ins(
    tmp_path: Path,
    plan: Sequence[AptRun],
    left_process_file: Path | None = None,
    archives_dir: Path | None = None,
    mirror_list: str | None = None,
) -> StandIns:
    """The stand-ins for apt-get and sleep, where apt-get plays the runs of
    *plan* in their order.

    With *left_process_file*, each run of the stand-in leaves a process that
    holds its error output, and writes the id of that process into the file.
    With *archives_dir*, the script reads it as PEPPY_APT_CACHE. With
    *mirror_list*, the script reads it as the mirror list of apt; without it,
    there is no mirror list, as in the build of a base image.
    """
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    install_stand_in(bin_dir, "real-apt-get", _FAKE_APT_GET)
    install_stand_in(bin_dir, "sleep", _FAKE_SLEEP)

    plan_dir = tmp_path / "plan"
    plan_dir.mkdir()
    for number, run in enumerate(plan, start=1):
        (plan_dir / f"status_{number}").write_text(str(run.status), encoding="utf-8")
        (plan_dir / f"stdout_{number}").write_text(run.stdout, encoding="utf-8")
        (plan_dir / f"stderr_{number}").write_text(run.stderr, encoding="utf-8")
    runs_file = tmp_path / "runs"
    runs_file.write_text("0", encoding="utf-8")
    pauses_file = tmp_path / "pauses"
    pauses_file.touch()

    env = {
        "PATH": f"{bin_dir}{os.pathsep}{os.environ['PATH']}",
        "REAL_APT_GET": str(bin_dir / "real-apt-get"),
        "FAKE_APT_PLAN": str(plan_dir),
        "FAKE_APT_RUNS": str(runs_file),
        "FAKE_PAUSES": str(pauses_file),
        "FAKE_APT_LEAVES_A_PROCESS": str(left_process_file or ""),
    }
    if archives_dir is not None:
        env["PEPPY_APT_CACHE"] = str(archives_dir)
    apt_etc_dir = tmp_path / "etc-apt"
    apt_etc_dir.mkdir()
    env["APT_ETC_DIR"] = str(apt_etc_dir)
    if mirror_list is not None:
        (apt_etc_dir / "peppy-ubuntu-mirrors.txt").write_text(
            mirror_list, encoding="utf-8"
        )
    return StandIns(env, plan_dir, runs_file, pauses_file)


def _run_apt_get(
    tmp_path: Path,
    arguments: Sequence[str],
    plan: Sequence[AptRun],
    left_process_file: Path | None = None,
    archives_dir: Path | None = None,
    mirror_list: str | None = None,
) -> RetryResult:
    """Run apt_get_retry.sh with *arguments* and the stand-ins of
    `_stand_ins`, until it ends."""
    stand_ins = _stand_ins(tmp_path, plan, left_process_file, archives_dir, mirror_list)
    finished = subprocess.run(
        ["sh", str(APT_GET_RETRY_SCRIPT), *arguments],
        capture_output=True,
        text=True,
        check=False,
        # A script that waits for a process that does not end fails the test
        # in place of a run of the suite that does not end.
        timeout=_SCRIPT_MUST_END_SECONDS,
        env=stand_ins.env,
    )
    return stand_ins.result(finished.returncode, finished.stdout, finished.stderr)


def test_a_command_that_passes_runs_one_time(tmp_path: Path) -> None:
    result = _run_apt_get(
        tmp_path,
        ["install", "-y", "hello"],
        [AptRun(stdout="Setting up hello (2.10) ...\n", stderr="debconf: note\n")],
    )

    assert result.status == 0
    assert result.runs == 1
    assert result.pauses == []
    # Each output of apt-get stays on its own output.
    assert result.stdout == "Setting up hello (2.10) ...\n"
    assert result.stderr == "debconf: note\n"


def test_a_command_that_fails_for_another_cause_runs_one_time(tmp_path: Path) -> None:
    result = _run_apt_get(
        tmp_path,
        ["install", "-y", "no-such-package"],
        [AptRun(status=APT_GET_FAILED, stderr=_UNKNOWN_PACKAGE)],
    )

    assert result.status == APT_GET_FAILED
    assert result.runs == 1
    assert result.pauses == []
    assert result.stderr == _UNKNOWN_PACKAGE


def test_a_failed_download_runs_the_command_again(tmp_path: Path) -> None:
    result = _run_apt_get(
        tmp_path,
        ["install", "-y", "hello"],
        [
            AptRun(status=APT_GET_FAILED, stderr=_DOWNLOAD_FAILURE),
            AptRun(stdout="Setting up hello (2.10) ...\n"),
        ],
    )

    assert result.status == 0
    assert result.runs == 2
    assert result.pauses == APT_GET_PAUSES[:1]
    assert result.stdout == "Setting up hello (2.10) ...\n"
    assert result.stderr == (
        f"{_DOWNLOAD_FAILURE}"
        f"apt-get: a download failed: run 2 of {APT_GET_TRIES} of "
        "`apt-get install -y hello` starts in 5 seconds\n"
    )


def test_each_run_gets_the_arguments_as_they_were_given(tmp_path: Path) -> None:
    arguments = ["-o", "Dpkg::Options::=--force-confold now", "install", "-y", "a b"]

    result = _run_apt_get(
        tmp_path,
        arguments,
        [AptRun(status=APT_GET_FAILED, stderr=_DOWNLOAD_FAILURE), AptRun()],
    )

    assert result.arguments_of_each_run == [arguments, arguments]


def test_a_download_that_fails_in_each_run_ends_with_the_status_of_apt_get(
    tmp_path: Path,
) -> None:
    result = _run_apt_get(
        tmp_path,
        ["update"],
        [AptRun(status=APT_GET_FAILED, stderr=_DOWNLOAD_FAILURE)] * APT_GET_TRIES,
    )

    assert result.status == APT_GET_FAILED
    assert result.runs == APT_GET_TRIES
    assert result.pauses == APT_GET_PAUSES
    assert result.stderr.endswith(
        f"apt-get: a download failed in each of the {APT_GET_TRIES} runs of `apt-get update`\n"
    )


def test_a_new_run_that_fails_for_another_cause_ends_the_command(
    tmp_path: Path,
) -> None:
    # The error output of the first run holds a failed download. The script
    # judges each run from its own error output.
    result = _run_apt_get(
        tmp_path,
        ["install", "-y", "hello"],
        [
            AptRun(status=APT_GET_FAILED, stderr=_DOWNLOAD_FAILURE),
            AptRun(status=2, stderr="dpkg: error processing package hello\n"),
        ],
    )

    assert result.status == 2
    assert result.runs == 2
    assert result.pauses == APT_GET_PAUSES[:1]


def test_a_download_that_apt_reports_as_a_warning_starts_no_new_run(
    tmp_path: Path,
) -> None:
    # apt ends such a command as a success or for another cause: the line of
    # a failed download starts with `E:`.
    warning = "W: Failed to fetch https://example.com/dists/noble/InRelease\n"

    result = _run_apt_get(
        tmp_path,
        ["update"],
        [AptRun(status=APT_GET_FAILED, stderr=f"{warning}{_UNKNOWN_PACKAGE}")],
    )

    assert result.status == APT_GET_FAILED
    assert result.runs == 1
    assert result.pauses == []


@pytest.mark.parametrize(
    "answer",
    ["404  Not Found", "403  Forbidden", "400  Bad Request", "410  Gone"],
)
def test_an_answer_that_no_new_request_corrects_starts_no_new_run(
    tmp_path: Path, answer: str
) -> None:
    # The archive does not hold the file, or refuses the access: each new
    # request gets the same answer.
    result = _run_apt_get(
        tmp_path,
        ["install", "-y", "hello"],
        [AptRun(status=APT_GET_FAILED, stderr=_failed_download(answer))],
    )

    assert result.status == APT_GET_FAILED
    assert result.runs == 1
    assert result.pauses == []


@pytest.mark.parametrize(
    "answer",
    [
        "500  Internal Server Error",
        "502  Bad Gateway",
        "503  Service Unavailable",
        "504  Gateway Timeout",
        "408  Request Timeout",
        "429  Too Many Requests",
        _REFUSED_CONNECTION,
        "Connection timed out",
        "File has unexpected size (224 != 220). Mirror sync in progress?",
    ],
)
def test_an_answer_that_a_new_request_can_correct_starts_a_new_run(
    tmp_path: Path, answer: str
) -> None:
    result = _run_apt_get(
        tmp_path,
        ["install", "-y", "hello"],
        [
            AptRun(status=APT_GET_FAILED, stderr=_failed_download(answer)),
            AptRun(),
        ],
    )

    assert result.status == 0
    assert result.runs == 2
    assert result.pauses == APT_GET_PAUSES[:1]


def test_one_download_that_a_new_request_can_correct_starts_a_new_run(
    tmp_path: Path,
) -> None:
    # A run that did not get two files: the archive does not hold the first
    # one, and refused the second one for now.
    stderr = _failed_download("404  Not Found") + _failed_download(
        "503  Service Unavailable"
    )

    result = _run_apt_get(
        tmp_path,
        ["install", "-y", "hello"],
        [AptRun(status=APT_GET_FAILED, stderr=stderr), AptRun()],
    )

    assert result.runs == 2


def test_a_process_that_keeps_the_error_output_of_apt_get_does_not_hold_the_script(
    tmp_path: Path,
) -> None:
    # A package can start a process that lives after apt-get and holds its
    # error output. The script ends when apt-get ends. With a pipe for the
    # error output it would wait for that process, which does not end.
    left_process_file = tmp_path / "left_process"
    try:
        result = _run_apt_get(
            tmp_path,
            ["install", "-y", "hello"],
            [AptRun(stdout="Setting up hello (2.10) ...\n", stderr="note\n")],
            left_process_file=left_process_file,
        )
    finally:
        os.kill(int(left_process_file.read_text(encoding="utf-8")), signal.SIGKILL)

    assert result.status == 0
    assert result.stdout == "Setting up hello (2.10) ...\n"
    assert result.stderr == "note\n"


# flock(1), which the script runs with an archive directory, is a command of
# Linux, as in the images that the script runs in.
@linux_only
def test_each_run_keeps_package_files_in_the_archive_directory(tmp_path: Path) -> None:
    archives_dir = tmp_path / "cache" / "apt-cache"

    result = _run_apt_get(
        tmp_path,
        ["install", "-y", "hello"],
        [AptRun(status=APT_GET_FAILED, stderr=_DOWNLOAD_FAILURE), AptRun()],
        archives_dir=archives_dir,
    )

    assert result.status == 0
    with_archives = [
        "-o",
        f"Dir::Cache::Archives={archives_dir}/",
        "-o",
        "APT::Sandbox::User=root",
        "install",
        "-y",
        "hello",
    ]
    assert result.arguments_of_each_run == [with_archives, with_archives]
    # apt keeps its partial downloads in a directory that must exist.
    assert (archives_dir / "partial").is_dir()
    # The lines of the script name the command as the build wrote it.
    assert "of `apt-get install -y hello` starts in 5 seconds" in result.stderr
    # Each run holds the lock of the directory, which another build waits for.
    assert [
        (tmp_path / "plan" / f"lock_{number}").read_text(encoding="utf-8")
        for number in (1, 2)
    ] == ["held\n", "held\n"]


def test_an_archive_directory_that_cannot_be_made_leaves_the_package_files_in_the_build(
    tmp_path: Path,
) -> None:
    not_a_directory = tmp_path / "file"
    not_a_directory.write_text("", encoding="utf-8")
    archives_dir = not_a_directory / "apt-cache"

    result = _run_apt_get(
        tmp_path, ["install", "-y", "hello"], [AptRun()], archives_dir=archives_dir
    )

    assert result.status == 0
    assert result.arguments_of_each_run == [["install", "-y", "hello"]]
    assert f"apt-get: {archives_dir} cannot hold package files" in result.stderr


@linux_only
def test_a_run_waits_while_another_build_uses_the_archive_directory(
    tmp_path: Path,
) -> None:
    # apt stops at once when another process holds the lock of its archive
    # directory. Another build of the node holds the lock of the script.
    archives_dir = tmp_path / "apt-cache"
    archives_dir.mkdir()
    stand_ins = _stand_ins(tmp_path, [AptRun()], archives_dir=archives_dir)
    other_build = os.open(archives_dir, os.O_RDONLY)
    fcntl.flock(other_build, fcntl.LOCK_EX)
    try:
        script = subprocess.Popen(
            ["sh", str(APT_GET_RETRY_SCRIPT), "install", "-y", "hello"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=stand_ins.env,
        )
        ready, _, _ = select.select([script.stderr], [], [], _SCRIPT_MUST_END_SECONDS)
        assert ready, "the script wrote no line while the other build held the lock"
        assert script.stderr is not None
        waiting = script.stderr.readline()
    finally:
        os.close(other_build)
    _stdout, stderr = script.communicate(timeout=_SCRIPT_MUST_END_SECONDS)

    assert waiting == f"apt-get: waiting for another build that uses {archives_dir}\n"
    assert script.returncode == 0, stderr
    assert stand_ins.runs() == 1


@linux_only
def test_a_process_that_a_package_starts_does_not_hold_the_archive_directory(
    tmp_path: Path,
) -> None:
    # A process that held the lock after apt-get ends would make the next
    # apt-get command of the build wait for it, which does not end.
    archives_dir = tmp_path / "apt-cache"
    left_process_file = tmp_path / "left_process"
    try:
        result = _run_apt_get(
            tmp_path,
            ["install", "-y", "hello"],
            [AptRun()],
            left_process_file=left_process_file,
            archives_dir=archives_dir,
        )
        next_command = os.open(archives_dir, os.O_RDONLY)
        try:
            fcntl.flock(next_command, fcntl.LOCK_EX | fcntl.LOCK_NB)
        finally:
            os.close(next_command)
    finally:
        os.kill(int(left_process_file.read_text(encoding="utf-8")), signal.SIGKILL)

    assert result.status == 0


def test_an_archive_directory_that_flock_cannot_lock_leaves_the_package_files_in_the_build(
    tmp_path: Path,
) -> None:
    # flock(1) exits with 66 when it cannot open the file to lock.
    archives_dir = tmp_path / "apt-cache"
    stand_in_dir = tmp_path / "flock-bin"
    stand_in_dir.mkdir()
    install_stand_in(stand_in_dir, "flock", "#!/bin/sh\nexit 66\n")
    stand_ins = _stand_ins(tmp_path, [AptRun()], archives_dir=archives_dir)
    env = {
        **stand_ins.env,
        "PATH": f"{stand_in_dir}{os.pathsep}{stand_ins.env['PATH']}",
    }

    finished = subprocess.run(
        ["sh", str(APT_GET_RETRY_SCRIPT), "install", "-y", "hello"],
        capture_output=True,
        text=True,
        check=False,
        timeout=_SCRIPT_MUST_END_SECONDS,
        env=env,
    )
    result = stand_ins.result(finished.returncode, finished.stdout, finished.stderr)

    assert result.status == 0
    assert result.arguments_of_each_run == [["install", "-y", "hello"]]
    assert f"apt-get: {archives_dir} cannot hold package files" in result.stderr


_SNAPSHOT_URI = "https://snapshot.ubuntu.com/ubuntu/20261110T073833Z/"
_REGULAR_URI = "http://archive.ubuntu.com/ubuntu/"
# The mirror list of apt_snapshot.sh with the snapshot selected, and with the
# regular mirror selected.
_SNAPSHOT_MIRROR_LIST = (
    f"{_REGULAR_URI}\tpriority:1 type:deb\n{_SNAPSHOT_URI}\tpriority:2\n"
)
_REGULAR_MIRROR_LIST = f"{_REGULAR_URI}\n"


def _failed_fetch(uri: str, answer: str) -> str:
    return f"E: Failed to fetch {uri}  {answer} [IP: 185.125.190.81 443]\n"


@pytest.mark.parametrize(
    ("mirror_list", "uri", "runs"),
    [
        # apt gives the 404 of the regular mirror, the first, with the URI of
        # the snapshot, the last: the snapshot can serve the file.
        pytest.param(
            _SNAPSHOT_MIRROR_LIST,
            f"{_SNAPSHOT_URI}pool/main/h/hello/hello_2.10_amd64.deb",
            2,
            id="package-file-of-two-mirrors",
        ),
        # A 404 under the first mirror is the answer of that mirror alone.
        pytest.param(
            _SNAPSHOT_MIRROR_LIST,
            f"{_REGULAR_URI}pool/main/h/hello/hello_2.10_amd64.deb",
            1,
            id="package-file-of-the-first-of-two-mirrors",
        ),
        pytest.param(
            None,
            f"{_SNAPSHOT_URI}pool/main/h/hello/hello_2.10_amd64.deb",
            1,
            id="package-file-with-no-mirror-list",
        ),
        pytest.param(
            _REGULAR_MIRROR_LIST,
            f"{_REGULAR_URI}pool/main/h/hello/hello_2.10_amd64.deb",
            1,
            id="package-file-of-one-mirror",
        ),
        # The regular mirror serves no index: the 404 is the one of the
        # snapshot.
        pytest.param(
            _SNAPSHOT_MIRROR_LIST,
            f"{_SNAPSHOT_URI}dists/noble/main/binary-amd64/Packages.xz",
            1,
            id="index-of-two-mirrors",
        ),
        pytest.param(
            _SNAPSHOT_MIRROR_LIST,
            "https://ppa.launchpadcontent.net/a/b/ubuntu/pool/main/h/hello/hello_1_amd64.deb",
            1,
            id="package-file-of-another-repository",
        ),
    ],
)
def test_a_404_starts_a_new_run_for_a_package_file_of_several_mirrors_alone(
    tmp_path: Path, mirror_list: str | None, uri: str, runs: int
) -> None:
    result = _run_apt_get(
        tmp_path,
        ["install", "-y", "hello"],
        [
            AptRun(status=APT_GET_FAILED, stderr=_failed_fetch(uri, "404  Not Found")),
            AptRun(),
        ],
        mirror_list=mirror_list,
    )

    assert result.runs == runs
