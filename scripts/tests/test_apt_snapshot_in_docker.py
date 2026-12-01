"""Tests of the apt setup of the base images with the apt of Ubuntu.

base_images/apt_snapshot.sh makes apt read one of two states of the Ubuntu
archive, a dated snapshot or the regular mirror, and base_images/apt_get_retry.sh
runs an apt-get command again when a download of it failed. What apt does
with a refused request decides whether a node container builds, and no
stand-in for apt answers that. So each test here runs the real `setup` of the
script in a container of Ubuntu, and then the two commands of a node build,
`apt-get update` and `apt-get install`.

The archive is local (see ubuntu_archive.py): the snapshot holds the package
`hello` at one version and the regular mirror holds it at a newer one, so the
installed version says which state a build read. Each test selects the
requests that the archive refuses by their count, and the `sleep` of the
container returns at once and records the pause it was asked for. No test
waits, and no test needs an answer of the services of Ubuntu.

The tests need Docker, the image of Ubuntu, and the network of this machine
in the container, which Docker gives on Linux only. They skip on a machine
that cannot run a container with Docker (see conftest).
"""

from __future__ import annotations

import platform
import socket
import subprocess
from dataclasses import dataclass

import pytest

from .helpers import APT_GET_FAILED, APT_GET_PAUSES, APT_GET_TRIES, BASE_IMAGES_DIR
from .install_helpers import linux_only
from .ubuntu_archive import (
    PACKAGES_COMPONENT,
    PACKAGES_SUITE,
    SUITES,
    ArchiveState,
    LocalArchive,
    Refusal,
    Request,
    index_path,
    package_path,
    release_path,
    serve_all,
)

pytestmark = [pytest.mark.docker, linux_only]

# The image that the Dockerfile of each base image starts from. The job
# `release-scripts` of .github/workflows/tests.yml pulls the same image in a
# step of its own.
UBUNTU_IMAGE = "ubuntu:24.04"
# Where apt keeps its release files and its indexes in the container.
APT_LISTS_DIR = "/var/lib/apt/lists"
_ARCHITECTURE_OF_MACHINE = {"x86_64": "amd64", "aarch64": "arm64"}

SNAPSHOT_ID = "20261110T073833Z"
# The roots of the two states in the local archive.
SNAPSHOT_ARCHIVE_ROOT = "snapshot"
SNAPSHOT_ROOT = f"{SNAPSHOT_ARCHIVE_ROOT}/{SNAPSHOT_ID}"
REGULAR_ROOT = "regular"
# The regular mirror is newer than the snapshot.
SNAPSHOT_DATE = "Thu, 01 Jan 2026 00:00:00 UTC"
REGULAR_DATE = "Fri, 02 Jan 2026 00:00:00 UTC"

# The package that a build installs, at its version in each state.
PACKAGE = "hello"
SNAPSHOT_VERSION = "1.0"
REGULAR_VERSION = "2.0"
# `setup` installs it from the snapshot before any other package.
CA_CERTIFICATES = "ca-certificates"

# The phase of the requests of the node build, after those of `setup`.
BUILD_PHASE = "build"

# Runs in the container. apt reads the local archive, which is not signed. The
# `sleep` of the container comes before the one of Ubuntu on PATH. The request
# for the phase tells the archive that the node build starts. A line that
# starts with `@` gives the test one result. `@update` is the status of the
# last update.
_BUILD_SCRIPT = """\
set -eu
cat > /etc/apt/apt.conf.d/00local-archive <<'CONF'
Acquire::AllowInsecureRepositories "true";
APT::Get::AllowUnauthenticated "true";
CONF
cat > /usr/local/sbin/sleep <<'SLEEP'
#!/bin/sh
echo "$1" >> /tmp/pauses
SLEEP
chmod +x /usr/local/sbin/sleep
: > /tmp/pauses

sh /run/base_images/apt_snapshot.sh setup {snapshot_id}
echo "@files_after_setup=$(find {lists_dir} -type f | sort | tr '\\n' ' ')"
/usr/lib/apt/apt-helper download-file {address}/phase/{phase} /tmp/phase > /dev/null

set +e
{updates}apt-get install -y --no-install-recommends {package}
echo "@install=$?"
echo "@version=$(dpkg-query -W -f='${{Version}}' {package} 2> /dev/null)"
echo "@source=$(cat /etc/apt/peppy-ubuntu-mirrors.txt)"
echo "@pauses=$(tr '\\n' ' ' < /tmp/pauses)"
"""


@dataclass(frozen=True)
class NodeBuild:
    """What the two apt-get commands of a node build did.

    `source` is the content of the mirror list after the build, the source
    that apt read last. `requests` are those of the build, without those of
    `setup`. `files_after_setup` are the files that `setup` left where apt
    keeps its indexes.
    """

    files_after_setup: list[str]
    update_status: int
    install_status: int
    installed_version: str
    source: str
    pauses: list[str]
    output: str
    snapshot_uri: str
    regular_mirror_uri: str
    requests: list[Request]

    def paths_asked_of(self, root: str) -> set[str]:
        """The files that the build asked the state under *root* for."""
        return {request.path for request in self.requests if request.root == root}

    def requests_for(self, root: str, path: str) -> list[Request]:
        return [
            request
            for request in self.requests
            if (request.root, request.path) == (root, path)
        ]


def _architecture() -> str:
    """The Debian architecture of the containers of this machine."""
    return _ARCHITECTURE_OF_MACHINE[platform.machine()]


def _run_node_build(
    refuses: Refusal = serve_all,
    updates: int = 1,
    regular_mirror_uri: str | None = None,
) -> NodeBuild:
    """Set a container of Ubuntu up with `setup`, then run the commands of a
    node build in it, while the archive refuses what *refuses* selects.

    The build runs `apt-get update` *updates* times, then `apt-get install`.
    The regular mirror is the newer state of the archive, unless
    *regular_mirror_uri* names another address.
    """
    architecture = _architecture()
    roots = {
        SNAPSHOT_ROOT: ArchiveState.holding(
            {CA_CERTIFICATES: "1", PACKAGE: SNAPSHOT_VERSION},
            architecture,
            SNAPSHOT_DATE,
        ),
        REGULAR_ROOT: ArchiveState.holding(
            {CA_CERTIFICATES: "1", PACKAGE: REGULAR_VERSION},
            architecture,
            REGULAR_DATE,
        ),
    }
    with LocalArchive(roots, refuses) as archive:
        if regular_mirror_uri is None:
            regular_mirror_uri = f"{archive.address}/{REGULAR_ROOT}/"
        script = _BUILD_SCRIPT.format(
            snapshot_id=SNAPSHOT_ID,
            address=archive.address,
            phase=BUILD_PHASE,
            package=PACKAGE,
            lists_dir=APT_LISTS_DIR,
            updates='apt-get update\necho "@update=$?"\n' * updates,
        )
        finished = subprocess.run(
            [
                "docker",
                "run",
                "--rm",
                # The archive listens on 127.0.0.1 of this machine.
                "--network",
                "host",
                "--volume",
                f"{BASE_IMAGES_DIR}:/run/base_images:ro",
                "--env",
                f"APT_SNAPSHOT_ARCHIVE={archive.address}/{SNAPSHOT_ARCHIVE_ROOT}",
                "--env",
                f"APT_REGULAR_MIRROR={regular_mirror_uri}",
                UBUNTU_IMAGE,
                "sh",
                "-c",
                script,
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        output = finished.stdout + finished.stderr
        assert finished.returncode == 0, output
        # A later line of a result replaces an earlier one.
        results = dict(
            line[1:].split("=", 1)
            for line in finished.stdout.splitlines()
            if line.startswith("@")
        )
        return NodeBuild(
            files_after_setup=results["files_after_setup"].split(),
            update_status=int(results["update"]),
            install_status=int(results["install"]),
            installed_version=results["version"],
            source=results["source"],
            pauses=results["pauses"].split(),
            output=output,
            snapshot_uri=f"{archive.address}/{SNAPSHOT_ROOT}/",
            regular_mirror_uri=regular_mirror_uri,
            requests=archive.requests_of(BUILD_PHASE),
        )


def _is_build_request_of_the_snapshot(request: Request) -> bool:
    return (request.phase, request.root) == (BUILD_PHASE, SNAPSHOT_ROOT)


def _is_packages_index(request: Request) -> bool:
    """Whether the request is for a form of the index that holds the packages."""
    prefix = index_path(PACKAGES_SUITE, PACKAGES_COMPONENT, _architecture(), "")
    return request.path.startswith(prefix)


def _snapshot_package_path() -> str:
    return package_path(PACKAGE, SNAPSHOT_VERSION, _architecture())


def _release_paths() -> set[str]:
    return {release_path(suite) for suite in SUITES}


def test_a_build_reads_the_snapshot_alone_while_it_answers() -> None:
    build = _run_node_build()

    assert (build.update_status, build.install_status) == (0, 0), build.output
    assert build.installed_version == SNAPSHOT_VERSION
    assert build.source == build.snapshot_uri
    assert build.pauses == []
    assert build.paths_asked_of(REGULAR_ROOT) == set()
    # An image holds no index: `setup` leaves the lock of apt alone.
    assert build.files_after_setup == [f"{APT_LISTS_DIR}/lock"]


def test_a_build_passes_when_the_snapshot_refuses_an_index_one_time() -> None:
    # The release file of the snapshot lists an index that the regular mirror
    # does not hold any more. An index of the regular mirror in its place
    # stops apt with `File has unexpected size`.
    def refuses(request: Request) -> int | None:
        refused = (
            _is_build_request_of_the_snapshot(request)
            and _is_packages_index(request)
            and request.count == 1
        )
        return 503 if refused else None

    build = _run_node_build(refuses)

    assert (build.update_status, build.install_status) == (0, 0), build.output
    assert build.installed_version == SNAPSHOT_VERSION
    assert build.source == build.snapshot_uri
    # One new run of `apt-get update`, after the first pause.
    assert build.pauses == APT_GET_PAUSES[:1]
    assert build.paths_asked_of(REGULAR_ROOT) == set()


def test_a_build_passes_when_the_snapshot_refuses_a_package_one_time() -> None:
    # The index of the snapshot names a version of the package that the
    # regular mirror does not hold any more: it answers HTTP 404 for it.
    def refuses(request: Request) -> int | None:
        refused = (
            _is_build_request_of_the_snapshot(request)
            and request.path == _snapshot_package_path()
            and request.count == 1
        )
        return 503 if refused else None

    build = _run_node_build(refuses)

    assert (build.update_status, build.install_status) == (0, 0), build.output
    assert build.installed_version == SNAPSHOT_VERSION
    assert build.source == build.snapshot_uri
    # One new run of `apt-get install`, after the first pause.
    assert build.pauses == APT_GET_PAUSES[:1]
    assert build.paths_asked_of(REGULAR_ROOT) == set()


@pytest.mark.parametrize("refused_suite", ["noble", "noble-security"])
def test_a_build_reads_the_regular_mirror_alone_when_the_snapshot_refuses_a_release_file(
    refused_suite: str,
) -> None:
    def refuses(request: Request) -> int | None:
        refused = _is_build_request_of_the_snapshot(
            request
        ) and request.path == release_path(refused_suite)
        return 503 if refused else None

    build = _run_node_build(refuses)

    assert (build.update_status, build.install_status) == (0, 0), build.output
    assert build.installed_version == REGULAR_VERSION
    assert build.source == build.regular_mirror_uri
    assert build.pauses == []
    # The selection asked the snapshot for release files, and the build for
    # nothing more: no index and no package of the snapshot.
    assert build.paths_asked_of(SNAPSHOT_ROOT) <= _release_paths()
    assert "the snapshot service did not serve" in build.output
    assert release_path(refused_suite) in build.output


def test_a_build_stops_when_the_snapshot_refuses_a_package_each_time() -> None:
    def refuses(request: Request) -> int | None:
        refused = (
            _is_build_request_of_the_snapshot(request)
            and request.path == _snapshot_package_path()
        )
        return 503 if refused else None

    build = _run_node_build(refuses)

    assert build.update_status == 0, build.output
    assert build.install_status == APT_GET_FAILED
    assert build.installed_version == ""
    assert build.pauses == APT_GET_PAUSES
    assert (
        len(build.requests_for(SNAPSHOT_ROOT, _snapshot_package_path()))
        == APT_GET_TRIES
    )
    assert f"a download failed in each of the {APT_GET_TRIES} runs" in build.output
    # The install does not take the package of the other state in its place.
    assert build.paths_asked_of(REGULAR_ROOT) == set()


def test_an_install_stops_at_once_when_the_archive_does_not_hold_a_package() -> None:
    # HTTP 404 is the answer of an archive for a file that it does not hold:
    # a new run of the command gets the same answer.
    def refuses(request: Request) -> int | None:
        refused = (
            _is_build_request_of_the_snapshot(request)
            and request.path == _snapshot_package_path()
        )
        return 404 if refused else None

    build = _run_node_build(refuses)

    assert build.update_status == 0, build.output
    assert build.install_status == APT_GET_FAILED
    assert build.pauses == []
    assert len(build.requests_for(SNAPSHOT_ROOT, _snapshot_package_path())) == 1
    assert build.paths_asked_of(REGULAR_ROOT) == set()


def test_a_build_reads_the_snapshot_alone_after_an_update_that_read_the_regular_mirror() -> (
    None
):
    # The first update finds no answer for a release file and reads the
    # regular mirror, whose release files are newer. The second update selects
    # the snapshot. apt keeps a release file that it has when a source offers
    # an older one, so the indexes of the first update must not stay: they
    # name versions that the snapshot does not hold.
    def refuses(request: Request) -> int | None:
        refused = (
            _is_build_request_of_the_snapshot(request)
            and request.path == release_path(PACKAGES_SUITE)
            and request.count == 1
        )
        return 503 if refused else None

    build = _run_node_build(refuses, updates=2)

    assert (build.update_status, build.install_status) == (0, 0), build.output
    # The first update read the regular mirror: without it, the test holds
    # nothing of an update after another source.
    assert release_path(PACKAGES_SUITE) in build.paths_asked_of(REGULAR_ROOT)
    assert build.installed_version == SNAPSHOT_VERSION
    assert build.source == build.snapshot_uri
    regular_package = package_path(PACKAGE, REGULAR_VERSION, _architecture())
    assert build.requests_for(SNAPSHOT_ROOT, regular_package) == []
    assert build.requests_for(REGULAR_ROOT, regular_package) == []


def test_an_update_fails_when_its_source_does_not_answer() -> None:
    # The snapshot refuses a release file, so the update reads the regular
    # mirror, where nothing listens. A refused connection is a failure that
    # apt reports as a warning unless its configuration says otherwise: the
    # update must end as a failure, after each of its runs, and not as a
    # success with no index.
    def refuses(request: Request) -> int | None:
        refused = _is_build_request_of_the_snapshot(
            request
        ) and request.path == release_path(PACKAGES_SUITE)
        return 503 if refused else None

    # A bound socket that does not listen refuses each connection, and keeps
    # its port from every other process for the time of the test.
    with socket.socket() as nothing_listens:
        nothing_listens.bind(("127.0.0.1", 0))
        port = nothing_listens.getsockname()[1]
        build = _run_node_build(
            refuses, regular_mirror_uri=f"http://127.0.0.1:{port}/regular/"
        )

    assert build.update_status == APT_GET_FAILED, build.output
    assert build.pauses[: len(APT_GET_PAUSES)] == APT_GET_PAUSES
    assert build.installed_version == ""
