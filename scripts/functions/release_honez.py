"""The honez a peppy release is built from, and tags once it publishes.

peppy takes honez, its transport, from the branch `main` of the honez
repository, and its two lockfiles hold one commit of it: the libraries of
every archive of a release are built from that commit, and so is the honezd
the archive bundles. The `prepare` stage reads that commit here and writes it
to the release plan. It stops a release whose lockfiles hold two commits,
whose commit `main` of honez does not hold, or whose tag honez already
carries at another commit.

The `publish` stage puts the tag of the release, `peppy-release/<tag>`, on
that commit of honez, with the tags of the hubs (release_tags.py). A release
build of peppy gives each Rust node that tag in place of the branch
(crates/generator-internal/src/generator/rust/honez_source.rs), so a node of
a release builds with the honez of its peppy however far `main` went since.
The tag is also where the Peppy Platform reads the honez of a release.

The lockfiles and the rule of a merged commit are those of the CI of peppy
(.github/actions/honez-source/honez_source.py), a script of the standard
library alone, which this module loads from its path as `honez_source`.
"""

from __future__ import annotations

import json
from pathlib import Path

import httpx

from .cli import ReleaseError, console
from .github import RepoSlug, github_api
from .hub_ci import ACTIONS_DIR, load_script, resolve
from .release_tags import TagTarget, read_ref_commit, read_release_tag_commit

honez_source = load_script(
    "honez_source", ACTIONS_DIR / "honez-source" / "honez_source.py"
)


def honez_repository(owner: str) -> RepoSlug:
    """The honez repository under *owner*, the owner of the release."""
    return RepoSlug(owner=owner, repo=honez_source.HONEZ.name)


def honez_tag_target(owner: str, commit: str) -> TagTarget:
    """What the release tags in the honez of *owner*: *commit*, the one the
    release is built from."""
    return TagTarget(honez_repository(owner), commit)


def _holds(
    client: httpx.Client, repository: RepoSlug, commit: str, ancestor: str
) -> bool:
    """Whether *commit* of *repository* holds *ancestor*: whether *ancestor*
    has no commit that *commit* lacks."""
    url = f"{repository.api_url}/compare/{ancestor}...{commit}"
    comparison = github_api(client, "GET", url, none_on_404=True)
    # GitHub knows no such commit, or no history that the two share.
    if comparison is None:
        return False
    behind_by = comparison.get("behind_by") if isinstance(comparison, dict) else None
    if not isinstance(behind_by, int) or isinstance(behind_by, bool):
        raise ReleaseError(
            f"unexpected GitHub API response for GET {url} (expected an object "
            f"with `behind_by`): {json.dumps(comparison)[:500]}"
        )
    return behind_by == 0


def read_merged_honez(client: httpx.Client, owner: str, repo_root: Path) -> str:
    """The commit of honez that the lockfiles of the checkout at *repo_root*
    hold, the one the release is built from. It stops a release whose
    lockfiles do not hold one commit of the branch `main` of honez, or hold
    one that `main` of the honez of *owner* does not hold."""
    repository = honez_repository(owner)
    main = f"heads/{honez_source.HONEZ.integration_branch}"
    try:
        commit = honez_source.agreed_honez_commit(
            honez_source.read_lockfiles(repo_root)
        )
        honez_source.require_merged(
            commit,
            read_ref_commit(client, repository, main),
            lambda head, ancestor: _holds(client, repository, head, ancestor),
        )
    except honez_source.HonezSourceError as e:
        raise ReleaseError(str(e)) from e
    console.print(f"This release is built from honez at [bold]{commit}[/bold].")
    return commit


def require_no_honez_tag_elsewhere(
    client: httpx.Client, owner: str, commit: str, tag: str
) -> None:
    """Stop when the honez of *owner* carries the tag of the release *tag* at
    another commit than *commit*, the one the release is built from.

    An earlier run of the same version that stopped after it tagged honez
    leaves the tag. At *commit*, this run publishes with it. At another
    commit, the release would give its nodes a tag that names a honez it is
    not built from.
    """
    repository = honez_repository(owner)
    tagged = read_release_tag_commit(client, repository, tag)
    if tagged in (None, commit):
        return
    raise ReleaseError(
        f"{repository.repo} already carries {resolve.hub_release_tag(tag)} at "
        f"{tagged}, and the lockfiles of this release hold {commit}. An "
        f"earlier run of {tag} tagged the honez it was built from, and nobody "
        f"moves or deletes a tag of a release: {tag} is built from the commit "
        f"its tag names. Make the lockfiles hold that commit again (`cargo "
        f"update -p honez --precise {tagged}` in each of the two workspaces), "
        f"then start a new run."
    )
