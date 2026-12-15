"""A small Ubuntu archive in several states behind one local HTTP server.

apt in a peppy base image reads one of two states of the Ubuntu archive: a
dated snapshot, and the regular mirror, which is newer (see
base_images/apt_snapshot.sh). The tests of that script run the apt of Ubuntu
against this archive, so they need no answer of the services of Ubuntu.

An `ArchiveState` holds the files of one state: the release file and the
indexes of each suite, and one package file for each package. The release
files of a state carry its date, and apt keeps a release file that it has
when a source offers an older one. A `LocalArchive`
serves each state under a path of its own on 127.0.0.1, records each request,
and refuses the requests that a rule of the test selects by their count, never
by time. The archive is not signed: the container of a test tells apt to read
it all the same.
"""

from __future__ import annotations

import gzip
import hashlib
import io
import lzma
import tarfile
import threading
from collections import Counter
from collections.abc import Callable, Mapping
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

# The suites and the components that apt_snapshot.sh writes into the sources
# of apt for Ubuntu 24.04.
SUITES = ("noble", "noble-updates", "noble-backports", "noble-security")
COMPONENTS = ("main", "universe", "restricted", "multiverse")
# The suite and the component whose index holds the packages of a state. Each
# other index is empty.
PACKAGES_SUITE = "noble"
PACKAGES_COMPONENT = "main"

# The phase of the requests that a container sends before it changes it.
FIRST_PHASE = "setup"
# The path under which a container changes the phase: /phase/<name>.
PHASE_PATH = "phase"


def _tar_gz(files: Mapping[str, bytes]) -> bytes:
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w", format=tarfile.GNU_FORMAT) as tar:
        for name, content in files.items():
            member = tarfile.TarInfo(name)
            member.size = len(content)
            member.mode = 0o644
            tar.addfile(member, io.BytesIO(content))
    # The snapshot and mirror build the same package independently.
    return gzip.compress(buffer.getvalue(), mtime=0)


def _ar_member(name: str, content: bytes) -> bytes:
    header = f"{name:<16}{0:<12}{0:<6}{0:<6}{'100644':<8}{len(content):<10}`\n"
    padding = b"\n" if len(content) % 2 else b""
    return header.encode() + content + padding


def _control(name: str, version: str, architecture: str) -> str:
    return (
        f"Package: {name}\n"
        f"Version: {version}\n"
        f"Architecture: {architecture}\n"
        "Maintainer: peppy tests <tests@peppy.invalid>\n"
        f"Description: {name} of the test archive\n"
    )


def package_file(name: str, version: str, architecture: str) -> bytes:
    """A Debian package that installs no file."""
    control = _control(name, version, architecture).encode()
    return (
        b"!<arch>\n"
        + _ar_member("debian-binary", b"2.0\n")
        + _ar_member("control.tar.gz", _tar_gz({"./control": control}))
        + _ar_member("data.tar.gz", _tar_gz({}))
    )


def package_path(name: str, version: str, architecture: str) -> str:
    """The path of a package file under the root of its state."""
    return f"pool/main/{name[0]}/{name}/{name}_{version}_{architecture}.deb"


def index_path(suite: str, component: str, architecture: str, form: str) -> str:
    """The path of an index under the root of its state. *form* is the file
    name of one form of the index: `Packages.gz` or `Packages.xz`."""
    return f"dists/{suite}/{component}/binary-{architecture}/{form}"


def release_path(suite: str) -> str:
    """The path of the release file of a suite under the root of its state."""
    return f"dists/{suite}/Release"


@dataclass(frozen=True)
class ArchiveState:
    """The files of one state of the archive: the path under its root, to the
    content."""

    files: Mapping[str, bytes]

    @classmethod
    def holding(
        cls,
        packages: Mapping[str, str],
        architecture: str,
        date: str,
        superseded: Mapping[str, str] | None = None,
    ) -> ArchiveState:
        """A state that holds *packages*, name to version, for *architecture*.

        *date* is the `Date` of its release files, in the form of a release
        file: `Thu, 01 Jan 2026 00:00:00 UTC`. *superseded* names the package
        files, name to version, that the state serves and that its index
        does not name: the files of an older state.
        """
        files: dict[str, bytes] = {
            package_path(name, version, architecture): package_file(
                name, version, architecture
            )
            for name, version in (superseded or {}).items()
        }
        stanzas = []
        for name, version in packages.items():
            content = package_file(name, version, architecture)
            path = package_path(name, version, architecture)
            files[path] = content
            stanzas.append(
                _control(name, version, architecture)
                + f"Filename: {path}\n"
                + f"Size: {len(content)}\n"
                + f"SHA256: {hashlib.sha256(content).hexdigest()}\n"
            )
        packages_index = "\n".join(stanzas).encode()

        for suite in SUITES:
            listed = []
            for component in COMPONENTS:
                holds_packages = (suite, component) == (
                    PACKAGES_SUITE,
                    PACKAGES_COMPONENT,
                )
                index = packages_index if holds_packages else b""
                # As the Ubuntu archive: the release file lists the index
                # without compression, which no host serves, and its two
                # compressed forms.
                forms = (
                    ("Packages", index, False),
                    ("Packages.gz", gzip.compress(index, mtime=0), True),
                    ("Packages.xz", lzma.compress(index), True),
                )
                for form, content, served in forms:
                    if served:
                        files[index_path(suite, component, architecture, form)] = (
                            content
                        )
                    listed.append(
                        f" {hashlib.sha256(content).hexdigest()} {len(content)} "
                        f"{component}/binary-{architecture}/{form}"
                    )
            release = (
                "Origin: Ubuntu\n"
                "Label: Ubuntu\n"
                f"Suite: {suite}\n"
                f"Codename: {suite}\n"
                f"Architectures: {architecture}\n"
                f"Components: {' '.join(COMPONENTS)}\n"
                f"Date: {date}\n"
                "SHA256:\n" + "\n".join(listed) + "\n"
            )
            files[release_path(suite)] = release.encode()
        return cls(files)


@dataclass(frozen=True)
class Request:
    """One request that the archive received.

    `root` is the path under which a state is served, and `path` the path of
    the file under that root. `count` is the number of requests for that file
    in the phase of the request, this one included. `status` is the HTTP
    status of the answer.
    """

    phase: str
    root: str
    path: str
    count: int
    status: int


# The HTTP status with which the archive refuses a request, or None to serve
# the file. A rule reads the phase, the root, the path and the count of the
# request, never its status, which it decides.
Refusal = Callable[[Request], "int | None"]


def serve_all(_request: Request) -> int | None:
    """The rule of an archive that refuses no request."""
    return None


@dataclass
class LocalArchive:
    """One HTTP server on a free port of 127.0.0.1.

    `roots` gives the state that the server serves under each root. `refuses`
    selects the requests that it refuses. A request for /phase/<name> starts
    the phase <name>: a container sends it between the steps that a test
    judges apart, and the count of each file starts again.
    """

    roots: Mapping[str, ArchiveState]
    refuses: Refusal = serve_all
    requests: list[Request] = field(default_factory=list)
    phase: str = FIRST_PHASE

    def __post_init__(self) -> None:
        self._counts: Counter[tuple[str, str, str]] = Counter()
        self._lock = threading.Lock()
        self._server = ThreadingHTTPServer(("127.0.0.1", 0), self._handler())
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    @property
    def address(self) -> str:
        """The address of the server, with no path."""
        return f"http://127.0.0.1:{self._server.server_address[1]}"

    def requests_of(self, phase: str) -> list[Request]:
        """The requests of one phase, in the order of their arrival."""
        with self._lock:
            return [request for request in self.requests if request.phase == phase]

    def __enter__(self) -> LocalArchive:
        self._thread.start()
        return self

    def __exit__(self, *_exception: object) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join()

    def _root_of(self, url_path: str) -> tuple[str, str] | None:
        """The root that holds *url_path*, and the path under it."""
        for root in self.roots:
            if url_path.startswith(f"{root}/"):
                return root, url_path[len(root) + 1 :]
        return None

    def _answer(self, url_path: str) -> tuple[int, bytes]:
        """The status and the content of the answer to one request."""
        if url_path.startswith(f"{PHASE_PATH}/"):
            with self._lock:
                self.phase = url_path[len(PHASE_PATH) + 1 :]
            return 200, b"\n"
        located = self._root_of(url_path)
        if located is None:
            return 404, b""
        root, path = located
        with self._lock:
            phase = self.phase
            self._counts[phase, root, path] += 1
            count = self._counts[phase, root, path]
        content = self.roots[root].files.get(path)
        served_status = 200 if content is not None else 404
        refused_status = self.refuses(Request(phase, root, path, count, served_status))
        status = served_status if refused_status is None else refused_status
        with self._lock:
            self.requests.append(Request(phase, root, path, count, status))
        return status, (content or b"") if status == 200 else b""

    def _handler(self) -> type[BaseHTTPRequestHandler]:
        archive = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_GET(self) -> None:  # noqa: N802 (the name http.server calls)
                status, content = archive._answer(self.path.lstrip("/"))
                self.send_response(status)
                self.send_header("Content-Length", str(len(content)))
                self.end_headers()
                self.wfile.write(content)

            def log_message(self, format: str, *args: object) -> None:  # noqa: A002
                """Keeps the requests out of the output of the tests."""

        return Handler
