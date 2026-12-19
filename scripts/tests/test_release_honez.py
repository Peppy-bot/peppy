"""Tests for functions.release_honez.

The GitHub API is a respx stand-in, so no case touches the network, and the
lockfiles are those of a checkout in a temporary directory. The lockfiles, and
the rule of a merged commit, are honez_source.py's, whose tests
(.github/actions/honez-source/test_honez_source.py) run on every change. The
tag steps of a whole publish, honez among them, are in
test_parallel_release.py.
"""

from __future__ import annotations

from pathlib import Path

import httpx
import pytest
import respx

from functions.cli import ReleaseError
from functions.github import RepoSlug
from functions.release_honez import (
    honez_source,
    honez_tag_target,
    read_merged_honez,
    require_no_honez_tag_elsewhere,
)
from functions.release_tags import TagTarget

from .helpers import unwrapped

OWNER = "test-owner"
HONEZ = RepoSlug(OWNER, "honez")
API = HONEZ.api_url
TAG = "v0.3.0"
RELEASE_TAG = f"peppy-release/{TAG}"

LOCKED = "1" * 40
MAIN_HEAD = "2" * 40
OTHER = "3" * 40


def _lockfile(commit: str = LOCKED, reference: str = "branch=main") -> str:
    return (
        "version = 4\n\n"
        '[[package]]\nname = "honez"\nversion = "1.10.2"\n'
        f'source = "git+https://github.com/Peppy-bot/honez?{reference}#{commit}"\n'
    )


@pytest.fixture
def checkout(tmp_path: Path) -> Path:
    """A checkout of peppy whose two lockfiles hold LOCKED."""
    (tmp_path / "peppy-shared").mkdir()
    for path in honez_source.LOCKFILES:
        (tmp_path / path).write_text(_lockfile())
    return tmp_path


def _main_at(mock_api: respx.MockRouter, commit: str | None = MAIN_HEAD) -> None:
    """The branch `main` of honez at *commit*, or no such branch."""
    response = (
        httpx.Response(404, json={"message": "Not Found"})
        if commit is None
        else httpx.Response(200, json={"object": {"type": "commit", "sha": commit}})
    )
    mock_api.get(f"{API}/git/ref/heads/main").mock(return_value=response)


def _main_is_behind(
    mock_api: respx.MockRouter, behind_by: object, commit: str = LOCKED
) -> respx.Route:
    """How many commits of *commit* `main` of honez lacks."""
    return mock_api.get(f"{API}/compare/{commit}...{MAIN_HEAD}").mock(
        return_value=httpx.Response(200, json={"behind_by": behind_by})
    )


def _tag_at(mock_api: respx.MockRouter, commit: str | None) -> None:
    """The tag of the release in honez at *commit*, or no such tag."""
    response = (
        httpx.Response(404, json={"message": "Not Found"})
        if commit is None
        else httpx.Response(200, json={"object": {"type": "commit", "sha": commit}})
    )
    mock_api.get(f"{API}/git/ref/tags/{RELEASE_TAG}").mock(return_value=response)


# --- the commit a release is built from ---


def test_the_release_is_built_from_the_commit_its_lockfiles_hold(
    mock_api: respx.MockRouter, github_client: httpx.Client, checkout: Path
) -> None:
    _main_at(mock_api)
    compared = _main_is_behind(mock_api, 0)

    assert read_merged_honez(github_client, OWNER, checkout) == LOCKED
    assert compared.called


def test_lockfiles_that_hold_two_commits_stop_the_release(
    mock_api: respx.MockRouter, github_client: httpx.Client, checkout: Path
) -> None:
    (checkout / "peppy-shared/Cargo.lock").write_text(_lockfile(OTHER))

    with pytest.raises(ReleaseError, match="the lockfiles must hold one commit"):
        read_merged_honez(github_client, OWNER, checkout)

    assert not mock_api.calls


def test_a_lockfile_that_takes_honez_from_a_tag_stops_the_release(
    mock_api: respx.MockRouter, github_client: httpx.Client, checkout: Path
) -> None:
    (checkout / "Cargo.lock").write_text(_lockfile(reference="tag=1.10.2-5"))

    with pytest.raises(ReleaseError, match="must take Peppy-bot/honez from"):
        read_merged_honez(github_client, OWNER, checkout)

    assert not mock_api.calls


def test_a_commit_that_main_of_honez_does_not_hold_stops_the_release(
    mock_api: respx.MockRouter, github_client: httpx.Client, checkout: Path
) -> None:
    _main_at(mock_api)
    _main_is_behind(mock_api, 2)

    with pytest.raises(ReleaseError) as excinfo:
        read_merged_honez(github_client, OWNER, checkout)

    assert (
        f"the lockfiles hold the commit {LOCKED} of Peppy-bot/honez, which its "
        "branch `main` does not hold"
    ) in unwrapped(str(excinfo.value))


def test_a_commit_that_github_does_not_know_stops_the_release(
    mock_api: respx.MockRouter, github_client: httpx.Client, checkout: Path
) -> None:
    _main_at(mock_api)
    mock_api.get(f"{API}/compare/{LOCKED}...{MAIN_HEAD}").mock(
        return_value=httpx.Response(404, json={"message": "Not Found"})
    )

    with pytest.raises(ReleaseError, match="does not hold"):
        read_merged_honez(github_client, OWNER, checkout)


def test_a_honez_without_a_branch_main_stops_the_release(
    mock_api: respx.MockRouter, github_client: httpx.Client, checkout: Path
) -> None:
    _main_at(mock_api, None)

    with pytest.raises(ReleaseError, match="does not hold"):
        read_merged_honez(github_client, OWNER, checkout)


@pytest.mark.parametrize("behind_by", [None, "0", True])
def test_a_malformed_comparison_is_refused(
    mock_api: respx.MockRouter,
    github_client: httpx.Client,
    checkout: Path,
    behind_by: object,
) -> None:
    _main_at(mock_api)
    _main_is_behind(mock_api, behind_by)

    with pytest.raises(ReleaseError, match="expected an object with `behind_by`"):
        read_merged_honez(github_client, OWNER, checkout)


# --- the tag of the release ---


def test_the_release_tags_honez_at_the_commit_it_is_built_from() -> None:
    assert honez_tag_target(OWNER, LOCKED) == TagTarget(HONEZ, LOCKED)


@pytest.mark.parametrize("tagged", [None, LOCKED])
def test_a_honez_without_the_tag_or_with_it_at_the_commit_passes(
    mock_api: respx.MockRouter, github_client: httpx.Client, tagged: str | None
) -> None:
    # No tag yet, or the tag of an earlier run of the same version.
    _tag_at(mock_api, tagged)

    require_no_honez_tag_elsewhere(github_client, OWNER, LOCKED, TAG)


def test_a_honez_with_the_tag_at_another_commit_stops_the_release(
    mock_api: respx.MockRouter, github_client: httpx.Client
) -> None:
    _tag_at(mock_api, OTHER)

    with pytest.raises(ReleaseError) as excinfo:
        require_no_honez_tag_elsewhere(github_client, OWNER, LOCKED, TAG)

    message = unwrapped(str(excinfo.value))
    assert (
        f"honez already carries {RELEASE_TAG} at {OTHER}, and the lockfiles of "
        f"this release hold {LOCKED}."
    ) in message
    assert f"`cargo update -p honez --precise {OTHER}`" in message
