"""Tests for functions.release_install_check.

The archive is a stand-in whose `peppy` is a shell script that records how it
is called and prints what a case looks for in the log. Its daemon writes its
state file once it has recorded its start, so each check waits for that file
as it waits for a real daemon, and the record of a command never precedes the
record of the daemon it ran with. The checkout of each hub at its commit and
the staging of the private hubs are stand-ins too. The cases of the wait
itself run on a fake clock and a fake sleep, and the stop of the daemon on
real processes that either stop on SIGTERM or ignore it. No result depends on
how fast the host is.
"""

from __future__ import annotations

import io
import json
import os
import select
import signal
import subprocess
import tarfile
import time
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path
from unittest.mock import patch

import pytest

from functions.cli import ReleaseError
from functions.hub_ci import resolve
from functions.release_install_check import (
    DAEMON_STATE_FILE,
    PRIVATE_HUBS_HOME,
    PUBLIC_HUBS_HOME,
    check_hub_set,
    run_hub_set_check,
    run_install_check,
    stop_daemon,
    wait_for_daemon,
)

from .helpers import HUB_COMMITS, FakeTime, hub_set_document

# Each command records its arguments, its PEPPY_HOME, its messaging port and
# whether its environment holds the token of the private hubs. It prints a
# line and warns a line that name it and the PEPPY_HOME it runs with, so a
# case can tell whose output reached the log. The daemon's lines go to its
# log, and it serves, as its state file says, only after them and after the
# record of its start.
FAKE_PEPPY = """#!/bin/sh
echo "$* | PEPPY_HOME=$PEPPY_HOME | PEPPY_MESSAGING_PORT=$PEPPY_MESSAGING_PORT | token=${PRIVATE_HUBS_TOKEN+held}" >> "$FAKE_PEPPY_CALLS"
home="$(basename "$PEPPY_HOME")"
echo "peppy $1 $2 prints with $home"
echo "peppy $1 $2 warns with $home" >&2
case "$1 $2" in
  "container setup") exit "${FAKE_SETUP_STATUS:-0}" ;;
  "service serve")
    : > "$PEPPY_HOME/$FAKE_DAEMON_STATE_FILE"
    exec sleep 1000 ;;
  "repo refresh")
    case " ${FAKE_FAILING_REFRESHES:-} " in
      *" $home "*) exit 1 ;;
    esac
    exit 0 ;;
  "repo index")
    case " ${FAKE_FAILING_INDEXES:-} " in
      *" $(basename "$3") "*) exit 1 ;;
    esac
    exit 0 ;;
esac
exit 64
"""

HUB_SET = resolve.parse_release_set(json.dumps(hub_set_document()))
PUBLIC_HUBS = [
    resolved.hub
    for resolved in HUB_SET.hubs
    if resolved.hub.visibility is resolve.Visibility.PUBLIC
]
PRIVATE_HUBS = list(resolve.PRIVATE_HUBS)
TOKEN = resolve.PrivateHubsToken("the-token-of-the-private-hubs")


def _archive(tmp_path: Path, peppy: str | None = FAKE_PEPPY) -> Path:
    """A release archive whose bin/peppy is *peppy*, as a build packs it."""
    archive = tmp_path / "peppy-x86_64-unknown-linux-gnu.tgz"
    with tarfile.open(archive, "w:gz") as tar:
        if peppy is not None:
            data = peppy.encode()
            member = tarfile.TarInfo("./bin/peppy")
            member.size = len(data)
            member.mode = 0o755
            tar.addfile(member, io.BytesIO(data))
        readme = tarfile.TarInfo("./README")
        tar.addfile(readme, io.BytesIO(b""))
    return archive


class UntilTheDaemonServes:
    """The sleep and the clock of a check of the fake archive. The wait for
    the daemon looks for its state file again after a pause that is short
    whatever the wait asks for, and its limit, on the real clock, only turns a
    daemon that never serves into a failure instead of a hang."""

    PAUSE_SECONDS = 0.01

    def sleep(self, seconds: float) -> None:
        time.sleep(self.PAUSE_SECONDS)

    def clock(self) -> float:
        return time.monotonic()


@dataclass
class InstallCheck:
    """The checks of the fake archive in work_dir.

    Each check waits until its daemon serves (see FAKE_PEPPY): the wait
    itself is tested on its own below. Every daemon a check stops is
    recorded, stopped for real, and so is every hub it checks out, at the
    commit it checks it out at, and every staging of the private hubs, with
    the number of commands `peppy` had run by then. Each read of a hub is
    given TOKEN.
    """

    archive: Path
    work_dir: Path
    calls: Path
    stopped: list[subprocess.Popen] = field(default_factory=list)
    checked_out: list[tuple[str, str, Path]] = field(default_factory=list)
    staged: list[tuple[resolve.HubSet, Path, int]] = field(default_factory=list)

    def _recording_stop(self, process: subprocess.Popen) -> None:
        stop_daemon(process)
        self.stopped.append(process)

    def _recording_check_out(
        self,
        resolved: resolve.ResolvedHub,
        destination: Path,
        token: resolve.PrivateHubsToken,
    ) -> None:
        assert token == TOKEN
        destination.mkdir(parents=True)
        self.checked_out.append((resolved.hub.name, resolved.commit, destination))

    def _recording_staging(
        self,
        hub_set: resolve.HubSet,
        staging_dir: Path,
        token: resolve.PrivateHubsToken,
    ) -> None:
        assert token == TOKEN
        self.staged.append((hub_set, staging_dir, len(_calls(self.calls))))

    def __call__(self, archive: Path | None = None) -> None:
        """Check that the install reads the default hubs."""
        with self._stand_ins():
            run_install_check(
                archive or self.archive,
                self.work_dir,
                sleep=UntilTheDaemonServes().sleep,
                clock=UntilTheDaemonServes().clock,
            )

    def check_hub_set(self) -> None:
        """Check every hub of HUB_SET with the install."""
        with self._stand_ins():
            run_hub_set_check(
                HUB_SET,
                self.archive,
                self.work_dir,
                token=TOKEN,
                sleep=UntilTheDaemonServes().sleep,
                clock=UntilTheDaemonServes().clock,
            )

    def check_hub_set_as_the_stage(self) -> None:
        """Check every hub of HUB_SET as the stage of the release does: with
        the token of its environment, in a scratch directory of its own."""

        def without_the_pauses(*arguments: object, **options: object) -> None:
            waits = UntilTheDaemonServes()
            run_hub_set_check(
                *arguments, **{**options, "sleep": waits.sleep, "clock": waits.clock}
            )

        with (
            self._stand_ins(),
            patch(
                "functions.release_install_check.run_hub_set_check",
                side_effect=without_the_pauses,
            ),
        ):
            check_hub_set(HUB_SET, self.archive)

    @contextmanager
    def _stand_ins(self) -> Iterator[None]:
        with (
            patch(
                "functions.release_install_check.stop_daemon",
                side_effect=self._recording_stop,
            ),
            patch.object(
                resolve, "check_out_commit", side_effect=self._recording_check_out
            ),
            patch.object(
                resolve, "stage_private_hubs", side_effect=self._recording_staging
            ),
        ):
            yield


@pytest.fixture
def install(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> InstallCheck:
    calls = tmp_path / "calls"
    monkeypatch.setenv("FAKE_PEPPY_CALLS", str(calls))
    monkeypatch.setenv("FAKE_DAEMON_STATE_FILE", DAEMON_STATE_FILE)
    return InstallCheck(
        archive=_archive(tmp_path), work_dir=tmp_path / "work", calls=calls
    )


def _calls(path: Path) -> list[list[str]]:
    if not path.exists():
        return []
    return [line.split(" | ") for line in path.read_text().splitlines()]


# --- the install check of publish ---


def test_the_check_readies_apptainer_serves_and_refreshes_strictly(
    install: InstallCheck,
) -> None:
    install()

    calls = _calls(install.calls)
    assert [call[0].split()[:3] for call in calls] == [
        ["container", "setup"],
        ["service", "serve", "--core-node-name"],
        ["repo", "refresh", "--strict"],
    ]
    assert calls[1][0].split()[3].startswith("release-install-check-")
    # One PEPPY_HOME of the check's own, and one messaging port, for all.
    assert {call[1] for call in calls} == {f"PEPPY_HOME={install.work_dir / 'home'}"}
    [port] = {call[2] for call in calls}
    assert port.removeprefix("PEPPY_MESSAGING_PORT=").isdigit()
    [daemon] = install.stopped
    assert daemon.args[1:3] == ["service", "serve"]
    assert daemon.returncode is not None


def test_a_failed_refresh_fails_the_check_and_stops_the_daemon(
    install: InstallCheck,
    monkeypatch: pytest.MonkeyPatch,
    capfd: pytest.CaptureFixture[str],
) -> None:
    monkeypatch.setenv("FAKE_FAILING_REFRESHES", PUBLIC_HUBS_HOME)

    with pytest.raises(ReleaseError) as excinfo:
        install()

    assert str(excinfo.value) == "`peppy repo refresh --strict` failed (exit 1)"
    [daemon] = install.stopped
    assert daemon.returncode is not None
    log = capfd.readouterr()
    assert "The daemon's log:" in log.err
    assert "peppy service serve prints with home" in log.err
    assert "peppy repo refresh warns with home" in log.err


def test_a_failed_container_setup_starts_no_daemon(
    install: InstallCheck, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("FAKE_SETUP_STATUS", "3")

    with pytest.raises(
        ReleaseError, match=r"`peppy container setup` failed \(exit 3\)"
    ):
        install()

    assert [call[0] for call in _calls(install.calls)] == ["container setup"]
    assert install.stopped == []


def test_an_archive_without_peppy_is_refused(
    install: InstallCheck, tmp_path: Path
) -> None:
    with pytest.raises(ReleaseError, match="holds no bin/peppy"):
        install(_archive(tmp_path, peppy=None))

    assert _calls(install.calls) == []


def test_an_archive_that_is_no_archive_is_refused(
    install: InstallCheck, tmp_path: Path
) -> None:
    broken = tmp_path / "broken.tgz"
    broken.write_bytes(b"not a tarball")

    with pytest.raises(ReleaseError, match="unpacking .*broken.tgz failed"):
        install(broken)


# --- the hub-check stage ---


def _home_of(call: list[str]) -> str:
    """The name of the PEPPY_HOME a recorded command of `peppy` ran with."""
    return Path(call[1].removeprefix("PEPPY_HOME=")).name


def _commands_by_home(calls: list[list[str]]) -> dict[str, list[list[str]]]:
    """The arguments of each recorded command, by the name of its PEPPY_HOME,
    in the order the commands ran."""
    by_home: dict[str, list[list[str]]] = {}
    for call in calls:
        by_home.setdefault(_home_of(call), []).append(call[0].split())
    return by_home


def _index_checks(install: InstallCheck, hubs: list[resolve.Hub]) -> list[list[str]]:
    checkouts = install.work_dir / "hubs"
    return [resolve.index_check_arguments(hub, checkouts / hub.name) for hub in hubs]


def test_the_hub_check_reads_the_public_hubs_then_every_hub_with_a_second_daemon(
    install: InstallCheck,
) -> None:
    install.check_hub_set()

    staging_dir = install.work_dir / "private-hubs"
    # The private hubs are staged before any command of the install runs.
    assert install.staged == [(HUB_SET, staging_dir, 0)]
    public_home = install.work_dir / PUBLIC_HUBS_HOME
    private_home = install.work_dir / PRIVATE_HUBS_HOME
    assert (public_home / "conf" / "repositories.json5").read_text() == (
        resolve.default_hubs_repositories_file(HUB_SET)
    )
    assert (private_home / "conf" / "repositories.json5").read_text() == (
        resolve.release_repositories_file(HUB_SET, staging_dir)
    )
    checkouts = install.work_dir / "hubs"
    assert install.checked_out == [
        (name, commit, checkouts / name) for name, commit in HUB_COMMITS.items()
    ]
    calls = _calls(install.calls)
    # The first daemon and its commands, then the second and its commands.
    assert [_home_of(call) for call in calls] == sorted(
        (_home_of(call) for call in calls),
        key=[PUBLIC_HUBS_HOME, PRIVATE_HUBS_HOME].index,
    )
    by_home = _commands_by_home(calls)
    for home, hubs in (
        (PUBLIC_HUBS_HOME, PUBLIC_HUBS),
        (PRIVATE_HUBS_HOME, PRIVATE_HUBS),
    ):
        commands = by_home[home]
        assert [command[:2] for command in commands[:2]] == [
            ["container", "setup"],
            ["service", "serve"],
        ]
        assert commands[2:] == [
            ["repo", "refresh", "--strict"],
            *_index_checks(install, hubs),
        ]
        # Every command of a daemon runs with its messaging port.
        assert len({call[2] for call in calls if _home_of(call) == home}) == 1
    assert len(install.stopped) == 2
    assert all(daemon.returncode is not None for daemon in install.stopped)


def test_the_log_gets_the_output_of_the_public_hubs_and_none_of_the_private_hubs(
    install: InstallCheck, capfd: pytest.CaptureFixture[str]
) -> None:
    install.check_hub_set()

    log = capfd.readouterr()
    for command in ("container setup", "repo refresh", "repo index"):
        assert f"peppy {command} prints with {PUBLIC_HUBS_HOME}\n" in log.out
        assert f"peppy {command} warns with {PUBLIC_HUBS_HOME}\n" in log.err
    assert PRIVATE_HUBS_HOME not in log.out
    assert f"with {PRIVATE_HUBS_HOME}" not in log.err


def test_a_failed_index_check_names_every_hub_that_failed(
    install: InstallCheck,
    monkeypatch: pytest.MonkeyPatch,
    capfd: pytest.CaptureFixture[str],
) -> None:
    monkeypatch.setenv("FAKE_FAILING_INDEXES", "launchers-hub private-mcp-hub")

    with pytest.raises(ReleaseError) as excinfo:
        install.check_hub_set()

    assert str(excinfo.value) == (
        "the repository index check of launchers-hub, private-mcp-hub failed at "
        "the commit of the hub set; the log above says why for a public hub. "
        "For a private hub, its output is withheld from this log, which is "
        "public, because it can hold names and contents of the private hubs: "
        "run its check in a checkout of the hub at its commit, with a daemon "
        "that reads every hub of the hub set (private-mcp-hub at "
        f"{HUB_COMMITS['private-mcp-hub']} with `peppy repo index . --check "
        "--validate-mcp-exposures`)"
    )
    # Every hub was checked, those after a failure included.
    assert [name for name, _, _ in install.checked_out] == list(HUB_COMMITS)
    assert len(install.stopped) == 2
    assert all(daemon.returncode is not None for daemon in install.stopped)
    log = capfd.readouterr()
    # The log of the daemon of the public hubs, and no line of the other.
    assert f"peppy service serve prints with {PUBLIC_HUBS_HOME}" in log.err
    assert "The daemon's log: its output is withheld from this log" in log.err
    assert f"with {PRIVATE_HUBS_HOME}" not in log.out + log.err


def test_a_failed_index_check_of_public_hubs_alone_points_at_the_log(
    install: InstallCheck, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("FAKE_FAILING_INDEXES", "nodes-hub mcp-hub")

    with pytest.raises(ReleaseError) as excinfo:
        install.check_hub_set()

    assert str(excinfo.value) == (
        "the repository index check of nodes-hub, mcp-hub failed at the commit "
        "of the hub set; the log above says why for a public hub"
    )


def test_a_public_hub_the_daemon_cannot_read_fails_before_any_index_check(
    install: InstallCheck, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("FAKE_FAILING_REFRESHES", PUBLIC_HUBS_HOME)

    with pytest.raises(ReleaseError) as excinfo:
        install.check_hub_set()

    assert str(excinfo.value) == "`peppy repo refresh --strict` failed (exit 1)"
    assert install.checked_out == []
    # The second daemon never starts.
    assert list(_commands_by_home(_calls(install.calls))) == [PUBLIC_HUBS_HOME]


def test_a_private_hub_the_daemon_cannot_read_fails_with_its_output_withheld(
    install: InstallCheck,
    monkeypatch: pytest.MonkeyPatch,
    capfd: pytest.CaptureFixture[str],
) -> None:
    monkeypatch.setenv("FAKE_FAILING_REFRESHES", PRIVATE_HUBS_HOME)

    with pytest.raises(ReleaseError) as excinfo:
        install.check_hub_set()

    assert str(excinfo.value) == (
        "`peppy repo refresh --strict` failed (exit 1); its output is withheld "
        "from this log, which is public, because it can hold names and "
        "contents of the private hubs: run it with a daemon that reads every "
        "hub of the hub set at its recorded commit"
    )
    # The public hubs were checked, and no private hub was.
    assert [name for name, _, _ in install.checked_out] == [
        hub.name for hub in PUBLIC_HUBS
    ]
    assert len(install.stopped) == 2
    log = capfd.readouterr()
    assert "The daemon's log: its output is withheld from this log" in log.err
    assert f"with {PRIVATE_HUBS_HOME}" not in log.out + log.err


def test_a_failure_of_the_second_daemon_names_the_public_hubs_that_failed_too(
    install: InstallCheck, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("FAKE_FAILING_INDEXES", "contracts-hub")
    monkeypatch.setenv("FAKE_FAILING_REFRESHES", PRIVATE_HUBS_HOME)

    with pytest.raises(ReleaseError) as excinfo:
        install.check_hub_set()

    failure = str(excinfo.value)
    assert failure.startswith("`peppy repo refresh --strict` failed (exit 1); ")
    assert failure.endswith(
        "; before it, the repository index check of contracts-hub failed at the "
        "commit of the hub set; the log above says why for a public hub"
    )


def test_the_hub_check_needs_the_token_of_the_private_hubs(
    install: InstallCheck, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.delenv(resolve.PRIVATE_HUBS_TOKEN_VARIABLE, raising=False)

    with (
        patch(
            "functions.release_install_check.run_hub_set_check",
            side_effect=AssertionError("checked"),
        ),
        pytest.raises(
            ReleaseError,
            match="The peppy release needs a token that reads the private hubs",
        ),
    ):
        check_hub_set(HUB_SET, install.archive)

    assert _calls(install.calls) == []


def test_the_hub_check_reads_the_hubs_with_the_token_of_its_environment(
    install: InstallCheck, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv(resolve.PRIVATE_HUBS_TOKEN_VARIABLE, TOKEN.value)

    with patch("functions.release_install_check.run_hub_set_check") as check:
        check_hub_set(HUB_SET, install.archive)

    [call] = check.call_args_list
    assert call.args[:2] == (HUB_SET, install.archive)
    assert call.kwargs["token"] == TOKEN


def test_no_daemon_and_no_command_of_the_hub_check_inherits_the_token(
    install: InstallCheck, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv(resolve.PRIVATE_HUBS_TOKEN_VARIABLE, TOKEN.value)

    install.check_hub_set_as_the_stage()

    calls = _calls(install.calls)
    # Both daemons and each command of the two installs ran.
    assert [call[0].split()[:2] for call in calls].count(["service", "serve"]) == 2
    assert len(calls) == 2 * 3 + len(HUB_SET.hubs)
    assert {call[3] for call in calls} == {"token="}
    assert TOKEN.value not in install.calls.read_text()
    # The private hubs were staged and checked out with the token all the same.
    assert len(install.staged) == 1
    assert {name for name, _, _ in install.checked_out} == {
        resolved.hub.name for resolved in HUB_SET.hubs
    }


# --- the wait for the daemon ---


class FakeDaemon:
    """A daemon process as the wait sees it: running until it writes
    *state_file* at its *serves_at_poll*-th poll, or until it exits with
    *exit_status* after *polls_before_exit* polls, or running for ever."""

    def __init__(
        self,
        state_file: Path,
        *,
        serves_at_poll: int | None = None,
        polls_before_exit: int | None = None,
        exit_status: int = 1,
    ) -> None:
        self.polls = 0
        self.state_file = state_file
        self.serves_at_poll = serves_at_poll
        self.polls_before_exit = polls_before_exit
        self.exit_status = exit_status

    def poll(self) -> int | None:
        self.polls += 1
        if self.polls == self.serves_at_poll:
            self.state_file.write_text("{}")
        if self.polls_before_exit is not None and self.polls > self.polls_before_exit:
            return self.exit_status
        return None


def test_the_wait_ends_once_the_daemon_writes_its_state(tmp_path: Path) -> None:
    state_file = tmp_path / DAEMON_STATE_FILE
    time = FakeTime()

    wait_for_daemon(
        FakeDaemon(state_file, serves_at_poll=3),
        state_file,
        sleep=time.sleep,
        clock=time.clock,
    )

    assert time.sleeps == [1.0, 1.0, 1.0]


def test_a_daemon_that_exits_before_it_serves_fails_the_wait(tmp_path: Path) -> None:
    state_file = tmp_path / DAEMON_STATE_FILE
    time = FakeTime()

    with pytest.raises(
        ReleaseError, match="the daemon exited with status 2 before it served"
    ):
        wait_for_daemon(
            FakeDaemon(state_file, polls_before_exit=2, exit_status=2),
            state_file,
            sleep=time.sleep,
            clock=time.clock,
        )


def test_a_daemon_that_never_serves_fails_the_wait_at_its_timeout(
    tmp_path: Path,
) -> None:
    state_file = tmp_path / DAEMON_STATE_FILE
    time = FakeTime()

    with pytest.raises(
        ReleaseError, match="the daemon did not serve within 60 seconds"
    ):
        wait_for_daemon(
            FakeDaemon(state_file), state_file, sleep=time.sleep, clock=time.clock
        )

    assert time.now == 60.0


# --- the stop of the daemon ---


def _start_session(script: str) -> tuple[subprocess.Popen, int]:
    """Start *script* in a session of its own, as the daemon runs, and return
    once it wrote `ready` to the pipe it is given as the descriptor $READY.

    Every process of the session holds the write end of that pipe, whose read
    end is returned: it reads end of file once all of them are gone.
    """
    read_end, write_end = os.pipe()
    process = subprocess.Popen(
        ["bash", "-c", script],
        pass_fds=(write_end,),
        start_new_session=True,
        env={**os.environ, "READY": str(write_end)},
    )
    os.close(write_end)
    assert os.read(read_end, len(b"ready\n")) == b"ready\n"
    return process, read_end


def _session_ended(read_end: int) -> bool:
    """Whether every process of the session is gone. The bound only turns a
    session that outlives its stop into a failure instead of a hang."""
    ready, _, _ = select.select([read_end], [], [], 60)
    ended = bool(ready) and os.read(read_end, 1) == b""
    os.close(read_end)
    return ended


def test_the_daemon_and_its_session_stop_on_sigterm() -> None:
    process, read_end = _start_session(
        "sleep 1000 & echo ready >&$READY; exec sleep 1000"
    )

    stop_daemon(process)

    assert process.returncode == -signal.SIGTERM
    assert _session_ended(read_end)


def test_a_process_the_daemon_leaves_behind_is_killed() -> None:
    # The daemon stops on SIGTERM; a process it started ignores it.
    process, read_end = _start_session(
        "(trap '' TERM; echo ready >&$READY; exec sleep 1000) & exec sleep 1000"
    )

    stop_daemon(process)

    assert process.returncode == -signal.SIGTERM
    assert _session_ended(read_end)


def test_a_daemon_that_ignores_sigterm_is_killed() -> None:
    process, read_end = _start_session(
        "trap '' TERM; echo ready >&$READY; exec sleep 1000"
    )

    with patch("functions.release_install_check.DAEMON_STOP_TIMEOUT_SECONDS", 0.0):
        stop_daemon(process)

    assert process.returncode == -signal.SIGKILL
    assert _session_ended(read_end)


def test_stopping_a_daemon_that_already_exited_is_harmless() -> None:
    process, read_end = _start_session("echo ready >&$READY; exit 0")
    process.wait()

    stop_daemon(process)

    assert process.returncode == 0
    assert _session_ended(read_end)
