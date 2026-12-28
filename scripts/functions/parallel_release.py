"""Build a peppy release on several machines at once, then publish it.

`.github/workflows/parallel-release.yml` runs the stages of this module on
separate runners, so each archive builds natively on a runner of its own
platform, all three at once, and no stage starts a VM:

- `prepare` (Linux x86_64): the branch check, the honez commit the release is
  built from (see release_honez.py), the docs gate (the docs against the
  code, and the concepts video against the docs; see release_docs_gate.py),
  the drafted release notes, and the version they give the release (see
  release_version.py), whose tag must be new, written to a release plan that
  every later stage reads. The check of the concepts video runs in the pixi
  workspace of the video, which has that one platform; with
  `--skip-video-check` the stage runs on any host.
- `bindings` (macOS ARM64): the peppylib native bindings for every platform.
- `apptainer` (Linux): apptainer for the host's architecture.
- `build` (one per target): one release archive, built from the plan's commit.
- `hub-check` (Linux): every hub of the hub set the release recorded, read at
  its commit by the daemon of the host's archive, installed, and its
  repository index checked there (see release_install_check.py).
- `publish` (Linux): the tag of the release on honez and on every hub of the
  set, a check that the archive of the host, installed, reads the default
  hubs at that tag, the GitHub release from the three archives, then the
  notes committed on top of the release commit and merged into `dev`, and
  `main` fast-forwarded to them. Merges into `dev` since the build go into
  the next release. A publish started again after a failure does only the
  steps the failure left undone.
- `live-check` (any host): peppy.bot and docs.peppy.bot read until they serve
  the published release: install.sh, every archive, and the notes on the
  changelog page (see release_live_check.py).

The provisioning stages exist because a native build cannot produce everything
it embeds. Every peppy binary carries the peppylib bindings of all three
platforms, and only macOS builds the macOS one. The macOS build ships the
apptainer its Linux VM runs containers with, and a release build (under
PEPPY_CROSS_ARCH) looks for apptainer of both Linux architectures, building a
missing one in a Lima VM. Provisioned by the machines that build them natively,
the same bindings and apptainer reach every archive.

No stage asks a question: every answer a release needs is an option of the
stage that needs it, and the drafted notes, with the version they give the
release, are published as they are.
"""

from __future__ import annotations

import argparse
import fnmatch
import json
import os
import re
import shutil
import subprocess
import tarfile
import tempfile
import time
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path

import httpx
from rich.markup import escape

from .build import (
    BUILD_COMMANDS,
    BuildArtifact,
    _release_rustflags,
    build_and_package,
    build_cache_root,
    release_archive_name,
    release_dist_dir,
)
from .cli import (
    RELEASE_TRIPLES,
    ReleaseError,
    console,
    get_native_triple,
    is_linux,
    is_macos_arm64,
    need_cmd,
    require_release_token,
    run_with_error_handling,
    validate_release_environment,
)
from .download import download
from .github import (
    ReleaseInfo,
    RepoSlug,
    build_github_client,
    delete_draft_release,
    find_draft_releases,
    find_published_release,
    get_release,
    github_api,
    github_repo_slug,
    parse_release_response,
    publish_release,
    replace_and_upload_asset,
)
from .hub_ci import load_release_set, parse_release_version, resolve
from .lima import (
    GO_LINUX_AMD64_SHA256,
    GO_LINUX_ARM64_SHA256,
    GO_VERSION,
    PREBUILT_SO_FILES,
    missing_prebuilt_so_files,
    require_prebuilt_peppylib_so,
)
from .release_docs_gate import verify_docs_gate
from .release_honez import (
    honez_tag_target,
    read_merged_honez,
    require_no_honez_tag_elsewhere,
)
from .release_hubs import hub_tag_targets
from .release_install_check import check_hub_set, check_release_install
from .release_line import (
    ALIGNED_BRANCH,
    GIT_REMOTE,
    RELEASE_BRANCH,
    latest_release_tag,
    update_release_branch,
    verify_publish_branch_state,
    verify_release_branch_state,
)
from .release_live_check import release_live_checks, wait_until_live
from .release_notes import (
    CHANGELOG_URL,
    ReleaseNotesInput,
    fetch_release_body_html,
    generate_release_notes_file,
    release_notes_file,
)
from .release_summary import (
    DraftedRelease,
    ReleaseContent,
    collect_release_changes,
    generate_release_draft,
)
from .release_tags import tag_release
from .release_version import ReleaseVersion
from .repo import (
    commit_paths,
    detached_worktree,
    fetch_tag,
    get_changed_paths,
    get_commit,
    get_commits_changing,
    get_parents,
    get_repo_root,
    is_ancestor,
    merge_into_current_branch,
    push_branch,
)
from .verify_release import verify_all_releases

# File names the provisioning stages write and the build stage reads.
BINDINGS_ARCHIVE = "peppylib-bindings.tgz"
BINDINGS_DIR_NAME = "so"


def apptainer_archive_name(arch: str) -> str:
    return f"apptainer-{arch}.tgz"


# --- the release plan ---


@dataclass(frozen=True)
class ReleasePlan:
    """What every stage after `prepare` builds and publishes: the tag, the
    commit the archives are built from, the commit of honez that the
    lockfiles of that commit hold, and the drafted release content."""

    tag: str
    release_commit: str
    honez_commit: str
    content: ReleaseContent

    def write(self, path: Path) -> None:
        path.parent.mkdir(parents=True, exist_ok=True)
        payload = {
            "tag": self.tag,
            "release_commit": self.release_commit,
            "honez_commit": self.honez_commit,
            "title": self.content.title,
            "description": self.content.description,
            "notes": self.content.notes,
        }
        path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")

    @classmethod
    def load(cls, path: Path) -> ReleasePlan:
        try:
            payload = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as e:
            raise ReleaseError(f"cannot read the release plan {path}: {e}") from e
        if not isinstance(payload, dict):
            raise ReleaseError(f"the release plan {path} is not a JSON object")
        fields: dict[str, str] = {}
        for name in (
            "tag",
            "release_commit",
            "honez_commit",
            "title",
            "description",
            "notes",
        ):
            value = payload.get(name)
            if not isinstance(value, str) or not value.strip():
                raise ReleaseError(f"the release plan {path} has no usable '{name}'")
            fields[name] = value
        if not resolve.is_commit(fields["honez_commit"]):
            raise ReleaseError(
                f"the release plan {path} names `{fields['honez_commit']}` as "
                f"the commit of honez, which is no 40-character lowercase hex "
                f"commit"
            )
        return cls(
            tag=parse_release_version(fields["tag"]),
            release_commit=fields["release_commit"],
            honez_commit=fields["honez_commit"],
            content=ReleaseContent(
                title=fields["title"],
                description=fields["description"],
                notes=fields["notes"],
            ),
        )


# --- helpers shared by the stages ---


def _triple_arch(triple: str) -> str:
    """The CPU architecture a target triple names: 'aarch64' or 'x86_64'."""
    return triple.split("-", 1)[0]


def _apptainer_cache_pattern(arch: str) -> str:
    """Glob for the apptainer cache of *arch* under the build cache root.

    The name mirrors `apptainer_cache_dir_name` in
    crates/containers-internal/build.rs (`apptainer-{version}-{arch}-nosuid`).
    The version stays a wildcard so the Rust side remains its only owner.
    """
    return f"apptainer-*-{arch}-nosuid"


def _apptainer_arches_for(target: str) -> tuple[str, ...]:
    """The apptainer builds a native build of *target* reads from the cache.

    Every release ships the apptainer of both Linux architectures: the one its
    containers run on, and the other one, which the builds for that platform
    run in an emulated VM. A Linux build provisions neither, and the macOS
    build builds a missing one in a Lima VM.
    """
    return ("aarch64", "x86_64")


def _run_cargo_build(package: str, repo_root: Path, env: dict[str, str]) -> None:
    """Release-build *package* so its build script runs; cargo's output goes
    straight to the log."""
    console.print(f"Building [bold]{package}[/bold] in release...")
    result = subprocess.run(
        ["cargo", "build", "-p", package, "--release", "--locked"],
        cwd=repo_root,
        env=env,
        check=False,
    )
    if result.returncode != 0:
        raise ReleaseError(
            f"cargo build -p {package} failed (exit {result.returncode})"
        )


def _write_tarball(archive: Path, entries: Sequence[tuple[Path, str]]) -> None:
    """Write *entries* (source path, name in the archive) to a .tgz.

    A tarball rather than the directory itself because CI artifacts keep
    neither permissions nor symlinks, and apptainer needs both.
    """
    archive.parent.mkdir(parents=True, exist_ok=True)
    with tarfile.open(archive, "w:gz") as tar:
        for source, name in entries:
            tar.add(source, arcname=name)
    console.print(f"Wrote [bold]{archive}[/bold]")


def _extract_tree(archive: Path, destination: Path) -> Path:
    """Extract an archive holding one top-level directory and return it."""
    if not archive.is_file():
        raise ReleaseError(f"provisioned archive missing: {archive}")
    with tarfile.open(archive, "r:gz") as tar:
        tops = {Path(member.name).parts[0] for member in tar.getmembers()}
        if len(tops) != 1:
            raise ReleaseError(
                f"{archive} must hold a single top-level directory, "
                f"found {sorted(tops)}"
            )
        destination.mkdir(parents=True, exist_ok=True)
        tar.extractall(destination, filter="tar")
    return destination / tops.pop()


# --- prepare ---


def _require_unused_tag(tag: str) -> None:
    """Stop when *tag*, the tag of the version the drafted release takes, already
    exists on the remote.

    GitHub attaches a release to an existing tag instead of creating it at the
    commit the release names, so the archives built from `dev` would ship
    under a tag that points somewhere else.
    """
    result = subprocess.run(
        ["git", "ls-remote", "--tags", GIT_REMOTE, f"refs/tags/{tag}"],
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        raise ReleaseError(
            f"failed to list the tags on '{GIT_REMOTE}': {result.stderr.strip()}"
        )
    if result.stdout.strip():
        raise ReleaseError(
            f"tag '{tag}' already exists on {GIT_REMOTE}, but it is the version "
            f"this release takes after the latest published release, and a "
            f"release needs a new tag. Find out what created the tag."
        )


def _print_drafted_release(draft: DraftedRelease) -> None:
    """Print the drafted release, which nobody reviews before it ships."""
    content = draft.content
    console.print()
    console.print("[bold]Drafted release[/bold]")
    console.print(f"  [bold]Version:[/bold] {draft.version.tag}")
    console.print(f"  [bold]Title:[/bold] {escape(content.title)}")
    console.print(f"  [bold]Description:[/bold] {escape(content.description)}")
    console.print("  [bold]Notes:[/bold]")
    for line in content.notes.splitlines():
        console.print(f"    {escape(line)}")
    console.print()


def _latest_release_version(
    client: httpx.Client, slug: RepoSlug
) -> ReleaseVersion | None:
    """The version of the latest published release, which the version of this
    release follows, or None when no release is published yet.

    Read before the docs gate, so a latest release that no version follows
    from stops the release before Claude runs.
    """
    previous_tag = latest_release_tag(client, slug)
    if previous_tag is None:
        console.print(
            "[yellow]No previous published release found: this release is "
            "the first one.[/yellow]"
        )
        return None
    console.print(f"The latest published release is [bold]{previous_tag}[/bold].")
    return ReleaseVersion.from_tag(previous_tag)


def _draft_release(
    previous: ReleaseVersion | None, release_commit: str, repo_root: Path
) -> DraftedRelease:
    """Draft the release from the changes since *previous*, the latest
    published release, or from the full history without one.

    Collects everything merged between the previous published release and the
    release commit (the commit subjects, the code diff, and the user
    documentation diff) and asks Claude to draft the title, description and
    notes as a self-contained list of user-facing changes, and to report
    whether they list a breaking change, which picks the version. A release
    with no user-facing change in peppy itself gets content that says it only
    pins newer hub commits. Nobody reviews the draft, so it is printed for the
    log.
    """
    if previous is None:
        console.print("Listing the full history...")
    else:
        console.print(
            f"Listing changes since last release [bold]{previous.tag}[/bold]..."
        )

    changes = collect_release_changes(previous, release_commit, repo_root)
    draft = generate_release_draft(changes, repo_root)
    _print_drafted_release(draft)
    return draft


def run_prepare(
    *,
    release_commit: str,
    open_minor_docs_pr: bool,
    skip_docs_check: bool,
    skip_video_check: bool,
    skip_translations_check: bool = False,
    plan_path: Path,
) -> None:
    """Check the release can start from *release_commit*, draft it, and write
    its plan.

    The version of the release is the one its drafted notes give it after the
    latest published release, and its tag must be new. The release is built
    from the commit of honez that the lockfiles hold, which `main` of honez
    must hold, and honez must not carry the tag of the release at another
    commit: the plan records that commit, which `publish` tags.
    """
    token = validate_release_environment(required_commands=("git", "claude"))
    repo_root = get_repo_root()
    os.chdir(repo_root)

    dev_commit = verify_release_branch_state()
    if dev_commit != release_commit:
        raise ReleaseError(
            f"'{RELEASE_BRANCH}' is at {dev_commit[:12]}, but this run builds "
            f"{release_commit[:12]}. Every stage builds the commit the run "
            f"started from; start a new run from the current '{RELEASE_BRANCH}'."
        )

    slug = github_repo_slug()
    client = build_github_client(token)
    previous = _latest_release_version(client, slug)
    honez_commit = read_merged_honez(client, slug.owner, repo_root)

    if skip_docs_check:
        console.print(
            "[yellow]WARNING: skipping the docs freshness check "
            "(--skip-docs-check). This release may document behaviour that no "
            "longer matches the code.[/yellow]"
        )
    if skip_video_check:
        console.print(
            "[yellow]WARNING: skipping the check of the concepts video "
            "(--skip-video-check). This release may show a video that states "
            "what the docs no longer state.[/yellow]"
        )
    if skip_translations_check:
        console.print(
            "[yellow]WARNING: skipping the check of translated docs "
            "(--skip-translations-check). This release may ship translated "
            "pages that lag behind English.[/yellow]"
        )
    if not (skip_docs_check and skip_video_check and skip_translations_check):
        verify_docs_gate(
            client,
            slug,
            release_commit,
            repo_root,
            open_minor_docs_pr=open_minor_docs_pr,
            skip_docs_check=skip_docs_check,
            skip_video_check=skip_video_check,
            skip_translations_check=skip_translations_check,
        )

    draft = _draft_release(previous, release_commit, repo_root)
    tag = draft.version.tag
    _require_unused_tag(tag)
    require_no_honez_tag_elsewhere(client, slug.owner, honez_commit, tag)
    ReleasePlan(
        tag=tag,
        release_commit=release_commit,
        honez_commit=honez_commit,
        content=draft.content,
    ).write(plan_path)
    console.print(f"Wrote the release plan for [bold]{tag}[/bold]: {plan_path}")


# --- provisioning ---


def run_bindings(output_dir: Path) -> None:
    """Build the peppylib bindings of every release platform and pack them.

    A release build of the generator crate runs its build script in the
    release profile, which builds the macOS binding and cross-compiles both
    Linux ones, as the macOS release build does. PEPPYLIB_REBUILD forces them
    fresh as build_release.sh does, and the release RUSTFLAGS reach the nested
    binding builds the way they do inside a release build.
    """
    if not is_macos_arm64():
        raise ReleaseError(
            "the bindings of every platform build on macOS ARM64 only: the macOS "
            "binding cannot be cross-compiled from Linux"
        )
    # peppylib-py's build script needs uv too, and would only say so minutes
    # into the generator build.
    for cmd in ("cargo", "rustc", "pixi", "uv"):
        need_cmd(cmd)
    repo_root = get_repo_root()
    os.chdir(repo_root)

    env = {
        **os.environ,
        "PEPPYLIB_REBUILD": "1",
        "RUSTFLAGS": _release_rustflags(repo_root),
    }
    _run_cargo_build("generator", repo_root, env)

    so_dir = require_prebuilt_peppylib_so()
    _write_tarball(
        output_dir / BINDINGS_ARCHIVE,
        [(so_dir / name, f"{BINDINGS_DIR_NAME}/{name}") for name in PREBUILT_SO_FILES],
    )


def _single_apptainer_cache(arch: str) -> Path:
    """The one complete apptainer cache for *arch* under the build cache."""
    root = build_cache_root()
    caches = [
        cache
        for cache in sorted(root.glob(_apptainer_cache_pattern(arch)))
        if (cache / "bin" / "apptainer").is_file()
    ]
    if len(caches) != 1:
        found = ", ".join(cache.name for cache in caches) or "none"
        raise ReleaseError(
            f"expected exactly one apptainer build for {arch} under {root}, "
            f"found {found}"
        )
    return caches[0]


# Go's name for each architecture and the SHA-256 of its pinned toolchain.
_GO_TARBALLS = {
    "aarch64": ("arm64", GO_LINUX_ARM64_SHA256),
    "x86_64": ("amd64", GO_LINUX_AMD64_SHA256),
}


def _install_pinned_go(arch: str) -> Path:
    """Install the Go toolchain the Lima builds pin and return its bin directory.

    containers-internal's native Linux build compiles apptainer with the `go`
    on PATH, which a runner image may lack or ship older than apptainer's
    `mconfig` accepts. The pinned, SHA-verified toolchain builds both Linux
    apptainers with the same Go whatever the runner image carries.
    """
    go_arch, sha256 = _GO_TARBALLS[arch]
    go_root = build_cache_root() / f"go-{GO_VERSION}-{go_arch}"
    go_bin = go_root / "bin"
    if (go_bin / "go").is_file():
        return go_bin

    url = f"https://go.dev/dl/go{GO_VERSION}.linux-{go_arch}.tar.gz"
    console.print(f"Installing pinned Go {GO_VERSION} for {arch}...")
    go_root.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=go_root.parent) as scratch:
        tarball = Path(scratch) / "go.tar.gz"
        if download(url, tarball) != sha256:
            raise ReleaseError(f"{url} does not match its pinned SHA-256")
        tree = _extract_tree(tarball, Path(scratch) / "tree")
        shutil.rmtree(go_root, ignore_errors=True)
        tree.rename(go_root)
    return go_bin


def run_apptainer(output_dir: Path) -> None:
    """Build apptainer for this Linux host's architecture and pack it.

    A release build of the containers crate runs its build script, which
    builds apptainer from source into the build cache with the pinned Go, or
    keeps a complete cache already there.
    """
    if not is_linux():
        raise ReleaseError(
            "apptainer builds natively on Linux only; run this stage on a Linux "
            "machine of the architecture it is for"
        )
    for cmd in ("cargo", "rustc"):
        need_cmd(cmd)
    repo_root = get_repo_root()
    os.chdir(repo_root)

    arch = _triple_arch(get_native_triple())
    env = dict(os.environ)
    env["PATH"] = f"{_install_pinned_go(arch)}{os.pathsep}{env.get('PATH', '')}"
    # Never let the build swap the pinned toolchain for a downloaded one.
    env["GOTOOLCHAIN"] = "local"
    _run_cargo_build("containers", repo_root, env)

    cache = _single_apptainer_cache(arch)
    _write_tarball(output_dir / apptainer_archive_name(arch), [(cache, cache.name)])


# --- build ---


def _seed_apptainer_cache(provisioned_dir: Path, arch: str) -> Path:
    """Unpack the provisioned apptainer for *arch* where the build looks for it."""
    tree = _extract_tree(
        provisioned_dir / apptainer_archive_name(arch), build_cache_root()
    )
    if not fnmatch.fnmatch(tree.name, _apptainer_cache_pattern(arch)):
        raise ReleaseError(
            f"the provisioned apptainer for {arch} unpacked to '{tree.name}', "
            f"which is not a cache for {arch}"
        )
    return _single_apptainer_cache(arch)


def _unpack_bindings(provisioned_dir: Path, destination: Path) -> Path:
    """Unpack the provisioned bindings and return the directory holding them."""
    so_dir = _extract_tree(provisioned_dir / BINDINGS_ARCHIVE, destination)
    missing = missing_prebuilt_so_files(so_dir)
    if missing:
        raise ReleaseError(f"the provisioned bindings lack {', '.join(missing)}")
    return so_dir


def run_build(*, plan_path: Path, target: str, provisioned_dir: Path) -> None:
    """Build and verify the release archive of *target* on a host of its own.

    The provisioned bindings are embedded through PEPPYLIB_PREBUILT_SO_DIR, the
    way a Linux build in the Lima VM of `build_release.sh --local` embeds the
    bindings the macOS build made, and the provisioned apptainer builds fill
    the cache the build reads.
    """
    for cmd in BUILD_COMMANDS:
        need_cmd(cmd)
    plan = ReleasePlan.load(plan_path)
    native = get_native_triple()
    if target != native:
        raise ReleaseError(
            f"this host builds {native}, not {target}: every archive is built "
            f"natively on a machine of its own platform"
        )

    repo_root = get_repo_root()
    os.chdir(repo_root)
    head = get_commit("HEAD")
    if head != plan.release_commit:
        raise ReleaseError(
            f"the checkout is at {head[:12]}, but the release plan builds "
            f"{plan.release_commit[:12]}"
        )

    for arch in _apptainer_arches_for(target):
        cache = _seed_apptainer_cache(provisioned_dir, arch)
        console.print(f"Seeded apptainer for {arch}: {cache}")

    with tempfile.TemporaryDirectory(prefix="peppylib-bindings-") as scratch:
        so_dir = _unpack_bindings(provisioned_dir, Path(scratch))
        os.environ["PEPPYLIB_PREBUILT_SO_DIR"] = str(so_dir)
        artifact = build_and_package(plan.tag, target, repo_root)

    verify_all_releases(artifact.asset_path.parent, [target], ships_other_platform=True)
    console.print(
        f"[green]Built and verified:[/green] {artifact.asset_path}", soft_wrap=True
    )


# --- publish ---


def _stage_archives(archives_dir: Path, dist_dir: Path) -> list[BuildArtifact]:
    """Copy the archive of every release target into the dist directory, where
    the archive verification and the uploads read them."""
    dist_dir.mkdir(parents=True, exist_ok=True)
    artifacts: list[BuildArtifact] = []
    for triple in RELEASE_TRIPLES:
        name = release_archive_name(triple)
        source = archives_dir / name
        if not source.is_file():
            raise ReleaseError(f"the {triple} archive is missing: {source}")
        destination = dist_dir / name
        shutil.copy2(source, destination)
        artifacts.append(BuildArtifact(name, destination, triple))
    return artifacts


def _release_payload(plan: ReleasePlan) -> dict[str, object]:
    """The JSON payload for POST /repos/{owner}/{repo}/releases.

    Always a draft, published only once every archive is uploaded, and tagged
    at the exact commit the archives were built from rather than at a branch
    name, so a push to `dev` during the upload cannot retag the release.
    """
    return {
        "tag_name": plan.tag,
        "name": plan.content.title,
        "target_commitish": plan.release_commit,
        "draft": True,
        "body": plan.content.notes,
    }


def _create_draft_release(
    client: httpx.Client, slug: RepoSlug, plan: ReleasePlan
) -> ReleaseInfo:
    """Create the draft release the archives are uploaded to.

    The draft is invisible until every upload succeeds. Drafts of the same tag
    that an earlier attempt could not clean up (a killed process, a lost CI
    runner, a failed cleanup request) are deleted first, so the release never
    has more than one.
    """
    for draft in find_draft_releases(client, slug, plan.tag):
        console.print(
            f"[yellow]Deleting a draft release of {plan.tag} left by an "
            f"earlier run: {draft.html_url}[/yellow]",
            soft_wrap=True,
        )
        delete_draft_release(client, draft.release_id, slug)

    console.print(f"Creating draft release [bold]{slug.full}@{plan.tag}[/bold]...")
    response = github_api(
        client,
        "POST",
        f"{slug.api_url}/releases",
        json_data=_release_payload(plan),
    )
    return parse_release_response(response)


def _upload_archives_and_publish(
    client: httpx.Client,
    slug: RepoSlug,
    draft: ReleaseInfo,
    artifacts: list[BuildArtifact],
) -> ReleaseInfo:
    """Upload every archive to the draft, then publish it.

    Returns the published release, whose URL names its tag where the draft's
    names an untagged placeholder.

    The draft is deleted on any failure, an interrupt included (a cancelled
    CI run), so no half-uploaded release lingers on GitHub; the failure itself
    propagates to the caller.
    """
    try:
        for artifact in artifacts:
            replace_and_upload_asset(
                client, draft.release_id, artifact.asset_name, artifact.asset_path, slug
            )

        console.print("Publishing release...")
        return parse_release_response(publish_release(client, draft.release_id, slug))
    except BaseException:
        console.print(
            "[red]Upload or publish did not finish. Cleaning up draft release...[/red]"
        )
        try:
            if delete_draft_release(client, draft.release_id, slug):
                console.print("[yellow]Draft release deleted.[/yellow]")
            else:
                console.print(
                    f"[yellow]The release went live before the failure, so it is "
                    f"left in place: https://github.com/{slug.full}/releases[/yellow]",
                    soft_wrap=True,
                )
        except ReleaseError as cleanup_err:
            console.print(
                f"[red]WARNING: Failed to delete draft release "
                f"(id={draft.release_id}): {escape(str(cleanup_err))}[/red]\n"
                f"[red]Manual cleanup required: "
                f"https://github.com/{slug.full}/releases[/red]"
            )
        raise


def _require_tag_at_release_commit(plan: ReleasePlan) -> None:
    """Stop unless the remote tag of *plan* points at the plan's commit.

    A published release of the tag is this run's release only when its tag
    names the commit the archives were built from. Any other commit means the
    tag was published from somewhere else, and nothing of this run belongs on
    it.
    """
    fetch_tag(GIT_REMOTE, plan.tag)
    tagged_commit = get_commit(f"refs/tags/{plan.tag}")
    if tagged_commit != plan.release_commit:
        raise ReleaseError(
            f"a release of {plan.tag} is already published, but its tag points "
            f"at {tagged_commit[:12]}, not at {plan.release_commit[:12]}, the "
            f"commit this run built its archives from. Nothing is published "
            f"over it; find out how {plan.tag} was published, and release this "
            f"commit under a new tag."
        )


def _find_published_release(
    client: httpx.Client, slug: RepoSlug, plan: ReleasePlan
) -> ReleaseInfo | None:
    """The published release of the plan's tag, or None while there is none.

    An earlier attempt of this publish that got past the publish request
    leaves one. It is taken for this run's release only once its tag is
    checked to point at the plan's commit (`_require_tag_at_release_commit`).
    """
    release = find_published_release(client, slug, plan.tag)
    if release is None:
        return None
    _require_tag_at_release_commit(plan)
    return release


def _host_archive(artifacts: list[BuildArtifact]) -> Path:
    """The archive of the platform this host runs, which the install check
    installs: the x86_64 Linux one on the publish job's runner."""
    native = get_native_triple()
    for artifact in artifacts:
        if artifact.target_triple == native:
            return artifact.asset_path
    raise ReleaseError(f"the release has no archive for this host's {native}")


def _publish_release_unless_published(
    client: httpx.Client,
    slug: RepoSlug,
    plan: ReleasePlan,
    hub_set: resolve.HubSet,
    *,
    notes_committed: bool,
    archives_dir: Path,
    repo_root: Path,
) -> ReleaseInfo:
    """The published GitHub release of *plan*, published from the archives in
    *archives_dir* unless an earlier attempt already published it.

    Before it publishes, it tags honez and every hub of *hub_set*, and checks
    that the installed archive reads the default hubs at that tag; a failure
    in either publishes nothing. A release already published skips both: its
    honez and its hubs were tagged and checked before it went live.

    Notes committed on `dev` without a published release are refused: only a
    publish commits them, and only once the release they describe is live.
    """
    release = _find_published_release(client, slug, plan)
    if release is not None:
        console.print(
            f"[yellow]{plan.tag} is already published ({release.html_url}); "
            f"its honez and its hubs are not tagged again and its archives are "
            f"not uploaded again.[/yellow]",
            soft_wrap=True,
        )
        return release
    if notes_committed:
        raise ReleaseError(
            f"the release notes of {plan.tag} are committed on "
            f"'{RELEASE_BRANCH}', but no published release of {plan.tag} "
            f"exists. Only a publish commits them, once the release is live, so "
            f"find out what removed the release before publishing it again."
        )

    dist_dir = release_dist_dir(repo_root)
    artifacts = _stage_archives(archives_dir, dist_dir)
    verify_all_releases(dist_dir, ships_other_platform=True)
    console.print("[green]All release archives verified successfully.[/green]")
    install_archive = _host_archive(artifacts)
    tag_release(
        client,
        [
            honez_tag_target(slug.owner, plan.honez_commit),
            *hub_tag_targets(slug.owner, hub_set),
        ],
        plan.tag,
    )
    check_release_install(install_archive)
    draft = _create_draft_release(client, slug, plan)
    return _upload_archives_and_publish(client, slug, draft, artifacts)


def _is_release_notes_commit(
    commit: str, release_commit: str, notes_file: Path
) -> bool:
    """Whether *commit* is the notes commit of the release of *release_commit*.

    A publish commits the notes as a single commit on top of the release
    commit: *release_commit* is its only parent, and the release notes file of
    the tag (*notes_file*, relative to the repository root) is the only path
    it changes.
    """
    if get_parents(commit) != (release_commit,):
        return False
    return get_changed_paths(release_commit, commit) == (notes_file.as_posix(),)


def _find_release_notes_commit(
    dev_commit: str, plan: ReleasePlan, notes_file: Path
) -> str | None:
    """The notes commit of *plan* (`_is_release_notes_commit`) that `dev` holds,
    or None while `dev` holds none.

    An earlier attempt leaves it once it pushed `dev`: `dev` itself when `dev`
    had not moved since the build, else merged into `dev`. Without it, any
    other commit on `dev` since the plan's commit that changes the notes file
    would make the merge of the notes conflict, so it stops the stage, as does
    a second notes commit of the release, before anything is written.
    """
    changes = get_commits_changing(plan.release_commit, dev_commit, notes_file)
    notes_commits = [
        commit
        for commit in changes
        if _is_release_notes_commit(commit, plan.release_commit, notes_file)
    ]
    if len(notes_commits) > 1:
        raise ReleaseError(
            f"'{RELEASE_BRANCH}' holds {len(notes_commits)} release notes commits "
            f"of {plan.tag} ({', '.join(c[:12] for c in notes_commits)}), and a "
            f"publish makes one. This publish stops before it writes anything; "
            f"find out where the others come from."
        )
    if notes_commits:
        return notes_commits[0]
    if changes:
        raise ReleaseError(
            f"'{RELEASE_BRANCH}' changed {notes_file} since "
            f"{plan.release_commit[:12]}, the commit this release was built from "
            f"({', '.join(c[:12] for c in changes)}), so the notes this publish "
            f"commits on top of that commit cannot merge into '{RELEASE_BRANCH}'. "
            f"This publish stops before it writes anything; only a publish "
            f"writes the notes of its release, so find out what wrote them."
        )
    return None


def _require_main_can_fast_forward_to(commit: str, plan: ReleasePlan) -> None:
    """Stop unless `origin/main`, as the branch check fetched it, is *commit*
    or an ancestor of it.

    *commit* is where the publish moves `main`: the notes commit of *plan*,
    or the plan's commit while the notes are not committed yet, since the
    notes commit has the plan's commit as its only parent.
    """
    main_commit = get_commit(f"{GIT_REMOTE}/{ALIGNED_BRANCH}")
    if is_ancestor(main_commit, commit):
        return
    raise ReleaseError(
        f"{GIT_REMOTE}/{ALIGNED_BRANCH} is at {main_commit[:12]}, which "
        f"{plan.release_commit[:12]}, the commit this release was built from, "
        f"does not hold, so '{ALIGNED_BRANCH}' cannot fast-forward to the "
        f"release of {plan.tag}. This publish stops before it writes anything; "
        f"find out what moved '{ALIGNED_BRANCH}'."
    )


def _main_already_at(commit: str) -> bool:
    """Whether `origin/main`, as the branch check fetched it, is at *commit*."""
    return get_commit(f"{GIT_REMOTE}/{ALIGNED_BRANCH}") == commit


def _write_release_notes(
    client: httpx.Client,
    slug: RepoSlug,
    plan: ReleasePlan,
    release: ReleaseInfo,
    checkout: Path,
) -> Path:
    """Write the docs release notes of the published *release* into the
    *checkout*; return the file.

    The notes carry the release as GitHub renders it, its body as HTML and
    its publication date, so they are written from the published release
    rather than from the plan alone.
    """
    console.print("Fetching release notes...")
    release_details = get_release(client, release.release_id, slug)
    body_html = fetch_release_body_html(
        client,
        release.release_id,
        slug,
        markdown_body=release_details.get("body") or "",
    )
    notes_input = ReleaseNotesInput(
        tag=plan.tag,
        description=plan.content.description,
        release_details=release_details,
        body_html=body_html,
    )
    return generate_release_notes_file(notes_input, checkout)


def _commit_release_notes(
    client: httpx.Client, slug: RepoSlug, plan: ReleasePlan, release: ReleaseInfo
) -> str:
    """Commit the notes of the published *release* on top of the plan's commit,
    in a worktree of its own; return the notes commit.

    The checkout stays on `dev`, whatever `dev` took since the build, and the
    commit takes the notes file alone.
    """
    with detached_worktree(plan.release_commit) as tree:
        notes_path = _write_release_notes(client, slug, plan, release, tree)
        return commit_paths(
            [notes_path], f"docs: add release notes for {plan.tag}", cwd=tree
        )


def _merge_release_notes_into_dev(notes_commit: str, tag: str) -> None:
    """Merge *notes_commit* into `dev` and push it.

    `dev` is brought up to `origin/dev` first (`update_release_branch`), so a
    merge into `dev` while the publish ran stops nothing. The merge is a
    fast-forward when `dev` is still at the commit of the release, and a
    merge commit when `dev` took merges since the build.
    """
    update_release_branch()
    merge_into_current_branch(
        notes_commit, f"Merge the release notes of {tag} into '{RELEASE_BRANCH}'"
    )
    console.print(f"Pushing the release notes on '{RELEASE_BRANCH}' to {GIT_REMOTE}...")
    push_branch(GIT_REMOTE, RELEASE_BRANCH, RELEASE_BRANCH)


def _commit_notes_and_align_main(
    client: httpx.Client,
    slug: RepoSlug,
    plan: ReleasePlan,
    release: ReleaseInfo,
    *,
    notes_commit: str | None,
) -> None:
    """Commit the notes of the published *release* and merge them into `dev`,
    then fast-forward `main` to the notes commit, each unless an earlier
    attempt already did it: *notes_commit* is the notes commit `dev` already
    holds, or None.

    `main` gets the notes commit and not the `dev` tip, so it holds what the
    release shipped and none of the merges `dev` took since the build. It
    moves with a refspec push, so the working tree never leaves `dev`.
    """
    if notes_commit is not None:
        console.print(
            f"[yellow]The release notes of {plan.tag} are already committed on "
            f"'{RELEASE_BRANCH}'.[/yellow]"
        )
    else:
        notes_commit = _commit_release_notes(client, slug, plan, release)
        _merge_release_notes_into_dev(notes_commit, plan.tag)

    if _main_already_at(notes_commit):
        console.print(
            f"[yellow]'{ALIGNED_BRANCH}' is already at the release notes of "
            f"{plan.tag}.[/yellow]"
        )
        return
    console.print(f"Fast-forwarding '{ALIGNED_BRANCH}' to the release notes...")
    push_branch(GIT_REMOTE, notes_commit, ALIGNED_BRANCH)


def run_publish(*, plan_path: Path, archives_dir: Path, hub_set_path: Path) -> None:
    """Publish the planned release, doing only the steps not done yet.

    A publish is these steps, in this order:

    1. The branches are checked: `dev` must still hold the plan's commit, and
       `origin/main` must be able to fast-forward to its notes commit. `dev`
       may have taken merges since the build: the release is the plan's commit
       all the same. A failed check stops the stage before it writes anything,
       a tag of the release included.
    2. The tag of the release, `peppy-release/<tag>`, is put on honez at the
       commit the plan records, and on every hub of the hub set at the commit
       the set records (`tag_release`). A tag already there at that commit
       stays; one at another commit stops the stage before it tags anything.
    3. The archive of this host's platform, the x86_64 Linux one on the
       publish job's runner, is installed and must read every default hub at
       that tag (`check_release_install`).
    4. The GitHub release: a draft of the plan's tag at the plan's commit,
       every archive uploaded to it, then published.
    5. The release notes, written from the published release, committed on
       top of the plan's commit, and merged into `dev`: a fast-forward when
       `dev` did not move since the build. Skipped when `dev` already holds
       the notes commit.
    6. `main` fast-forwarded to the notes commit. Skipped when `origin/main`
       is there.

    Steps 2 to 4 are skipped when a published release of the tag exists and
    its tag points at the plan's commit. A failure in step 1, 2 or 3 publishes
    nothing; a tag of the release without a published binary is read by no
    peppy. A new run of the same version tests a hub at the commit its tag
    names, and stops in `prepare` while the lockfiles hold another commit of
    honez than its tag names.

    A publish that fails is started again with "Re-run failed jobs" while the
    run's artifacts exist, and the steps the failed attempt finished are then
    found done.
    """
    need_cmd("git")
    token = require_release_token()
    plan = ReleasePlan.load(plan_path)
    hub_set = load_release_set(hub_set_path)

    repo_root = get_repo_root()
    os.chdir(repo_root)
    dev_commit = verify_publish_branch_state(plan.release_commit)
    notes_commit = _find_release_notes_commit(
        dev_commit, plan, release_notes_file(plan.tag)
    )
    _require_main_can_fast_forward_to(notes_commit or plan.release_commit, plan)

    slug = github_repo_slug()
    client = build_github_client(token)
    release = _publish_release_unless_published(
        client,
        slug,
        plan,
        hub_set,
        notes_committed=notes_commit is not None,
        archives_dir=archives_dir,
        repo_root=repo_root,
    )

    # The release is live, so a failure past this point leaves only the git
    # side unfinished, which is what the re-run of this stage is for.
    try:
        _commit_notes_and_align_main(
            client,
            slug,
            plan,
            release,
            notes_commit=notes_commit,
        )
    except ReleaseError as e:
        raise ReleaseError(
            f"{e}\n"
            f"The GitHub release {plan.tag} is published ({release.html_url}), "
            f"so what is left is on '{RELEASE_BRANCH}' and '{ALIGNED_BRANCH}'. "
            f"Re-run the failed publish job: it finds the release published and "
            f"does only the steps left."
        ) from e

    console.print(
        f"[green]Release notes merged into '{RELEASE_BRANCH}' and "
        f"'{ALIGNED_BRANCH}' fast-forwarded to them.[/green] They feed "
        f"https://forum.peppy.bot/c/peppy-os/announcements/6 and {CHANGELOG_URL}"
    )
    # Last, so the run's output ends on the outcome and where to read it.
    # soft_wrap keeps the URL whole on a narrow CI console.
    console.print(
        f"\n[bold green]Released {plan.tag}.[/bold green] "
        f"Release notes: {release.html_url}",
        soft_wrap=True,
    )


# --- hub-check ---


def run_hub_check(*, hub_set_path: Path, archive: Path) -> None:
    """Check every hub of the hub set at its commit with *archive*, the archive
    of this host's platform: its daemon, installed, reads every hub, and each
    hub's repository index is checked at its commit (`check_hub_set`)."""
    need_cmd("git")
    check_hub_set(load_release_set(hub_set_path), archive)


# --- live-check ---

# install.sh, relative to the repository root.
INSTALL_SCRIPT = Path("scripts/install.sh")


def run_live_check(*, tag: str) -> None:
    """Wait until peppy.bot and docs.peppy.bot serve the published release
    *tag*: install.sh, every archive, and its notes on the changelog page.

    Run from a checkout of the release commit, whose install.sh is the one
    `main` holds once publish fast-forwarded it.
    """
    install_script = (get_repo_root() / INSTALL_SCRIPT).read_bytes()
    checks = release_live_checks(tag, github_repo_slug(), install_script)
    with httpx.Client(follow_redirects=True, timeout=30.0) as client:
        wait_until_live(checks, client, sleep=time.sleep, clock=time.monotonic)
    console.print(f"\n[bold green]Users get {tag}.[/bold green]")


# --- command line ---


def _release_tag(value: str) -> str:
    try:
        return parse_release_version(value)
    except ReleaseError as e:
        raise argparse.ArgumentTypeError(str(e)) from e


def _commit_sha(value: str) -> str:
    sha = value.strip().lower()
    if not re.fullmatch(r"[0-9a-f]{40}", sha):
        raise argparse.ArgumentTypeError(
            f"expected a full 40-character commit SHA, got {value!r}"
        )
    return sha


def _parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        prog="parallel-release",
        description=(
            "Build a peppy release on several machines at once, one stage at a "
            "time, then publish it. .github/workflows/parallel-release.yml runs "
            "the stages."
        ),
    )
    stages = parser.add_subparsers(dest="stage", required=True)

    prepare = stages.add_parser(
        "prepare",
        help=(
            "Check the release can start, run the docs gate, draft the notes "
            "and the version they give the release."
        ),
    )
    prepare.add_argument(
        "--release-commit",
        required=True,
        type=_commit_sha,
        help="The commit every stage builds; 'dev' must point at it.",
    )
    prepare.add_argument(
        "--minor-docs-pr",
        required=True,
        action=argparse.BooleanOptionalAction,
        help=(
            "Whether to open the optional pull request applying the docs "
            "check's minor suggestions. The release continues either way."
        ),
    )
    prepare.add_argument(
        "--skip-docs-check",
        action="store_true",
        help=(
            "Skip the docs freshness gate; a release shipped this way can "
            "document behaviour that no longer exists."
        ),
    )
    prepare.add_argument(
        "--skip-video-check",
        action="store_true",
        help=(
            "Skip the check of the concepts video against the docs; a release "
            "shipped this way can show a video that states what the docs no "
            "longer state."
        ),
    )
    prepare.add_argument(
        "--skip-translations-check",
        action="store_true",
        help=(
            "Skip syncing translated docs pages against English; a release "
            "shipped this way can carry translations that lag behind English."
        ),
    )
    prepare.add_argument(
        "--plan", required=True, type=Path, help="Where to write the release plan."
    )

    for name, help_text in (
        ("bindings", "Build the peppylib bindings of every platform (macOS ARM64)."),
        ("apptainer", "Build apptainer for this Linux host's architecture."),
    ):
        stage = stages.add_parser(name, help=help_text)
        stage.add_argument(
            "--output-dir",
            required=True,
            type=Path,
            help="Directory to write the provisioned archive to.",
        )

    build = stages.add_parser(
        "build", help="Build one release archive natively on this host."
    )
    build.add_argument("--plan", required=True, type=Path, help="The release plan.")
    build.add_argument(
        "--target",
        required=True,
        choices=RELEASE_TRIPLES,
        help="The release target this host builds.",
    )
    build.add_argument(
        "--provisioned",
        required=True,
        type=Path,
        help="Directory holding the bindings and apptainer archives.",
    )

    hub_check = stages.add_parser(
        "hub-check",
        help="Check every hub of the hub set at its commit with this run's archive.",
    )
    hub_check.add_argument(
        "--hub-set", required=True, type=Path, help="The hub set of the release."
    )
    hub_check.add_argument(
        "--archive",
        required=True,
        type=Path,
        help="The archive of this host's platform, built by this run.",
    )

    publish = stages.add_parser(
        "publish",
        help="Tag honez and the hubs, check the install, and publish the release.",
    )
    publish.add_argument("--plan", required=True, type=Path, help="The release plan.")
    publish.add_argument(
        "--archives",
        required=True,
        type=Path,
        help="Directory holding the archive of every release target.",
    )
    publish.add_argument(
        "--hub-set",
        required=True,
        type=Path,
        help="The hub set of the release: the hub commits publish tags.",
    )

    live_check = stages.add_parser(
        "live-check",
        help="Wait until peppy.bot and docs.peppy.bot serve the published release.",
    )
    live_check.add_argument(
        "--tag",
        required=True,
        type=_release_tag,
        help="Tag of the published release (example: v0.31.2).",
    )

    return parser.parse_args(argv)


def _run_stage(args: argparse.Namespace) -> None:
    match args.stage:
        case "prepare":
            run_prepare(
                release_commit=args.release_commit,
                open_minor_docs_pr=args.minor_docs_pr,
                skip_docs_check=args.skip_docs_check,
                skip_video_check=args.skip_video_check,
                skip_translations_check=args.skip_translations_check,
                plan_path=args.plan,
            )
        case "bindings":
            run_bindings(args.output_dir)
        case "apptainer":
            run_apptainer(args.output_dir)
        case "build":
            run_build(
                plan_path=args.plan,
                target=args.target,
                provisioned_dir=args.provisioned,
            )
        case "hub-check":
            run_hub_check(hub_set_path=args.hub_set, archive=args.archive)
        case "publish":
            run_publish(
                plan_path=args.plan,
                archives_dir=args.archives,
                hub_set_path=args.hub_set,
            )
        case "live-check":
            run_live_check(tag=args.tag)


def main() -> None:
    args = _parse_args()
    run_with_error_handling(lambda: _run_stage(args))
