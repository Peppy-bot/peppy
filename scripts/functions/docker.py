"""Docker buildx: build the base images, push them to GHCR, move `latest`.

The base images are what the definition file of a container node starts from.
apt in a base image, and so in every node build on top of it, installs the
packages of one dated snapshot of the Ubuntu archive, with the package files
of the regular Ubuntu mirror, and the packages of the regular mirror while the
snapshot service does not answer (see base_images/apt_snapshot.sh). A build of
the base images picks the snapshot once, a time SNAPSHOT_AGE before it starts,
and gives it to every image and to every platform.

The images are published in two steps, so that a node can be built from new
images before every node build reads them:

1. `build_all_base_images` pushes each image under a tag of its own, then
   probes each one on each platform: once with the regular Ubuntu mirror out
   of reach, once with the snapshot service out of reach. It then checks, on
   each platform, that the Rust of the image that Rust nodes build from is
   not older than the `rust-version` of the crates of peppy that each node
   builds, and that the image holds the `git` with which Cargo fetches the
   git dependencies of a node.
2. `move_latest_to` moves the `latest` tag of each image to that tag. The
   definition files of the hubs name `latest`.
"""

from __future__ import annotations

import json
import subprocess
from collections.abc import Sequence
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from pathlib import Path

from .cli import ReleaseError, console, need_cmd, prompt, run_with_error_handling
from .rust_version import RustVersion, workspace_rust_version

IMAGE_NAMESPACE = "ghcr.io/peppy-bot"
DOCKER_PLATFORMS: list[str] = ["linux/amd64", "linux/arm64"]
BUILDX_BUILDER_NAME = "peppy-multiplatform"
LATEST_TAG = "latest"

# The script of the build context that points apt at the snapshot in the build
# of a base image (`setup`) and checks a published one (see APT_PROBES).
APT_SNAPSHOT_SCRIPT = "apt_snapshot.sh"
# The build argument through which a Dockerfile receives the snapshot id.
APT_SNAPSHOT_BUILD_ARG = "APT_SNAPSHOT"
# The label in which a base image holds its snapshot id.
APT_SNAPSHOT_LABEL = "bot.peppy.apt-snapshot"
_APT_SNAPSHOT_ID_FORMAT = "%Y%m%dT%H%M%SZ"

# How far before the start of a build its snapshot lies. The snapshot service
# files a publication of the archive under the time at which the run that
# published it started, and serves it only once that run ends, which was more
# than ten minutes later when measured. Until then the snapshot of a later
# time lacks that publication: the snapshot of a time close to now can still
# change, and an image built on it would be behind its own snapshot.
SNAPSHOT_AGE = timedelta(hours=1)

# The names of the regular Ubuntu mirrors, and of the snapshot service.
UBUNTU_MIRROR_HOSTS: tuple[str, ...] = (
    "archive.ubuntu.com",
    "security.ubuntu.com",
    "ports.ubuntu.com",
)
UBUNTU_SNAPSHOT_HOST = "snapshot.ubuntu.com"
_ADDRESS_WITHOUT_ANSWER = "127.0.0.1"
# A probe that runs longer than this fails: `timeout` of coreutils, in the
# container, stops it and exits with _TIMEOUT_EXIT_STATUS. An emulated probe
# takes a few minutes.
_PROBE_TIME_LIMIT_MINUTES = 30
_TIMEOUT_EXIT_STATUS = 124


@dataclass(frozen=True)
class AptProbe:
    """A check of the apt sources of a published base image.

    `mode` is the mode of the snapshot script that the probe runs, with the
    names of `unreachable_hosts` resolved to an address where nothing answers.
    `purpose` completes "the image does not ..." when the probe fails, with
    `{snapshot}` for the snapshot id.
    """

    mode: str
    unreachable_hosts: tuple[str, ...]
    purpose: str


APT_PROBES: tuple[AptProbe, ...] = (
    AptProbe(
        mode="probe-snapshot",
        unreachable_hosts=UBUNTU_MIRROR_HOSTS,
        purpose="install from the Ubuntu snapshot {snapshot} alone",
    ),
    AptProbe(
        mode="probe-fallback",
        unreachable_hosts=(UBUNTU_SNAPSHOT_HOST,),
        purpose=(
            "install from the regular Ubuntu mirror when the snapshot service "
            "does not answer"
        ),
    ),
)
_PROBE_SCRIPT_MOUNT = "/run/apt_snapshot.sh"


@dataclass(frozen=True)
class AptSnapshot:
    """One dated snapshot of the Ubuntu archive (https://snapshot.ubuntu.com).

    `id` is the UTC time of the snapshot in the form the service reads,
    YYYYMMDDTHHMMSSZ. Raises ReleaseError for any other text.
    """

    id: str

    def __post_init__(self) -> None:
        try:
            moment = datetime.strptime(self.id, _APT_SNAPSHOT_ID_FORMAT)
        except ValueError:
            moment = None
        # strptime also reads fields that have fewer digits than the form.
        if moment is None or moment.strftime(_APT_SNAPSHOT_ID_FORMAT) != self.id:
            raise ReleaseError(
                f"'{self.id}' is not an Ubuntu snapshot id: "
                "it is a UTC time as YYYYMMDDTHHMMSSZ"
            )

    @classmethod
    def at(cls, moment: datetime) -> AptSnapshot:
        """The snapshot of the archive as it is at *moment*.

        *moment* carries its time zone: a time without one names no moment.
        """
        if moment.tzinfo is None:
            raise ValueError("a snapshot is taken at a time that has a time zone")
        return cls(moment.astimezone(UTC).strftime(_APT_SNAPSHOT_ID_FORMAT))


@dataclass(frozen=True)
class BaseImage:
    """A base Docker image to build and push.

    `holds_rust` is true for an image whose Rust toolchain builds the Rust
    nodes.
    """

    name: str
    dockerfile_dir: str
    repo: str
    holds_rust: bool = False


BASE_IMAGES: list[BaseImage] = [
    BaseImage(
        name="python-uv",
        dockerfile_dir="python_uv",
        repo=f"{IMAGE_NAMESPACE}/python-uv-base",
    ),
    BaseImage(
        name="rust-cargo",
        dockerfile_dir="rust_cargo",
        repo=f"{IMAGE_NAMESPACE}/rust-cargo-base",
        holds_rust=True,
    ),
]

# The manifest, relative to the repository, of the workspace whose crates each
# node builds: a Rust node builds the peppylib of this workspace, and cargo
# refuses to build it with a Rust older than its `rust-version`.
NODE_CRATES_MANIFEST = Path("peppy-shared") / "Cargo.toml"


def _run_buildx(arguments: Sequence[str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["docker", "buildx", *arguments],
        capture_output=True,
        text=True,
        check=False,
    )


def _buildx_builder_exists(builder_name: str) -> bool:
    """Whether Docker knows the buildx builder, also when it does not run.

    Raises ReleaseError when Docker does not say.
    """
    result = _run_buildx(["inspect", builder_name])
    if result.returncode == 0:
        return True
    if f'no builder "{builder_name}" found' in result.stderr:
        return False
    raise ReleaseError(
        f"cannot inspect buildx builder '{builder_name}' "
        f"(exit {result.returncode}): {result.stderr.strip()}"
    )


def _create_buildx_builder(builder_name: str) -> None:
    """Create the buildx builder, which does not run yet."""
    console.print(f"Creating buildx builder [bold]{builder_name}[/bold]...")
    result = _run_buildx(
        ["create", "--name", builder_name, "--driver", "docker-container"]
    )
    if result.returncode != 0:
        raise ReleaseError(
            f"failed to create buildx builder '{builder_name}' "
            f"(exit {result.returncode}): {result.stderr.strip()}"
        )


def _parse_builder_platforms(inspect_output: str) -> set[str]:
    """The platforms that `docker buildx inspect` printed for a builder.

    The set is empty for a builder that does not run: Docker prints the
    platforms of a running one only.
    """
    platforms: set[str] = set()
    for line in inspect_output.splitlines():
        # Line format: "Platforms: linux/amd64, linux/arm64, ..."
        _, found, value = line.partition("Platforms:")
        if not found:
            continue
        for platform in value.split(","):
            # Strip qualifiers like linux/arm64/v8 -> linux/arm64
            parts = platform.strip().split("/")
            if len(parts) < 2:
                continue
            platforms.add(f"{parts[0]}/{parts[1]}")
    return platforms


def _start_buildx_builder(builder_name: str) -> set[str]:
    """Start the buildx builder unless it runs, and return its platforms.

    Raises ReleaseError, with the answer of Docker, when the builder does not
    run after that. Docker exits with 0 for some of these builders, such as a
    paused one, and names the cause in an `Error:` line of its answer.
    """
    console.print(f"Checking that buildx builder [bold]{builder_name}[/bold] runs...")
    result = _run_buildx(["inspect", "--bootstrap", builder_name])
    if result.returncode == 0:
        # buildx before 0.38 counts the start in the time limit of the status,
        # so its answer to a slow start lacks the platforms of a builder that
        # runs.
        result = _run_buildx(["inspect", builder_name])
    platforms = _parse_builder_platforms(result.stdout)
    if result.returncode != 0 or not platforms:
        answer = f"{result.stdout}{result.stderr}".strip()
        raise ReleaseError(
            f"buildx builder '{builder_name}' does not start. Docker answers:\n{answer}"
        )
    return platforms


def _ensure_buildx_builder() -> None:
    """Ensure that a multi-platform buildx builder runs, with QEMU support.

    Creates the builder only when Docker knows none of that name, and never
    removes one. Raises ReleaseError if the builder does not start, or if the
    required platforms are not available (typically means QEMU is not
    registered).
    """
    if not _buildx_builder_exists(BUILDX_BUILDER_NAME):
        _create_buildx_builder(BUILDX_BUILDER_NAME)

    missing = set(DOCKER_PLATFORMS) - _start_buildx_builder(BUILDX_BUILDER_NAME)
    if missing:
        raise ReleaseError(
            f"buildx builder '{BUILDX_BUILDER_NAME}' is missing platforms: "
            f"{', '.join(sorted(missing))}.\n"
            "Register QEMU with:\n"
            "  docker run --privileged --rm tonistiigi/binfmt --install all\n"
            "Then retry."
        )


def validate_docker_environment() -> None:
    """Check Docker and buildx. GHCR authorizes the push with Docker's credentials."""
    need_cmd("docker")

    result = _run_buildx(["version"])
    if result.returncode != 0:
        raise ReleaseError(
            "docker buildx is not available. "
            "Install it or upgrade Docker: https://docs.docker.com/buildx/install/"
        )

    _ensure_buildx_builder()
    console.print(
        f"[green]Buildx:[/green] builder [bold]{BUILDX_BUILDER_NAME}[/bold] "
        f"ready for {', '.join(DOCKER_PLATFORMS)}"
    )


def build_and_push_base_image(
    image: BaseImage,
    tag: str,
    snapshot: AptSnapshot,
    base_images_dir: Path,
) -> None:
    """Build one base image on *snapshot* and push it under *tag* alone.

    The build context is *base_images_dir*, which holds the two scripts that
    the Dockerfile of every image gives to the image.
    """
    cmd: list[str] = [
        "docker",
        "buildx",
        "build",
        "--builder",
        BUILDX_BUILDER_NAME,
        "--platform",
        ",".join(DOCKER_PLATFORMS),
        "--push",
        "--build-arg",
        f"{APT_SNAPSHOT_BUILD_ARG}={snapshot.id}",
        "--label",
        f"{APT_SNAPSHOT_LABEL}={snapshot.id}",
        "--label",
        "org.opencontainers.image.source=https://github.com/Peppy-bot/peppy",
        "--file",
        str(base_images_dir / image.dockerfile_dir / "Dockerfile"),
        "-t",
        f"{image.repo}:{tag}",
        str(base_images_dir),
    ]

    console.print(
        f"Building and pushing [bold]{image.repo}:{tag}[/bold] "
        f"on the Ubuntu snapshot {snapshot.id}..."
    )

    result = subprocess.run(cmd, check=False)
    if result.returncode != 0:
        raise ReleaseError(
            f"docker buildx build failed for {image.repo} (exit {result.returncode})"
        )


def probe_base_image(
    image: BaseImage,
    tag: str,
    snapshot: AptSnapshot,
    base_images_dir: Path,
) -> None:
    """Check the apt sources of the published *image*:*tag* on *snapshot*.

    On each platform, a container of the image pulled from GHCR runs
    each probe of APT_PROBES. Each one checks that apt reads the mirror list
    alone, updates the index, checks that the update selected the source that
    is in reach, and installs a package. The probe with the regular Ubuntu
    mirror out of reach also checks that the index upgrades no package of the
    image. A probe fails when it does not end within
    _PROBE_TIME_LIMIT_MINUTES. Raises ReleaseError when a probe fails.
    """
    reference = f"{image.repo}:{tag}"
    for platform in DOCKER_PLATFORMS:
        for probe in APT_PROBES:
            cmd: list[str] = [
                "docker",
                "run",
                "--rm",
                "--pull",
                "always",
                "--platform",
                platform,
            ]
            for host in probe.unreachable_hosts:
                cmd.extend(["--add-host", f"{host}:{_ADDRESS_WITHOUT_ANSWER}"])
            cmd.extend(
                [
                    "--volume",
                    f"{base_images_dir / APT_SNAPSHOT_SCRIPT}:{_PROBE_SCRIPT_MOUNT}:ro",
                    reference,
                    "timeout",
                    f"{_PROBE_TIME_LIMIT_MINUTES}m",
                    "sh",
                    _PROBE_SCRIPT_MOUNT,
                    probe.mode,
                    snapshot.id,
                ]
            )

            console.print(
                f"Probing [bold]{reference}[/bold] on {platform} ({probe.mode})..."
            )

            result = subprocess.run(cmd, check=False)
            if result.returncode == 0:
                continue
            purpose = probe.purpose.format(snapshot=snapshot.id)
            if result.returncode == _TIMEOUT_EXIT_STATUS:
                raise ReleaseError(
                    f"{reference} on {platform} does not {purpose}: the probe "
                    f"did not end within {_PROBE_TIME_LIMIT_MINUTES} minutes"
                )
            raise ReleaseError(
                f"{reference} on {platform} does not {purpose} "
                f"(exit {result.returncode})"
            )


def _run_in_published_image(
    reference: str, platform: str, command: Sequence[str]
) -> subprocess.CompletedProcess[str]:
    """Run *command* in a container of the image that GHCR serves under
    *reference* for *platform*, not of a copy that this host holds.

    The stderr of the result holds no progress of the pull.
    """
    return subprocess.run(
        [
            "docker",
            "run",
            "--rm",
            "--quiet",
            "--pull",
            "always",
            "--platform",
            platform,
            reference,
            *command,
        ],
        capture_output=True,
        text=True,
        check=False,
    )


def probe_rust_release(image: BaseImage, tag: str, required: RustVersion) -> None:
    """Check that the Rust of the published *image*:*tag* builds a Rust node.

    On each platform, a container of the image pulled from GHCR prints
    the release of its rustc. Raises ReleaseError when a container does not
    print one, or prints one older than *required*.
    """
    reference = f"{image.repo}:{tag}"
    for platform in DOCKER_PLATFORMS:
        console.print(f"Probing [bold]{reference}[/bold] on {platform} (rustc)...")
        result = _run_in_published_image(reference, platform, ["rustc", "--version"])
        if result.returncode != 0:
            raise ReleaseError(
                f"{reference} on {platform} does not run rustc "
                f"(exit {result.returncode}): {result.stderr.strip()}"
            )
        found = RustVersion.of_rustc(result.stdout)
        if found < required:
            raise ReleaseError(
                f"{reference} on {platform} holds Rust {found}: a Rust node "
                f"needs Rust {required}, the rust-version of {NODE_CRATES_MANIFEST}"
            )


def probe_cargo_git(image: BaseImage, tag: str) -> None:
    """Check that Cargo finds a `git` in the published *image*:*tag*.

    On each platform, a container of the image pulled from GHCR runs
    `git --version`, the command by which Cargo decides whether it can fetch
    a git dependency with `git`. Raises ReleaseError when it fails.
    """
    reference = f"{image.repo}:{tag}"
    for platform in DOCKER_PLATFORMS:
        console.print(f"Probing [bold]{reference}[/bold] on {platform} (git)...")
        result = _run_in_published_image(reference, platform, ["git", "--version"])
        if result.returncode != 0:
            raise ReleaseError(
                f"{reference} on {platform} does not run git, with which Cargo "
                "fetches the git dependencies of a Rust node "
                f"(exit {result.returncode}): {result.stderr.strip()}"
            )


def build_all_base_images(
    scripts_dir: Path, tag: str, snapshot: AptSnapshot, rust_version: RustVersion
) -> None:
    """Build every base image on *snapshot*, push it under *tag*, and probe it.

    The probes check the apt sources of each image, and, for each image that
    holds a Rust, that it is not older than *rust_version* and that Cargo
    finds a `git`. `latest` does not move: see `move_latest_to`.
    """
    base_images_dir = scripts_dir / "base_images"

    for image in BASE_IMAGES:
        build_and_push_base_image(image, tag, snapshot, base_images_dir)

    for image in BASE_IMAGES:
        probe_base_image(image, tag, snapshot, base_images_dir)

    for image in BASE_IMAGES:
        if image.holds_rust:
            probe_rust_release(image, tag, rust_version)
            probe_cargo_git(image, tag)

    console.print()
    for image in BASE_IMAGES:
        console.print(
            f"[green]Pushed:[/green] {image.repo}:{tag} (Ubuntu snapshot {snapshot.id})"
        )


def read_apt_snapshot(image: BaseImage, tag: str) -> AptSnapshot:
    """Return the snapshot that *image*:*tag* on GHCR holds in its label.

    Raises ReleaseError when the tag cannot be read, lacks a platform of
    DOCKER_PLATFORMS, holds no snapshot on one of them, or holds more than
    one snapshot.
    """
    reference = f"{image.repo}:{tag}"
    result = _run_buildx(
        ["imagetools", "inspect", reference, "--format", "{{json .Image}}"]
    )
    if result.returncode != 0:
        raise ReleaseError(f"cannot read {reference}: {result.stderr.strip()}")

    try:
        image_of_platform = json.loads(result.stdout)
    except ValueError as e:
        raise ReleaseError(
            f"cannot read the image configuration of {reference}: {e}"
        ) from e
    # buildx keys the images of a multi-platform tag by platform. For a tag
    # of one platform it gives the image itself, which has no such key.
    if not isinstance(image_of_platform, dict):
        raise ReleaseError(f"{reference} is not a multi-platform image")

    snapshots: set[AptSnapshot] = set()
    for platform in DOCKER_PLATFORMS:
        platform_image = image_of_platform.get(platform)
        if not isinstance(platform_image, dict):
            raise ReleaseError(f"{reference} has no {platform}")
        # An image without a label has a null `config` or null `Labels`.
        labels = (platform_image.get("config") or {}).get("Labels") or {}
        snapshot_id = labels.get(APT_SNAPSHOT_LABEL)
        if not isinstance(snapshot_id, str):
            raise ReleaseError(
                f"{reference} on {platform} has no {APT_SNAPSHOT_LABEL} label: "
                "it does not read an Ubuntu snapshot"
            )
        snapshots.add(AptSnapshot(snapshot_id))

    if len(snapshots) != 1:
        found = ", ".join(sorted(snapshot.id for snapshot in snapshots))
        raise ReleaseError(
            f"the platforms of {reference} read different Ubuntu snapshots: {found}"
        )
    return snapshots.pop()


def move_latest_to(tag: str) -> None:
    """Move the `latest` tag of every base image to the image under *tag*.

    Reads the snapshot of every image first, and moves no `latest` unless they
    all read the same one: `latest` names images of one build.
    """
    snapshot_of_repo = {
        image.repo: read_apt_snapshot(image, tag) for image in BASE_IMAGES
    }
    snapshots = set(snapshot_of_repo.values())
    if len(snapshots) != 1:
        found = ", ".join(
            f"{repo}:{tag} reads {snapshot.id}"
            for repo, snapshot in snapshot_of_repo.items()
        )
        raise ReleaseError(
            f"the base images under {tag} read different Ubuntu snapshots "
            f"({found}): build them again"
        )
    snapshot = snapshots.pop()

    for image in BASE_IMAGES:
        result = subprocess.run(
            [
                "docker",
                "buildx",
                "imagetools",
                "create",
                "--tag",
                f"{image.repo}:{LATEST_TAG}",
                f"{image.repo}:{tag}",
            ],
            check=False,
        )
        if result.returncode != 0:
            raise ReleaseError(
                f"cannot move {image.repo}:{LATEST_TAG} to {tag} "
                f"(exit {result.returncode}). Run this again: `{LATEST_TAG}` "
                "of the base images must name one build."
            )

    console.print()
    for image in BASE_IMAGES:
        console.print(
            f"[green]Moved:[/green] {image.repo}:{LATEST_TAG} is {image.repo}:{tag} "
            f"(Ubuntu snapshot {snapshot.id})"
        )


def _utc_now() -> datetime:
    return datetime.now(UTC)


def _require_tag(tag: str | None) -> str:
    """Return *tag*, or the answer to a prompt for one when it is None."""
    if tag is None:
        tag = prompt("Tag of the base images (example: v0.0.1)")
    if not tag:
        raise ReleaseError("tag cannot be empty")
    if tag == LATEST_TAG:
        raise ReleaseError(
            f"'{LATEST_TAG}' is not a tag of its own: "
            "it moves to a tag once nodes build from that tag"
        )
    return tag


def _run_build(tag: str | None) -> None:
    """Build the base images on one snapshot and push them under a tag.

    The snapshot is the archive as it was SNAPSHOT_AGE before this starts.
    """
    validate_docker_environment()
    tag = _require_tag(tag)

    snapshot = AptSnapshot.at(_utc_now() - SNAPSHOT_AGE)
    scripts_dir = Path(__file__).resolve().parent.parent
    rust_version = workspace_rust_version(scripts_dir.parent / NODE_CRATES_MANIFEST)
    build_all_base_images(scripts_dir, tag, snapshot, rust_version)

    console.print()
    console.print(
        f"Build one Python node and one Rust node from the tag {tag} on each "
        f"platform, then move `{LATEST_TAG}` to it:\n"
        f"  ./scripts/build_release.sh --base-images-latest --tag {tag}"
    )


def _run_move_latest(tag: str | None) -> None:
    """Move `latest` of the base images to a tag that `_run_build` pushed."""
    validate_docker_environment()
    move_latest_to(_require_tag(tag))


def main(tag: str | None = None) -> None:
    """Build, push and probe the base images. Prompts for the tag when None."""
    run_with_error_handling(lambda: _run_build(tag))


def move_latest_main(tag: str | None = None) -> None:
    """Move `latest` of the base images. Prompts for the tag when None."""
    run_with_error_handling(lambda: _run_move_latest(tag))
