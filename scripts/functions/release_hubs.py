"""The hubs a peppy release tests, and tags once it publishes.

The hub-set job of .github/workflows/parallel-release.yml records the hub set
of the release with .github/actions/hub-ci-peppy/resolve.py: every hub, each at
the commit of its tag of this release (`peppy-release/<tag>`) where it carries
one, and at the head of its `main` where it does not. The stages read the set
with the parser of resolve.py (see hub_ci.py). Every later stage reads the
commits the set records and never a branch, since `main` can move while the
release runs.

The `publish` stage puts the tag of the release on every hub, at the commit
the set records (`hub_tag_targets`, and release_tags.py), before it publishes
the release.
"""

from __future__ import annotations

from .github import RepoSlug
from .hub_ci import resolve
from .release_tags import TagTarget


def hub_repository(owner: str, hub: resolve.Hub) -> RepoSlug:
    """The repository of *hub* under *owner*, the owner of the release."""
    return RepoSlug(owner=owner, repo=hub.name)


def hub_tag_targets(owner: str, hub_set: resolve.HubSet) -> list[TagTarget]:
    """What the release tags in the hubs of *owner*: every hub of *hub_set*,
    at the commit the set records."""
    return [
        TagTarget(hub_repository(owner, resolved.hub), resolved.commit)
        for resolved in hub_set.hubs
    ]
