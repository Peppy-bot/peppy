"""Install an archive of the release and check that its daemon reads the hubs.

The archive is unpacked whole, as install.sh unpacks it, and runs with a
PEPPY_HOME of its own, a messaging port of its own and its apptainer ready.
Two stages check the x86_64 archive of the release this way:

- `hub-check`, in the hub-set job, with two daemons. The PEPPY_HOME of the
  first pins the public hubs of the hub set at their recorded commits, and the
  PEPPY_HOME of the second pins every hub of the set, each private hub in a
  repository of the runner that holds it at its commit. `peppy repo refresh
  --strict` fails when a daemon cannot read one of its hubs. The repository
  index of each hub is then checked at its commit, as the hub's own CI checks
  it: the public hubs with the first daemon, the private hubs with the second.
- `publish`, once it tagged the hubs and before it publishes the release: the
  PEPPY_HOME starts empty, so the daemon writes the default repositories on
  start as it does on a user's machine. A release build reads each default
  hub at its tag of the release (`peppy-release/<tag>`), and `peppy repo
  refresh --strict` fails when one of them cannot be read: this is the
  install users get the moment the release is published.

The log of a release is public. The second daemon of `hub-check`, and each
command that runs with it, can print names and contents of the private hubs,
so their output is withheld from the log: a failure names the command and the
hub, and the way to run the same check where the private hubs can be read.

No daemon and no command of the install holds the token that reads the
private hubs. `hub-check` takes it out of its environment before it starts
anything, and git alone gets it, to stage and check out the private hubs.
"""

from __future__ import annotations

import os
import signal
import socket
import subprocess
import tempfile
import time
import uuid
from collections.abc import Callable, Iterator, Mapping, Sequence
from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path

from .cli import ReleaseError, console
from .hub_ci import (
    check_out_commit,
    private_hubs_token,
    resolve,
    stage_private_hubs,
    unpack_peppy,
)

# The file the daemon writes under its PEPPY_HOME once it serves, and which the
# CLI finds it through.
DAEMON_STATE_FILE = "daemon_state.json5"
DAEMON_START_TIMEOUT_SECONDS = 60.0
DAEMON_START_POLL_SECONDS = 1.0
# How long the daemon has to stop on SIGTERM before it is killed.
DAEMON_STOP_TIMEOUT_SECONDS = 30.0

# The PEPPY_HOME of each daemon, under the scratch directory of a check: the
# one daemon of the install check and the first daemon of the hub check, which
# read public hubs alone, and the second daemon of the hub check, which reads
# the private hubs too.
PUBLIC_HUBS_HOME = "home"
PRIVATE_HUBS_HOME = "private-hubs-home"

WITHHELD_OUTPUT = (
    "its output is withheld from this log, which is public, because it can "
    "hold names and contents of the private hubs"
)


def check_release_install(archive: Path) -> None:
    """Install *archive* in a scratch directory and check that its daemon reads
    every default hub at its tag of the release."""
    with _scratch_directory() as work_dir:
        run_install_check(archive, work_dir, sleep=time.sleep, clock=time.monotonic)


def check_hub_set(hub_set: resolve.HubSet, archive: Path) -> None:
    """Install *archive* in a scratch directory and check every hub of
    *hub_set* at its commit with it."""
    # Before anything is unpacked or started: the check reads the private
    # hubs, and the token leaves the environment that the daemons and the
    # commands of the install inherit.
    token = private_hubs_token()
    with _scratch_directory() as work_dir:
        run_hub_set_check(
            hub_set,
            archive,
            work_dir,
            token=token,
            sleep=time.sleep,
            clock=time.monotonic,
        )


@contextmanager
def _scratch_directory() -> Iterator[Path]:
    with tempfile.TemporaryDirectory(
        prefix="peppy-install-check-", ignore_cleanup_errors=True
    ) as scratch:
        yield Path(scratch)


def run_install_check(
    archive: Path,
    work_dir: Path,
    *,
    sleep: Callable[[float], None],
    clock: Callable[[], float],
) -> None:
    """Install *archive* under *work_dir* with an empty PEPPY_HOME, and refresh
    every repository its daemon writes on start strictly."""
    console.print(
        f"Checking that the install of {archive.name} reads every default hub..."
    )
    binary = unpack_peppy(archive, work_dir / "dist")
    with _serving_install(
        binary, work_dir / PUBLIC_HUBS_HOME, sleep=sleep, clock=clock
    ) as peppy:
        peppy.run(("repo", "refresh", "--strict"))
    console.print("[green]The install reads every default hub.[/green]")


def run_hub_set_check(
    hub_set: resolve.HubSet,
    archive: Path,
    work_dir: Path,
    *,
    token: resolve.PrivateHubsToken,
    sleep: Callable[[float], None],
    clock: Callable[[], float],
) -> None:
    """Install *archive* under *work_dir* and check every hub of *hub_set* at
    its commit, the public hubs with a daemon that reads them alone and the
    private hubs with a daemon that reads every hub (see the module
    docstring). Every hub is checked, and the failure names each one that
    failed. A daemon that cannot read its hubs stops the check, and that
    failure names the hubs that failed before it too."""
    console.print(f"Checking every hub of the hub set with {archive.name}...")
    binary = unpack_peppy(archive, work_dir / "dist")
    staging_dir = work_dir / "private-hubs"
    stage_private_hubs(hub_set, staging_dir, token)
    public_hubs = [resolved for resolved in hub_set.hubs if _is_public(resolved)]
    private_hubs = [resolved for resolved in hub_set.hubs if not _is_public(resolved)]
    checkouts = work_dir / "hubs"
    failed = _hubs_failing_the_check(
        public_hubs,
        binary,
        work_dir / PUBLIC_HUBS_HOME,
        resolve.default_hubs_repositories_file(hub_set),
        checkouts,
        token,
        withhold_output=False,
        sleep=sleep,
        clock=clock,
    )
    try:
        failed += _hubs_failing_the_check(
            private_hubs,
            binary,
            work_dir / PRIVATE_HUBS_HOME,
            resolve.release_repositories_file(hub_set, staging_dir),
            checkouts,
            token,
            withhold_output=True,
            sleep=sleep,
            clock=clock,
        )
    except ReleaseError as error:
        if not failed:
            raise
        raise ReleaseError(f"{error}; before it, {_index_failure(failed)}") from error
    if failed:
        raise ReleaseError(_index_failure(failed))
    console.print(
        "[green]The install reads every hub of the hub set, and every hub's "
        "repository index checks.[/green]"
    )


def _is_public(resolved: resolve.ResolvedHub) -> bool:
    return resolved.hub.visibility is resolve.Visibility.PUBLIC


def _hubs_failing_the_check(
    hubs: Sequence[resolve.ResolvedHub],
    binary: Path,
    peppy_home: Path,
    repositories: str,
    checkouts: Path,
    token: resolve.PrivateHubsToken,
    *,
    withhold_output: bool,
    sleep: Callable[[float], None],
    clock: Callable[[], float],
) -> list[resolve.ResolvedHub]:
    """Run a daemon of *binary* whose PEPPY_HOME, *peppy_home*, holds
    *repositories*, refresh its hubs strictly, and check the repository index
    of each hub of *hubs* at its commit. The result holds the hubs whose index
    check failed."""
    with _serving_install(
        binary,
        peppy_home,
        repositories=repositories,
        withhold_output=withhold_output,
        sleep=sleep,
        clock=clock,
    ) as peppy:
        # A hub the daemon cannot read at its recorded commit fails the
        # refresh, which also fills the caches the index check of a hub of MCP
        # exposures reads the contracts from.
        peppy.run(("repo", "refresh", "--strict"))
        return [
            resolved
            for resolved in hubs
            if not _index_check_passes(peppy, resolved, checkouts, token)
        ]


def _index_check_passes(
    peppy: PeppyInstall,
    resolved: resolve.ResolvedHub,
    checkouts: Path,
    token: resolve.PrivateHubsToken,
) -> bool:
    """Check out *resolved* at its commit under *checkouts* and check its
    repository index there, as the hub's own CI checks it."""
    checkout = checkouts / resolved.hub.name
    check_out_commit(resolved, checkout, token)
    console.print(
        f"Checking the repository index of {resolved.hub.name} at {resolved.commit}..."
    )
    arguments = resolve.index_check_arguments(resolved.hub, checkout)
    return peppy.exit_status(arguments) == 0


def _index_failure(failed: Sequence[resolve.ResolvedHub]) -> str:
    """What the failure of the index check of *failed* says: the hubs, and for
    the private ones, whose output is withheld, the check to run in a
    checkout."""
    names = ", ".join(resolved.hub.name for resolved in failed)
    message = (
        f"the repository index check of {names} failed at the commit of the hub set"
    )
    private = [resolved for resolved in failed if not _is_public(resolved)]
    if len(private) < len(failed):
        message += "; the log above says why for a public hub"
    if not private:
        return message
    checks = "; ".join(
        f"{resolved.hub.name} at {resolved.commit} with "
        f"`{_command_line(resolve.index_check_arguments(resolved.hub, Path('.')))}`"
        for resolved in private
    )
    return (
        f"{message}. For a private hub, {WITHHELD_OUTPUT}: run its check in a "
        f"checkout of the hub at its commit, with a daemon that reads every "
        f"hub of the hub set ({checks})"
    )


@dataclass(frozen=True)
class PeppyInstall:
    """The `peppy` binary of an unpacked archive, and the environment every
    command of it runs with: its own PEPPY_HOME and messaging port."""

    binary: Path
    env: Mapping[str, str]
    # Whether the commands and the daemon read the private hubs, so that
    # nothing they print reaches the log.
    withhold_output: bool = False
    # The commands that failed, each as its command line.
    failures: list[str] = field(default_factory=list)

    def exit_status(self, arguments: Sequence[str]) -> int:
        """Run `peppy <arguments>` and return its exit status. Its output goes
        to the log, unless it is withheld."""
        command_line = _command_line(arguments)
        console.print(f"Running `{command_line}`...")
        output = subprocess.DEVNULL if self.withhold_output else None
        result = subprocess.run(
            [str(self.binary), *arguments],
            stdin=subprocess.DEVNULL,
            stdout=output,
            stderr=output,
            env=self.env,
            check=False,
        )
        if result.returncode != 0:
            self.failures.append(command_line)
        return result.returncode

    def run(self, arguments: Sequence[str]) -> None:
        """Run `peppy <arguments>`, and stop the check when it fails."""
        status = self.exit_status(arguments)
        if status == 0:
            return
        failure = f"`{_command_line(arguments)}` failed (exit {status})"
        if self.withhold_output:
            failure = (
                f"{failure}; {WITHHELD_OUTPUT}: run it with a daemon that reads "
                "every hub of the hub set at its recorded commit"
            )
        raise ReleaseError(failure)


def _command_line(arguments: Sequence[str]) -> str:
    return " ".join(("peppy", *arguments))


@contextmanager
def _serving_install(
    binary: Path,
    peppy_home: Path,
    *,
    repositories: str | None = None,
    withhold_output: bool = False,
    sleep: Callable[[float], None],
    clock: Callable[[], float],
) -> Iterator[PeppyInstall]:
    """Ready the apptainer of the install of *binary*, and run its daemon for
    the block with *peppy_home* as its PEPPY_HOME.

    The PEPPY_HOME holds *repositories* as its repositories.json5 when it is
    given. Without it, the PEPPY_HOME starts empty and the daemon writes the
    default repositories on start. The daemon is stopped whatever happens.
    """
    peppy_home.mkdir(parents=True, exist_ok=True)
    if repositories is not None:
        resolve.write_repositories_file(peppy_home, repositories)
    peppy = PeppyInstall(
        binary=binary,
        env={
            **os.environ,
            "PEPPY_HOME": str(peppy_home),
            "PEPPY_MESSAGING_PORT": str(_free_port()),
        },
        withhold_output=withhold_output,
    )
    # The daemon refuses to start where its apptainer cannot run unprivileged,
    # and this writes the AppArmor profile that lets it, keyed to this
    # install's path (it needs passwordless sudo).
    peppy.run(("container", "setup"))
    log_path = peppy_home.with_name(f"{peppy_home.name}-serve.log")
    with _running_daemon(peppy, peppy_home, log_path, sleep=sleep, clock=clock):
        yield peppy


def _free_port() -> int:
    """A port no other process listens on, for the daemon's messaging."""
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


@contextmanager
def _running_daemon(
    peppy: PeppyInstall,
    peppy_home: Path,
    log_path: Path,
    *,
    sleep: Callable[[float], None],
    clock: Callable[[], float],
) -> Iterator[None]:
    """Run the daemon of *peppy* for the block, and stop it afterwards.

    The daemon runs in a session of its own, so stopping it reaches the
    processes it started too. When the block fails, or a command of *peppy*
    failed in it, the daemon's log is printed once the daemon has stopped,
    unless the output of *peppy* is withheld.
    """
    # Core-node names must be unique among daemons that can reach each other.
    core_node_name = f"release-install-check-{uuid.uuid4().hex[:12]}"
    with log_path.open("w") as log:
        process = subprocess.Popen(
            [str(peppy.binary), "service", "serve", "--core-node-name", core_node_name],
            stdin=subprocess.DEVNULL,
            stdout=log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
            env=peppy.env,
        )
    failed = True
    try:
        wait_for_daemon(
            process, peppy_home / DAEMON_STATE_FILE, sleep=sleep, clock=clock
        )
        yield
        failed = bool(peppy.failures)
    finally:
        stop_daemon(process)
        if failed:
            _report_daemon_log(peppy, log_path)


def _report_daemon_log(peppy: PeppyInstall, log_path: Path) -> None:
    """Print the log of the daemon of *peppy*, or say that it is withheld."""
    if peppy.withhold_output:
        console.print(f"[red]The daemon's log: {WITHHELD_OUTPUT}.[/red]")
        return
    console.print("[red]The daemon's log:[/red]")
    console.print(log_path.read_text(errors="replace"), markup=False, highlight=False)


def wait_for_daemon(
    process: subprocess.Popen,
    state_file: Path,
    *,
    sleep: Callable[[float], None],
    clock: Callable[[], float],
) -> None:
    """Wait until the daemon writes *state_file*, for at most
    DAEMON_START_TIMEOUT_SECONDS. A daemon that exits first fails the wait."""
    deadline = clock() + DAEMON_START_TIMEOUT_SECONDS
    while not state_file.is_file():
        status = process.poll()
        if status is not None:
            raise ReleaseError(
                f"the daemon exited with status {status} before it served"
            )
        if clock() >= deadline:
            raise ReleaseError(
                f"the daemon did not serve within {DAEMON_START_TIMEOUT_SECONDS:.0f} "
                f"seconds: it wrote no {state_file}"
            )
        sleep(DAEMON_START_POLL_SECONDS)


def stop_daemon(process: subprocess.Popen) -> None:
    """Stop the daemon and every process of its session.

    SIGTERM is the stop the daemon handles; a daemon still running after
    DAEMON_STOP_TIMEOUT_SECONDS is killed. SIGKILL then reaches whatever its
    session still holds, a process it started and left behind included.
    """
    _signal_session(process, signal.SIGTERM)
    try:
        process.wait(timeout=DAEMON_STOP_TIMEOUT_SECONDS)
    except subprocess.TimeoutExpired:
        console.print(
            f"[yellow]The daemon did not stop within "
            f"{DAEMON_STOP_TIMEOUT_SECONDS:.0f} seconds; killing it.[/yellow]"
        )
    _signal_session(process, signal.SIGKILL)
    process.wait()


def _signal_session(process: subprocess.Popen, signal_number: int) -> None:
    """Send *signal_number* to every process of the daemon's session, whose
    process group id is the daemon's pid."""
    try:
        os.killpg(process.pid, signal_number)
    except ProcessLookupError:
        pass
