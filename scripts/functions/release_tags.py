"""The tag a peppy release puts on what it tested.

A release of peppy `<tag>` puts the tag `peppy-release/<tag>` (`hub_release_tag`
of resolve.py) on the commit it tested in each repository that a peppy of that
version reads at that tag: every hub of its hub set (release_hubs.py), and
honez (release_honez.py). The `publish` stage puts the tags here, before it
publishes the release. No tag of a release is ever moved or deleted.
"""

from __future__ import annotations

import json
from collections.abc import Sequence
from dataclasses import dataclass
from typing import Any

import httpx

from .cli import ReleaseError, console
from .github import RepoSlug, github_api
from .hub_ci import resolve


@dataclass(frozen=True)
class TagTarget:
    """The commit of a repository that a release tested, and tags."""

    repository: RepoSlug
    commit: str


@dataclass(frozen=True)
class _GitObject:
    type: str
    sha: str


def _parse_git_object(response: Any, what: str) -> _GitObject:
    """The object a ref or an annotated tag names, from the GitHub API."""
    git_object = response.get("object") if isinstance(response, dict) else None
    if (
        not isinstance(git_object, dict)
        or not isinstance(git_object.get("type"), str)
        or not isinstance(git_object.get("sha"), str)
    ):
        raise ReleaseError(
            f"unexpected GitHub API response for {what} (expected an object with "
            f"a type and a sha): {json.dumps(response)[:500]}"
        )
    return _GitObject(type=git_object["type"], sha=git_object["sha"])


def read_ref_commit(client: httpx.Client, repository: RepoSlug, ref: str) -> str | None:
    """The commit that *ref* names in *repository*, or None when the
    repository has no such ref. *ref* is a tag, `tags/<name>`, or a branch,
    `heads/<name>`.

    An annotated tag names a tag object, which names the commit, so the tag is
    followed down to its commit.
    """
    what = f"the ref {ref} of {repository.repo}"
    response = github_api(
        client,
        "GET",
        f"{repository.api_url}/git/ref/{ref}",
        none_on_404=True,
    )
    if response is None:
        return None
    git_object = _parse_git_object(response, what)
    while git_object.type == "tag":
        tag_object = github_api(
            client, "GET", f"{repository.api_url}/git/tags/{git_object.sha}"
        )
        git_object = _parse_git_object(tag_object, what)
    if git_object.type != "commit":
        raise ReleaseError(
            f"{what} names a {git_object.type} ({git_object.sha}), not a commit"
        )
    return git_object.sha


def read_release_tag_commit(
    client: httpx.Client, repository: RepoSlug, tag: str
) -> str | None:
    """The commit that the tag of the release *tag* names in *repository*, or
    None when the repository does not carry it."""
    return read_ref_commit(client, repository, f"tags/{resolve.hub_release_tag(tag)}")


def _create_release_tag(client: httpx.Client, target: TagTarget, tag: str) -> None:
    """Create the annotated tag of the release *tag* at *target*."""
    release_tag = resolve.hub_release_tag(tag)
    repository = target.repository
    tag_object = github_api(
        client,
        "POST",
        f"{repository.api_url}/git/tags",
        json_data={
            "tag": release_tag,
            "message": f"Released with peppy {tag}",
            "object": target.commit,
            "type": "commit",
        },
    )
    sha = tag_object.get("sha") if isinstance(tag_object, dict) else None
    if not isinstance(sha, str):
        raise ReleaseError(
            f"unexpected GitHub API response for the new tag {release_tag} of "
            f"{repository.repo} (expected its sha): {json.dumps(tag_object)[:500]}"
        )
    github_api(
        client,
        "POST",
        f"{repository.api_url}/git/refs",
        json_data={"ref": f"refs/tags/{release_tag}", "sha": sha},
    )


def _tagged_elsewhere_message(tag: str, misplaced: list[tuple[TagTarget, str]]) -> str:
    lines = "\n".join(
        f"  {target.repository.repo}: tagged at {tagged[:12]}, tested at "
        f"{target.commit[:12]}"
        for target, tagged in misplaced
    )
    return (
        f"{resolve.hub_release_tag(tag)} already names another commit than the "
        f"one this run tested in these repositories:\n{lines}\n"
        f"This publish tagged no repository and publishes nothing. Nobody moves "
        f"or deletes a tag of a release, so a new run of {tag} starts from the "
        f"commit each tag names: it tests a hub at that commit, and it stops "
        f"while the lockfiles of peppy hold another commit of honez. If a "
        f"tagged commit fails the checks, release the next patch number "
        f"instead."
    )


def tag_release(client: httpx.Client, targets: Sequence[TagTarget], tag: str) -> None:
    """Put the tag of the release *tag* on the commit of each of *targets*.

    A repository that already carries the tag at that commit keeps it: an
    earlier attempt of this publish, or an earlier run of the same version,
    tagged it. A repository that carries it at another commit stops the
    release, and every repository is read before any is tagged, so that stop
    leaves each one as it was. No tag is ever moved or deleted.
    """
    release_tag = resolve.hub_release_tag(tag)
    console.print(f"Reading the tag {release_tag} of every repository it goes on...")
    tagged = {
        target: read_release_tag_commit(client, target.repository, tag)
        for target in targets
    }
    misplaced = [
        (target, commit)
        for target, commit in tagged.items()
        if commit not in (None, target.commit)
    ]
    if misplaced:
        raise ReleaseError(_tagged_elsewhere_message(tag, misplaced))

    for target in targets:
        name = target.repository.repo
        at_commit = f"{release_tag} at {target.commit[:12]}"
        if tagged[target] == target.commit:
            console.print(f"{name} already carries {at_commit}; it stays.")
            continue
        _create_release_tag(client, target, tag)
        console.print(f"Tagged {name} {at_commit}.")
