#!/usr/bin/env python3
"""Pick the peppy build and the hub commits a hub's CI job runs against.

A change that spans several repositories lands as pull requests that share one
head branch name, the set name. A hub's CI job tests its own checkout with the
other hubs (its siblings) at the head of their branch of that name where they
have one, and at the head of `main` where they do not. The peppy it runs is
the latest release or a peppy dev build (PEPPY_BUILD_POLICY). A set can span
honez too, which is no hub: the CI of peppy builds peppy's branch of the set
with the head of honez's branch of the set, and records that commit, so the
dev build of that branch brings the honez of the set to the job, in the
daemon and the honezd that it bundles.

Run without arguments, as the action runs it, the script installs that peppy
(unpacked whole under RUNNER_TEMP, its `bin` on the job's PATH), gives the job
a PEPPY_HOME, and writes the repositories.json5 the daemon reads there, before
any daemon starts. It reports the set to the job summary and to the action's
`set` output, and writes it to the set record the action uploads, which the
merge-set bot (.github/merge-set/merge_set.py) reads to tell whether a run of
a hub pull request tested the current head of every branch of its set, or a
commit that differs from that head by a clean merge of its base alone.

A public hub's job reads the public hubs alone, so it needs no credential, as
a pull request from a fork has none, and it stops when it is given one. A
private hub's job reads every hub. The action gives it a token that reads the
private hubs over https (PRIVATE_HUBS_TOKEN), which the script takes out of
its environment as it reads it: `git` alone gets it, to read their branch
heads and to fetch each private sibling at its commit of the set into a
repository under RUNNER_TEMP. The daemon reads that repository through a
`file://` URL, so no credential reaches the daemon, its configuration or its
caches.

With the action's `wait-only` input, the script instead waits until the peppy
dev build that the job would install is uploaded, and installs nothing. Thus a
small job can wait for the build, and the jobs that install peppy can start
after that job. The build is not ready while its peppy CI run is in progress:
a push to peppy and a push to a hub at the same time start the CI of both. Nor
is the build of peppy's branch of the set ready while honez's branch of the
set is not where the run of the build found it: a re-run of that run builds
with the new head of honez.

The peppy release (.github/workflows/parallel-release.yml) runs its
subcommand `release-set --tag <version> --output <file>`, which records the
set of hub commits the release tests and then tags: each hub at the commit of
its tag of the version, `peppy-release/<version>`, where it carries it, and at
the head of `main` where it does not. The step's `hubs` output names the hubs
of that set. The release scripts (scripts/functions/hub_ci.py) load this
module for everything else they know of the hubs: the hub list, the parser of
a release set, the hub tag of a release, the grammar of a release version,
the token that reads the private hubs, their staged repositories, and the
checks of a hub at its commit.

The decisions are pure functions of their inputs (the event, the refs
`git ls-remote` reports, the REST responses), tested in test_resolve.py. The
I/O around them is kept thin: `git`, `urllib`, `tar` and the files the runner
reads its outputs from. Standard library only: it runs on the runner's python3.
"""

from __future__ import annotations

import argparse
import base64
import http.client
import io
import json
import os
import re
import shutil
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from datetime import datetime
from enum import Enum
from http import HTTPStatus
from pathlib import Path


class ResolveError(Exception):
    """A reason this job cannot run, worded for the job's log."""


class TransientError(ResolveError):
    """A request that failed for a cause that can pass: a server error of
    GitHub, or a failure of the network. The wait for the dev build looks again after
    it. Every other step stops on it, as on any ResolveError."""


# The hubs --------------------------------------------------------------------

ORGANISATION = "Peppy-bot"


class Visibility(Enum):
    PUBLIC = "public"
    PRIVATE = "private"


@dataclass(frozen=True)
class Hub:
    name: str
    # The id of the hub's entry in repositories.json5.
    repository_id: int
    visibility: Visibility
    # What `peppy repo index <checkout> --check` takes on top for this hub, as
    # the hub's own CI checks its index.
    index_arguments: tuple[str, ...] = ()

    @property
    def repository(self) -> str:
        return f"{ORGANISATION}/{self.name}"

    @property
    def clone_url(self) -> str:
        """Where `git` reads the hub at GitHub, over https. A public hub
        answers every reader, the daemon among them. A private hub answers a
        reader that sends a token of the private hubs (see
        authorized_git_environment)."""
        return f"https://github.com/{self.repository}.git"


# What the index check of a hub of MCP exposures takes on top: it resolves
# every exposure against the contracts it names, which needs a daemon whose
# caches hold the contract hubs.
MCP_EXPOSURE_INDEX_ARGUMENTS = ("--validate-mcp-exposures",)

# Every hub, the one list of them, by repository id. The public ones are the
# defaults peppy bundles (crates/core-node-internal/assets/default_repositories.json5,
# which test_resolve.py holds this list to). The private ones are the
# collections of the organisation, in the reserved id band: each has the id of
# the public hub of its kind plus 1000.
HUBS = (
    Hub("nodes-hub", 1000, Visibility.PUBLIC),
    Hub("launchers-hub", 1001, Visibility.PUBLIC),
    Hub("contracts-hub", 1002, Visibility.PUBLIC),
    Hub(
        "mcp-hub",
        1003,
        Visibility.PUBLIC,
        index_arguments=MCP_EXPOSURE_INDEX_ARGUMENTS,
    ),
    Hub("pairings-hub", 1004, Visibility.PUBLIC),
    Hub("private-nodes-hub", 2000, Visibility.PRIVATE),
    Hub("private-launchers-hub", 2001, Visibility.PRIVATE),
    Hub("private-contracts-hub", 2002, Visibility.PRIVATE),
    Hub(
        "private-mcp-hub",
        2003,
        Visibility.PRIVATE,
        index_arguments=MCP_EXPOSURE_INDEX_ARGUMENTS,
    ),
    Hub("private-pairings-hub", 2004, Visibility.PRIVATE),
)
HUBS_BY_NAME = {hub.name: hub for hub in HUBS}
PRIVATE_HUBS = tuple(hub for hub in HUBS if hub.visibility is Visibility.PRIVATE)

# The branch every hub publishes from, and so the one a sibling hub falls back
# to when it has no branch of the set.
HUB_MAIN_BRANCH = "main"

# The token of the private hubs -------------------------------------------------


@dataclass(frozen=True, repr=False)
class PrivateHubsToken:
    """A token that reads the private hubs over https: an installation token
    of the GitHub App that is installed on the private hubs alone and can only
    read their contents. It lasts an hour."""

    value: str

    def __repr__(self) -> str:
        # A log or a traceback that shows a value holding the token never
        # shows the token.
        return "PrivateHubsToken(<hidden>)"


# The variable the token reaches this script in. The action and the release
# workflow set it for the steps that read the hubs.
PRIVATE_HUBS_TOKEN_VARIABLE = "PRIVATE_HUBS_TOKEN"


def parse_private_hubs_token(text: str) -> PrivateHubsToken | None:
    """The token `text` holds. An empty text holds none: no token was made
    for the job."""
    token = text.strip()
    return PrivateHubsToken(token) if token else None


def take_private_hubs_token() -> PrivateHubsToken | None:
    """The token the environment of this process holds, if any, taken out of
    that environment. So no process that this one starts inherits the token:
    no peppy command, no daemon, and no git command that reads a public hub.
    A git command that reads a private hub gets the token for that one read
    (authorized_git_environment)."""
    return parse_private_hubs_token(os.environ.pop(PRIVATE_HUBS_TOKEN_VARIABLE, ""))


def require_private_hubs_token(
    token: PrivateHubsToken | None, reader: str
) -> PrivateHubsToken:
    """The token `reader` reads the private hubs with. A reader without one
    stops."""
    if token is not None:
        return token
    names = ", ".join(hub.name for hub in PRIVATE_HUBS)
    raise ResolveError(
        f"{reader} needs a token that reads the private hubs ({names}), and "
        f"{PRIVATE_HUBS_TOKEN_VARIABLE} is empty. The hub-ci-peppy action makes "
        "the token from its `private-hubs-client-id` and "
        "`private-hubs-private-key` inputs, and the peppy release makes it from "
        "the secrets of its `release` environment."
    )


def release_private_hubs_token() -> PrivateHubsToken:
    """The token a stage of the peppy release reads the private hubs with,
    which the release workflow gives it. A stage without it stops, before it
    reads any hub."""
    return require_private_hubs_token(take_private_hubs_token(), "The peppy release")


# The peppy builds ------------------------------------------------------------


class PeppyBuildPolicy(Enum):
    """Which peppy a job installs."""

    # The archive peppy.bot serves as the latest release.
    LATEST_RELEASE = "latest release"
    # The dev build of peppy's branch of the set when peppy has one, else the
    # dev build of the head of `dev`.
    DEV_BUILDS = "dev builds"


PEPPY_BUILD_POLICY = PeppyBuildPolicy.DEV_BUILDS


class PeppyBuildKind(Enum):
    """The peppy a job installs, spelled as the `set` output spells it."""

    LATEST_RELEASE = "latest-release"
    DEV_BUILD = "dev-build"


PEPPY_REPOSITORY = f"{ORGANISATION}/peppy"
PEPPY_CLONE_URL = f"https://github.com/{PEPPY_REPOSITORY}.git"
PEPPY_DEV_BRANCH = "dev"
# honez, the transport that peppy builds on: a public repository that is no
# hub, and that a set can span.
HONEZ_REPOSITORY = f"{ORGANISATION}/honez"
HONEZ_CLONE_URL = f"https://github.com/{HONEZ_REPOSITORY}.git"
HONEZ_MAIN_BRANCH = "main"
# The integration branches of the hubs, of honez and of peppy. A pull request
# from one of them is not part of a set.
BRANCHES_WITHOUT_SET_NAME = frozenset(
    {HUB_MAIN_BRANCH, HONEZ_MAIN_BRANCH, PEPPY_DEV_BRANCH}
)
# The workflow whose install-archive job builds and uploads the dev build of
# every pull request and of every push to `dev`.
PEPPY_CI_WORKFLOW = "tests.yml"
# The dev build exists for x86_64 alone: install-archive builds on an x86_64
# runner.
DEV_BUILD_ARTIFACT = "peppy-dev-x86_64-unknown-linux-gnu"
# A job that waits for the dev build (the `wait-only` input) looks for it
# again DEV_BUILD_POLL_SECONDS after each look, and stops after
# DEV_BUILD_WAIT_SECONDS. Most peppy CI runs upload it 7 to 12 minutes after
# the push. A look reads the peppy refs with git and makes two GitHub API
# requests, both conditional (see GitHubReader): a request whose answer did
# not change since the last look does not count against the rate limit of
# the job token, 1,000 requests per hour for each repository. Thus a wait
# uses requests only for the changes of the peppy run.
DEV_BUILD_POLL_SECONDS = 20
DEV_BUILD_WAIT_SECONDS = 20 * 60

GITHUB_API = "https://api.github.com"
USER_AGENT = "peppy-hub-ci"
API_TIMEOUT_SECONDS = 30
DOWNLOAD_TIMEOUT_SECONDS = 300

COMMIT_PATTERN = re.compile(r"[0-9a-f]{40}")


def parse_github_time(text: str) -> datetime:
    """A time as the REST API spells it, `2026-10-28T08:13:47Z`."""
    return datetime.strptime(text, "%Y-%m-%dT%H:%M:%S%z")


class Arch(Enum):
    X86_64 = "x86_64"
    AARCH64 = "aarch64"

    @property
    def triple(self) -> str:
        return f"{self.value}-unknown-linux-gnu"

    @property
    def archive_name(self) -> str:
        """The file name of peppy's archive for this architecture, in a
        release, on peppy.bot and inside every artifact that carries one."""
        return f"peppy-{self.triple}.tgz"


# `uname -m` as each architecture spells it.
MACHINE_ARCHES = {
    "x86_64": Arch.X86_64,
    "amd64": Arch.X86_64,
    "aarch64": Arch.AARCH64,
    "arm64": Arch.AARCH64,
}


def latest_release_url(arch: Arch) -> str:
    return f"https://peppy.bot/latest/{arch.archive_name}"


# The event -------------------------------------------------------------------


@dataclass(frozen=True)
class Trigger:
    """What started the job, as far as the set is concerned."""

    set_name: str | None
    from_fork: bool
    # Why the job has the set name it has, for the job summary.
    explanation: str


def parse_trigger(event_name: str, payload: Mapping) -> Trigger:
    """The set name of an event: the head branch of a pull request.

    A push, a pull request from a fork, a pull request from an integration
    branch and every other event have none.
    """
    if event_name != "pull_request":
        return Trigger(None, False, f"this run is a `{event_name}`")
    try:
        head = payload["pull_request"]["head"]
        head_branch = head["ref"]
        # A fork deleted since the pull request opened has no repository.
        head_repository = (head.get("repo") or {}).get("full_name")
        base_repository = payload["pull_request"]["base"]["repo"]["full_name"]
    except (KeyError, TypeError) as error:
        raise ResolveError(f"the pull_request event lacks {error}") from error
    if head_repository != base_repository:
        return Trigger(None, True, "this pull request comes from a fork")
    if head_branch in BRANCHES_WITHOUT_SET_NAME:
        return Trigger(None, False, f"this pull request comes from `{head_branch}`")
    return Trigger(head_branch, False, "the head branch of this pull request")


# The hubs of the set ---------------------------------------------------------


class HubOrigin(Enum):
    """Where the commit of a hub in the set comes from."""

    CHECKOUT = "this checkout, the hub under test"
    SET_BRANCH = "its branch of the set"
    MAIN = "main"
    RELEASE_SET = "the release set"
    RELEASE_TAG = "its tag of this peppy release"


# The ref the set records for the hub under test.
CHECKOUT_REF = "checkout"


@dataclass(frozen=True)
class ResolvedHub:
    hub: Hub
    origin: HubOrigin
    # The branch, the ref a release set records, or CHECKOUT_REF.
    ref: str
    commit: str


@dataclass(frozen=True)
class HubSet:
    name: str | None
    # Ordered by repository id.
    hubs: tuple[ResolvedHub, ...]
    # What the job summary says about hubs left out of the set.
    notes: tuple[str, ...]


def hub_under_test(repository: str) -> Hub:
    """The hub whose CI runs, named by GITHUB_REPOSITORY."""
    for hub in HUBS:
        if hub.repository.casefold() == repository.casefold():
            return hub
    names = ", ".join(hub.repository for hub in HUBS)
    raise ResolveError(
        f"`{repository}` is not one of the hubs this action serves: {names}"
    )


def sibling_hubs(under_test: Hub) -> list[Hub]:
    """The hubs a job reads next to the hub under test, by repository id.

    The job of a public hub reads the public hubs alone: it holds no
    credential, and nothing of a private hub reaches its log, its summary,
    its artifacts or its caches. The job of a private hub reads every hub.
    """
    return [
        hub
        for hub in HUBS
        if hub is not under_test
        and (
            hub.visibility is Visibility.PUBLIC
            or under_test.visibility is Visibility.PRIVATE
        )
    ]


def branches_to_look_up(fallback: str, set_name: str | None) -> list[str]:
    """The branches whose heads decide a repository's commit in the set."""
    return [fallback] if set_name is None else [fallback, set_name]


def parse_ls_remote(output: str) -> dict[str, str]:
    """Branch name to head commit, from the output of `git ls-remote`.

    `git ls-remote` matches its patterns against the tail of a ref, so a
    pattern `refs/heads/main` also matches a branch named `x/refs/heads/main`.
    Keying the result by the exact branch name makes every lookup exact.
    """
    heads = {}
    for line in output.splitlines():
        commit, _, ref = line.partition("\t")
        if ref.startswith("refs/heads/"):
            heads[ref.removeprefix("refs/heads/")] = commit
    return heads


def checkout_hub(hub: Hub, commit: str) -> ResolvedHub:
    return ResolvedHub(hub, HubOrigin.CHECKOUT, CHECKOUT_REF, commit)


def choose_sibling(
    hub: Hub, set_name: str | None, heads: Mapping[str, str]
) -> ResolvedHub:
    """A sibling at its branch of the set when it has one, else at `main`."""
    if set_name is not None and set_name in heads:
        return ResolvedHub(hub, HubOrigin.SET_BRANCH, set_name, heads[set_name])
    if HUB_MAIN_BRANCH not in heads:
        raise ResolveError(f"{hub.name} has no branch `{HUB_MAIN_BRANCH}`")
    return ResolvedHub(hub, HubOrigin.MAIN, HUB_MAIN_BRANCH, heads[HUB_MAIN_BRANCH])


def private_hubs_notes(under_test: Hub, set_name: str | None) -> tuple[str, ...]:
    """What the job summary of a public hub says about the private hubs, which
    its set leaves out. The set of a private hub leaves none out."""
    if under_test.visibility is Visibility.PRIVATE:
        return ()
    names = ", ".join(hub.name for hub in PRIVATE_HUBS)
    note = (
        f"The job of a public hub reads the public hubs alone: {names} are "
        "left out of this run."
    )
    if set_name is None:
        return (note,)
    return (
        f"{note} A branch `{set_name}` of one of them, if any, is not part of "
        "this run.",
    )


def choose_hubs_by_branch(
    under_test: Hub,
    checkout_commit: str,
    set_name: str | None,
    heads_by_hub: Mapping[Hub, Mapping[str, str]],
) -> HubSet:
    """The set of a job.

    `heads_by_hub` holds the branch heads of every sibling hub.
    """
    siblings = [
        choose_sibling(hub, set_name, heads_by_hub[hub])
        for hub in sibling_hubs(under_test)
    ]
    return HubSet(
        name=set_name,
        hubs=ordered([checkout_hub(under_test, checkout_commit), *siblings]),
        notes=private_hubs_notes(under_test, set_name),
    )


def ordered(hubs: Sequence[ResolvedHub]) -> tuple[ResolvedHub, ...]:
    return tuple(sorted(hubs, key=lambda resolved: resolved.hub.repository_id))


# The release set -------------------------------------------------------------

# A peppy release tags, in every hub, the commit it tested, and a release build
# of peppy `v0.31.2` reads the tag `peppy-release/v0.31.2` of each hub it
# bundles (PEPPY_RELEASE_TAG_PREFIX in
# peppy-shared/core-node-api/src/encoding/repo/git_ref.rs, which
# test_resolve.py holds this prefix to).
HUB_RELEASE_TAG_PREFIX = "peppy-release/"

# The one form of version a peppy release publishes and a peppy binary reads
# hub tags for (`PeppyBuild::from_git_tag` in peppy-shared/core-node-api):
# v<MAJOR>.<MINOR>.<PATCH>, with digits only in each part.
RELEASE_VERSION_PATTERN = re.compile(r"v[0-9]+\.[0-9]+\.[0-9]+")


def parse_release_version(text: str) -> str:
    """The release version `text` names, surrounding whitespace dropped."""
    version = text.strip()
    if not RELEASE_VERSION_PATTERN.fullmatch(version):
        raise ResolveError(
            f"`{text}` is not a peppy release version: a release is "
            "v<MAJOR>.<MINOR>.<PATCH>, with digits only in each part (example "
            "v0.31.2). Every published peppy binary reads the hub tags "
            f"{HUB_RELEASE_TAG_PREFIX}<its version>, and a binary of any other "
            "version reads the hubs' main instead of what the release tested."
        )
    return version


def hub_release_tag(version: str) -> str:
    """The tag a peppy release of `version` puts on each hub it tested."""
    return f"{HUB_RELEASE_TAG_PREFIX}{version}"


@dataclass(frozen=True)
class HubRefs:
    """What `git ls-remote` reports of a hub: its branch heads, and its tags,
    each at the commit it names."""

    heads: Mapping[str, str]
    tags: Mapping[str, str]


def release_ref_patterns(version: str) -> list[str]:
    """The refs of a hub the release set is chosen from.

    An annotated tag is an object of its own. `git ls-remote` reports the
    commit it names on a second line, the tag's name followed by `^{}`, and
    only for a pattern that names that line.
    """
    tag_ref = f"refs/tags/{hub_release_tag(version)}"
    return [f"refs/heads/{HUB_MAIN_BRANCH}", tag_ref, f"{tag_ref}^{{}}"]


def parse_ls_remote_tags(output: str) -> dict[str, str]:
    """Tag name to the commit the tag names, from the output of `git ls-remote`.

    A lightweight tag names its commit on its own line; an annotated tag names
    its tag object there, and the commit on its `^{}` line. As in
    `parse_ls_remote`, every tag is keyed by its exact name.
    """
    direct, peeled = {}, {}
    for line in output.splitlines():
        commit, _, ref = line.partition("\t")
        if not ref.startswith("refs/tags/"):
            continue
        name = ref.removeprefix("refs/tags/")
        if name.endswith("^{}"):
            peeled[name.removesuffix("^{}")] = commit
        else:
            direct[name] = commit
    return {name: peeled.get(name, commit) for name, commit in direct.items()}


def choose_release_hub(hub: Hub, version: str, refs: HubRefs) -> ResolvedHub:
    """A hub at the commit of its tag of this release when it carries it, else
    at the head of `main`."""
    tag = hub_release_tag(version)
    if tag in refs.tags:
        return ResolvedHub(hub, HubOrigin.RELEASE_TAG, tag, refs.tags[tag])
    if HUB_MAIN_BRANCH not in refs.heads:
        raise ResolveError(
            f"{hub.name} carries no tag `{tag}` and has no branch `{HUB_MAIN_BRANCH}`"
        )
    return ResolvedHub(
        hub, HubOrigin.MAIN, HUB_MAIN_BRANCH, refs.heads[HUB_MAIN_BRANCH]
    )


def tagged_hubs(hubs: Sequence[ResolvedHub]) -> list[ResolvedHub]:
    """The hubs that are at their tag of the release."""
    return [resolved for resolved in hubs if resolved.origin is HubOrigin.RELEASE_TAG]


def release_tag_note(version: str, tagged: Sequence[ResolvedHub]) -> str:
    """Why the hubs that already carry the tag of `version` are tested where it
    is, and what to do when they fail."""
    names = ", ".join(resolved.hub.name for resolved in tagged)
    verb = "carries" if len(tagged) == 1 else "carry"
    return (
        f"{names} already {verb} `{hub_release_tag(version)}`. Nobody can move "
        f"or delete a hub tag, so every run of {version} tests these hubs at the "
        "commits their tags name. If the checks of a run fail on one of these "
        f"commits, {version} cannot be released: start a new run with the next "
        "patch number."
    )


def choose_release_set(version: str, refs_by_hub: Mapping[Hub, HubRefs]) -> HubSet:
    """The hub commits a release of `version` tests and tags: every hub, each
    at its tag of this release where it carries it, else at the head of
    `main`."""
    hubs = ordered([choose_release_hub(hub, version, refs_by_hub[hub]) for hub in HUBS])
    tagged = tagged_hubs(hubs)
    return HubSet(
        name=None,
        hubs=hubs,
        notes=(release_tag_note(version, tagged),) if tagged else (),
    )


RELEASE_SET_SHAPE = (
    '{"hubs": {"<hub>": {"ref": "<branch or tag>", "commit": "<40 hex>"}}}'
)


def parse_release_set(text: str) -> HubSet:
    """A release set as `release-set` writes it: the ref and the commit of
    every hub."""
    try:
        document = json.loads(text)
    except json.JSONDecodeError as error:
        raise ResolveError(f"the release set is not JSON: {error}") from error
    if (
        not isinstance(document, dict)
        or set(document) != {"hubs"}
        or not isinstance(document["hubs"], dict)
    ):
        raise ResolveError(
            f"the release set must have the shape {RELEASE_SET_SHAPE}, got {text}"
        )
    hubs = [
        parse_release_set_hub(name, entry) for name, entry in document["hubs"].items()
    ]
    recorded = {resolved.hub for resolved in hubs}
    missing = [hub.name for hub in HUBS if hub not in recorded]
    if missing:
        raise ResolveError(
            f"the release set leaves out {', '.join(missing)}; a release tests "
            "and tags every hub"
        )
    return HubSet(name=None, hubs=ordered(hubs), notes=())


def parse_release_set_hub(name: str, entry: object) -> ResolvedHub:
    """A hub as a release set records it."""
    hub = HUBS_BY_NAME.get(name)
    if hub is None:
        names = ", ".join(HUBS_BY_NAME)
        raise ResolveError(
            f"the release set names an unknown hub `{name}`; the hubs are {names}"
        )
    if (
        not isinstance(entry, dict)
        or set(entry) != {"ref", "commit"}
        or not all(isinstance(value, str) for value in entry.values())
        or not entry["ref"]
    ):
        raise ResolveError(
            f'the release set entry of {name} must have the shape {{"ref": '
            f'"<branch or tag>", "commit": "<40 hex>"}}, got {json.dumps(entry)}'
        )
    if not COMMIT_PATTERN.fullmatch(entry["commit"]):
        raise ResolveError(
            f"the release set records `{entry['commit']}` for {name}, which is "
            "not a 40-character lowercase hex commit"
        )
    return ResolvedHub(hub, HubOrigin.RELEASE_SET, entry["ref"], entry["commit"])


def index_check_arguments(hub: Hub, checkout: Path) -> list[str]:
    """The arguments of `peppy` that check the repository index of `hub`,
    checked out at `checkout`."""
    return ["repo", "index", str(checkout), "--check", *hub.index_arguments]


def release_set_summary(version: str, hub_set: HubSet) -> str:
    """The job summary of `release-set`: every hub of the set."""
    lines = [
        f"### The hub commits peppy {version} tests and tags",
        "",
        (
            f"Each hub is at `{hub_release_tag(version)}` where it carries that tag, "
            f"and at the head of `{HUB_MAIN_BRANCH}` where it does not. Every later "
            "job of this release uses these commits."
        ),
        "",
        *hub_table(hub_set),
    ]
    if hub_set.notes:
        lines.append("")
        lines.extend(f"- {note}" for note in hub_set.notes)
    return "\n".join(lines) + "\n"


def hub_names(hub_set: HubSet) -> str:
    """The hubs of a set, comma-separated: the `repositories` of a token that
    reaches every one of them."""
    return ",".join(resolved.hub.name for resolved in hub_set.hubs)


# The honez of a peppy build --------------------------------------------------

# Every job of a run of the peppy CI builds with one honez commit, which the
# first job of the run chooses (.github/actions/honez-source): for a pull
# request of a set, the head of honez's branch of the set, and for every
# other run the commit that the lockfiles of peppy hold. That job uploads the
# choice, the honez record of the run, as the artifact
# `peppy-ci-honez-<the check run id of the job>`. The merge-set bot reads it
# to tell whether the run built with the head of honez's branch of the set,
# and this action reads it to tell the honez of the dev build a hub job
# installs.
HONEZ_RECORD_ARTIFACT_PREFIX = "peppy-ci-honez-"
HONEZ_RECORD_FILE = "peppy-ci-honez.json"
# The ref a honez record names for the commit that the lockfiles of peppy
# hold.
LOCKED_HONEZ_REF = "Cargo.lock"
HONEZ_RECORD_SHAPE = (
    '{"ref": "<branch or Cargo.lock>", "commit": "<40 hex>", '
    '"set_branch_head": "<40 hex>" or null}'
)


@dataclass(frozen=True)
class HonezSource:
    """The honez commit a run of the peppy CI builds with."""

    # honez's branch of the set, or LOCKED_HONEZ_REF.
    ref: str
    commit: str


@dataclass(frozen=True)
class HonezRecord:
    """The honez record of a run of the peppy CI."""

    source: HonezSource
    # The head of honez's branch of the set when the run chose its honez;
    # None for a run with no set, and when honez had no such branch.
    set_branch_head: str | None


def honez_record_artifact_name(check_run_id: int) -> str:
    return f"{HONEZ_RECORD_ARTIFACT_PREFIX}{check_run_id}"


def honez_source_document(source: HonezSource) -> dict:
    return {"ref": source.ref, "commit": source.commit}


def honez_record_document(record: HonezRecord) -> dict:
    return {
        **honez_source_document(record.source),
        "set_branch_head": record.set_branch_head,
    }


def is_commit(value: object) -> bool:
    return isinstance(value, str) and COMMIT_PATTERN.fullmatch(value) is not None


def parse_honez_source(owner: str, entry: object) -> HonezSource:
    """The honez that `owner` names as `entry`, a ref and a commit."""
    if (
        not isinstance(entry, Mapping)
        or not isinstance(entry.get("ref"), str)
        or not entry["ref"]
        or not is_commit(entry.get("commit"))
    ):
        raise ResolveError(
            f"{owner} names honez as {json.dumps(entry)}, not as "
            '{"ref": "<branch or Cargo.lock>", "commit": "<40 hex>"}'
        )
    return HonezSource(entry["ref"], entry["commit"])


def parse_honez_record(text: str) -> HonezRecord:
    """A honez record as the peppy CI writes it. A key that this script does
    not read is left alone: a later peppy CI can record more."""
    try:
        document = json.loads(text)
    except json.JSONDecodeError as error:
        raise ResolveError(f"the honez record is not JSON: {error}") from error
    if (
        not isinstance(document, Mapping)
        or "set_branch_head" not in document
        or not (
            document["set_branch_head"] is None
            or is_commit(document["set_branch_head"])
        )
    ):
        raise ResolveError(
            f"the honez record must have the shape {HONEZ_RECORD_SHAPE}, got {text}"
        )
    return HonezRecord(
        parse_honez_source("the honez record", document), document["set_branch_head"]
    )


def honez_record_of_bundle(bundle: bytes) -> HonezRecord:
    """The honez record in the zip GitHub serves its artifact as."""
    with zipfile.ZipFile(io.BytesIO(bundle)) as archive:
        if HONEZ_RECORD_FILE not in archive.namelist():
            raise ResolveError(
                "the honez record artifact holds "
                f"{', '.join(archive.namelist()) or 'nothing'}, not {HONEZ_RECORD_FILE}"
            )
        return parse_honez_record(archive.read(HONEZ_RECORD_FILE).decode())


# The choice of the peppy build -----------------------------------------------


def choose_peppy_build(policy: PeppyBuildPolicy, from_fork: bool) -> PeppyBuildKind:
    """The peppy a job installs.

    A pull request from a fork runs without secrets, so it gets the latest
    release whatever the policy.
    """
    if from_fork or policy is PeppyBuildPolicy.LATEST_RELEASE:
        return PeppyBuildKind.LATEST_RELEASE
    return PeppyBuildKind.DEV_BUILD


def peppy_build_notes(kind: PeppyBuildKind, from_fork: bool) -> tuple[str, ...]:
    if from_fork and kind is PeppyBuildKind.LATEST_RELEASE:
        note = (
            "A pull request from a fork gets no secrets, so it always runs the "
            "latest release of peppy."
        )
        return (note,)
    return ()


def runner_arch(machine: str, kind: PeppyBuildKind) -> Arch:
    """The architecture of the archive this runner installs.

    `machine` is what `uname -m` reports. No runner is ever given an archive of
    another architecture than its own.
    """
    arch = MACHINE_ARCHES.get(machine)
    if kind is PeppyBuildKind.DEV_BUILD and arch is not Arch.X86_64:
        raise ResolveError(
            f"peppy dev builds exist for x86_64 only (this runner is `{machine}`); "
            "run this job on an x86_64 runner."
        )
    if arch is None:
        raise ResolveError(f"peppy has no archive for this runner's `{machine}`")
    return arch


def choose_peppy_branch(
    set_name: str | None, heads: Mapping[str, str]
) -> tuple[str, str]:
    """The peppy branch whose dev build a job installs, and its head commit:
    peppy's branch of the set when it has one, else `dev`."""
    if set_name is not None and set_name in heads:
        return set_name, heads[set_name]
    if PEPPY_DEV_BRANCH not in heads:
        raise ResolveError(f"peppy has no branch `{PEPPY_DEV_BRANCH}`")
    return PEPPY_DEV_BRANCH, heads[PEPPY_DEV_BRANCH]


@dataclass(frozen=True)
class CiRun:
    id: int
    status: str
    # None until the run is completed.
    conclusion: str | None
    url: str


def latest_ci_run(runs_response: Mapping) -> CiRun | None:
    """The most recent peppy CI run of a commit on a branch; None when it has
    none yet.

    The most recent run is the one of the highest id: ids grow with every run
    GitHub creates.
    """
    runs = [
        CiRun(
            id=run["id"],
            status=run["status"],
            conclusion=run["conclusion"],
            url=run["html_url"],
        )
        for run in runs_response["workflow_runs"]
    ]
    return max(runs, key=lambda run: run.id, default=None)


@dataclass(frozen=True)
class Artifact:
    id: int
    name: str
    expired: bool
    download_url: str
    # When GitHub created it, which orders the artifacts of a run: their ids
    # do not follow the order of their creation.
    created_at: datetime


def parse_artifacts(artifacts_response: Mapping) -> list[Artifact]:
    """The artifacts of a run's artifact list."""
    return [
        Artifact(
            id=artifact["id"],
            name=artifact["name"],
            expired=artifact["expired"],
            download_url=artifact["archive_download_url"],
            created_at=parse_github_time(artifact["created_at"]),
        )
        for artifact in artifacts_response["artifacts"]
    ]


def newest(artifacts: Sequence[Artifact]) -> Artifact | None:
    """The artifact that GitHub created last; None of no artifact. Two
    artifacts of one second, which no two uploads of a run share, are told
    apart by their ids, so the choice is the same on every look."""
    return max(
        artifacts,
        key=lambda artifact: (artifact.created_at, artifact.id),
        default=None,
    )


def dev_builds(artifacts: Sequence[Artifact]) -> list[Artifact]:
    """The dev builds among the artifacts of a run."""
    return [artifact for artifact in artifacts if artifact.name == DEV_BUILD_ARTIFACT]


def honez_record_of(
    dev_build: Artifact, artifacts: Sequence[Artifact]
) -> Artifact | None:
    """The honez record of the build `dev_build` among the artifacts of its
    run: the newest record that GitHub created before the build. The first
    job of a run attempt uploads the record, and the job that builds starts
    after it, so the record of a build is older than the build and newer than
    the record of each attempt before it. An attempt that runs the build
    again without its first job builds with the honez of that newest record,
    as the outputs of the first job stand. None for a build whose run
    uploaded no record before it, as a run of a workflow that records none,
    and for a record that expired."""
    record = newest(
        [
            artifact
            for artifact in artifacts
            if artifact.name.startswith(HONEZ_RECORD_ARTIFACT_PREFIX)
            and artifact.created_at < dev_build.created_at
        ]
    )
    if record is None or record.expired:
        return None
    return record


def honez_moved_reason(
    record: HonezRecord | None, set_branch_head: str | None, run: CiRun
) -> str | None:
    """Why a dev build of peppy's branch of the set is not the build of the
    honez of the set; None when it is. `record` is the honez record of the
    build, and `set_branch_head` the head of honez's branch of the set now.
    The build stands while that branch is where the run found it. A branch
    that is gone moves nothing: honez's pull request merged, and the build
    holds the head that merged, or the branch left the set, which the
    merge-set bot tells from the pull requests of honez."""
    if set_branch_head is None:
        return None
    if record is None:
        return (
            f"run `{run.url}` uploaded no honez record, and honez has a branch "
            f"of the set at `{set_branch_head}`; merge `{PEPPY_DEV_BRANCH}` into "
            "the peppy branch, whose CI then builds with honez's branch"
        )
    if record.set_branch_head == set_branch_head:
        return None
    found = (
        "honez had no branch of the set"
        if record.set_branch_head is None
        else f"honez's branch of the set was at `{record.set_branch_head}`"
    )
    return (
        f"run `{run.url}` chose its honez when {found}, and that branch is now "
        f"at `{set_branch_head}`; re-run that run, which the Re-run box of the "
        "merge-set comment does"
    )


def newest_usable(artifacts: Sequence[Artifact]) -> Artifact | None:
    """The newest artifact that has not expired. A re-run uploads a new
    artifact beside the one of the attempt before it."""
    return newest([artifact for artifact in artifacts if not artifact.expired])


@dataclass(frozen=True)
class UploadedDevBuild:
    """The dev build of `commit`, the head of peppy `branch`, that `run`
    uploaded."""

    branch: str
    commit: str
    run: CiRun
    artifact: Artifact
    # The honez record of the build; None when its run uploaded none.
    honez: HonezRecord | None


@dataclass(frozen=True)
class DevBuildPending:
    """A dev build that is not uploaded yet, and that a later look can find."""

    commit: str
    # Why it is not there, worded for the job's log.
    reason: str

    def not_ready(self) -> str:
        return f"peppy dev build for `{self.commit}` is not ready ({self.reason})"


@dataclass(frozen=True)
class FailedLook:
    """A look for the dev build that failed for a transient cause, so that
    nothing tells whether the build is there. A later look can pass."""

    error: str

    def not_ready(self) -> str:
        return f"peppy dev build not found yet: the look failed ({self.error})"


def no_ci_run_reason(branch: str) -> str:
    if branch == PEPPY_DEV_BRANCH:
        return f"no CI run exists yet for the head of `{branch}`"
    return (
        f"no CI run exists yet for the head of `{branch}`; open a pull request "
        "for it if it has none"
    )


def dev_build_artifact(
    run: CiRun | None, artifacts: Sequence[Artifact], branch: str, commit: str
) -> Artifact | DevBuildPending:
    """The dev build `run` uploaded for `commit`, the head of `branch`, or why
    it is not there yet. `run` is None when `commit` has no CI run yet.

    The artifact is used as soon as it is uploaded, whether or not the rest of
    the run has finished. A cancelled run is pending too: a push to `branch`
    cancels the run of the commit before it, and a re-run of the cancelled run
    uploads the build. A run that ended in any other way without a usable
    build never gives one.
    """
    if run is None:
        return DevBuildPending(commit, no_ci_run_reason(branch))
    artifact = newest_usable(artifacts)
    if artifact is not None:
        return artifact
    if run.status != "completed":
        return DevBuildPending(commit, f"run `{run.url}` is `{run.status}`")
    if run.conclusion == "cancelled":
        return DevBuildPending(commit, f"run `{run.url}` was cancelled")
    if artifacts:
        raise ResolveError(
            f"the peppy dev build for `{commit}` expired; re-run peppy CI run "
            f"`{run.url}`, or push a new commit to `{branch}` if GitHub no longer "
            "offers the re-run."
        )
    raise ResolveError(
        f"peppy CI run `{run.url}` produced no dev build; fix peppy CI first."
    )


@dataclass(frozen=True)
class PeppyBuild:
    """The peppy build a job installs, and where it comes from."""

    kind: PeppyBuildKind
    # The download URL, or the URL of the run the archive comes from.
    source: str
    # What the build is, for the job summary.
    description: str
    # The peppy branch and the commit of a dev build; None for the latest
    # release, which no branch of a set gives.
    ref: str | None
    commit: str | None
    # The honez a dev build was built with, as the honez record of its run
    # names it; None for the latest release, and for a dev build whose run
    # uploaded no record.
    honez: HonezSource | None


@dataclass(frozen=True)
class InstalledPeppy:
    build: PeppyBuild
    # `peppy --version`.
    version: str


# What the job is given -------------------------------------------------------


# The ref a staged repository holds at the commit of the set. A daemon reads a
# `file://` URL through libgit2's local transport, which brings no commit from
# a repository that has no ref: the daemon fetches its commit by this ref.
STAGED_REF = "refs/heads/staged"


def staged_repository(staging_dir: Path, hub: Hub) -> Path:
    """Where `hub` is staged under `staging_dir` (see stage_hub)."""
    return staging_dir / f"{hub.name}.git"


def is_staged(resolved: ResolvedHub) -> bool:
    """Whether a daemon reads `resolved` in a staged repository: a private hub
    that is not the checkout under test. No daemon holds a credential, so it
    reads no private hub at GitHub."""
    return (
        resolved.hub.visibility is Visibility.PRIVATE
        and resolved.origin is not HubOrigin.CHECKOUT
    )


def daemon_git_url(resolved: ResolvedHub, staging_dir: Path) -> str:
    """Where a daemon reads the git repository of a hub of a set: a public
    hub at GitHub, a private hub in its staged repository under
    `staging_dir`."""
    if is_staged(resolved):
        return staged_repository(staging_dir, resolved.hub).as_uri()
    return resolved.hub.clone_url


def pinned_git_entry(resolved: ResolvedHub, url: str) -> dict:
    """The repositories.json5 entry of a hub read from the git repository at
    `url`, at the commit of the set."""
    return {
        "id": resolved.hub.repository_id,
        "type": "git",
        "url": url,
        "ref": resolved.commit,
    }


def repositories_json(entries: Sequence[dict]) -> str:
    """A repositories.json5 as plain JSON, which JSON5 reads."""
    return json.dumps(list(entries), indent=2) + "\n"


def repository_entry(resolved: ResolvedHub, hub_path: str, staging_dir: Path) -> dict:
    """The repositories.json5 entry of a hub of the set: the checkout itself
    for the hub under test, its git repository pinned at the commit of the set
    for every other hub."""
    if resolved.origin is HubOrigin.CHECKOUT:
        return {"id": resolved.hub.repository_id, "type": "fs", "path": hub_path}
    return pinned_git_entry(resolved, daemon_git_url(resolved, staging_dir))


def repositories_file(hub_set: HubSet, hub_path: str, staging_dir: Path) -> str:
    """The repositories.json5 of the job's daemon, ordered by id.

    Every public hub is at its bundled id, so the daemon adds none of its
    defaults on top. The hub under test is the checkout itself; every other
    hub is its git repository pinned at the commit of the set, a private one
    in its staged repository under `staging_dir`.
    """
    return repositories_json(
        [repository_entry(resolved, hub_path, staging_dir) for resolved in hub_set.hubs]
    )


def release_repositories_file(hub_set: HubSet, staging_dir: Path) -> str:
    """The repositories.json5 of a daemon that reads a release set: every hub
    at its id, its git repository pinned at the commit of the set, a private
    one in its staged repository under `staging_dir`."""
    return repositories_json(
        [
            pinned_git_entry(resolved, daemon_git_url(resolved, staging_dir))
            for resolved in hub_set.hubs
        ]
    )


def default_hubs_repositories_file(hub_set: HubSet) -> str:
    """The repositories.json5 of an install that reads its default hubs at a
    release set: every public hub, the defaults peppy bundles, at its id, its
    git repository pinned at the commit of the set. A private hub is not in
    it: the machine of a user holds no key that reads one."""
    return repositories_json(
        [
            pinned_git_entry(resolved, resolved.hub.clone_url)
            for resolved in hub_set.hubs
            if resolved.hub.visibility is Visibility.PUBLIC
        ]
    )


def hubs_document(hub_set: HubSet) -> dict:
    """The hubs of a set, as the `set` output and a release set spell them."""
    return {
        resolved.hub.name: {"ref": resolved.ref, "commit": resolved.commit}
        for resolved in hub_set.hubs
    }


def set_output(hub_set: HubSet, peppy: InstalledPeppy) -> dict:
    """The `set` output of the action."""
    return {
        "name": hub_set.name,
        "peppy": {
            "build": peppy.build.kind.value,
            "version": peppy.version,
            "source": peppy.build.source,
            "ref": peppy.build.ref,
            "commit": peppy.build.commit,
            "honez": (
                None
                if peppy.build.honez is None
                else honez_source_document(peppy.build.honez)
            ),
        },
        "hubs": hubs_document(hub_set),
    }


# The set record: the `set` output of a job, which the action uploads as the
# artifact `hub-ci-set-<the check run id of the job>` (see action.yml). The
# merge-set bot matches each record to its job by that id.
SET_RECORD_ARTIFACT_PREFIX = "hub-ci-set-"
SET_RECORD_FILE = "hub-ci-set.json"


def set_record_artifact_name(check_run_id: int) -> str:
    return f"{SET_RECORD_ARTIFACT_PREFIX}{check_run_id}"


def release_set_document(hub_set: HubSet) -> dict:
    """A release set as `release-set` writes it and `parse_release_set`
    reads it."""
    return {"hubs": hubs_document(hub_set)}


def compact_json(value: object) -> str:
    return json.dumps(value, separators=(",", ":"))


def hub_table(hub_set: HubSet) -> list[str]:
    """The lines of the job summary's table of the hubs of a set."""
    lines = [
        "| Hub | Id | Came from | Branch or ref | Commit |",
        "| --- | --- | --- | --- | --- |",
    ]
    lines.extend(
        f"| {resolved.hub.name} | {resolved.hub.repository_id} "
        f"| {resolved.origin.value} | `{resolved.ref}` | `{resolved.commit}` |"
        for resolved in hub_set.hubs
    )
    return lines


def summary_markdown(
    hub_set: HubSet,
    peppy: InstalledPeppy,
    set_explanation: str,
    peppy_notes: Sequence[str],
) -> str:
    """The job summary: the peppy build, every hub of the set, and what the
    job leaves out and why."""
    if hub_set.name is None:
        heading = f"No set name: {set_explanation}."
    else:
        heading = f"Set `{hub_set.name}`: {set_explanation}."
    lines = [
        "### The peppy and the hubs this job runs",
        "",
        heading,
        "",
        (
            f"**peppy**: `{peppy.version}`, {peppy.build.description} "
            f"({peppy.build.source})"
        ),
        "",
        *hub_table(hub_set),
    ]
    notes = [*peppy_notes, *hub_set.notes]
    if notes:
        lines.append("")
        lines.extend(f"- {note}" for note in notes)
    return "\n".join(lines) + "\n"


# I/O -------------------------------------------------------------------------


def git_environment() -> dict[str, str]:
    """The environment of a git command. A job has no terminal: a read that
    lacks a credential fails rather than waiting for a password."""
    return {**os.environ, "GIT_TERMINAL_PROMPT": "0"}


def authorized_git_environment(url: str, token: PrivateHubsToken) -> dict[str, str]:
    """The environment of a git command that reads the repository at `url`
    with `token`.

    git sends the token in a header, and to `url` alone. The header is
    configuration of the environment, so no command line, no URL and no file
    of a repository holds the token. The configuration of the host is left
    out. An empty value comes first: it drops the header that the repository
    the command runs in gives a shorter prefix of `url`, as a checkout that
    keeps the credentials of its job does, because GitHub refuses a request
    that carries two Authorization headers.
    """
    credentials = base64.b64encode(f"x-access-token:{token.value}".encode()).decode()
    header = f"http.{url}.extraheader"
    return {
        **git_environment(),
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_CONFIG_COUNT": "2",
        "GIT_CONFIG_KEY_0": header,
        "GIT_CONFIG_VALUE_0": "",
        "GIT_CONFIG_KEY_1": header,
        "GIT_CONFIG_VALUE_1": f"Authorization: Basic {credentials}",
    }


def hub_git_environment(hub: Hub, token: PrivateHubsToken | None) -> dict[str, str]:
    """The environment of a git command that reads `hub` at GitHub: a public
    hub without a credential, a private hub with the token of the private
    hubs."""
    if hub.visibility is Visibility.PUBLIC:
        return git_environment()
    return authorized_git_environment(
        hub.clone_url, require_private_hubs_token(token, f"A read of {hub.name}")
    )


def run_git(
    arguments: Sequence[str], environment: Mapping[str, str] | None = None
) -> str:
    """What `git <arguments>` prints, run in `environment` (git_environment
    when None); a git that fails stops the job."""
    result = subprocess.run(
        ["git", *arguments],
        capture_output=True,
        text=True,
        env=git_environment() if environment is None else environment,
        check=False,
    )
    if result.returncode != 0:
        raise ResolveError(f"git {' '.join(arguments)} failed: {result.stderr.strip()}")
    return result.stdout


def run_hub_git(
    hub: Hub, arguments: Sequence[str], token: PrivateHubsToken | None
) -> str:
    """What a git command that reads `hub` at GitHub prints. The failure of a
    read of a private hub also says what its token must reach."""
    environment = hub_git_environment(hub, token)
    try:
        return run_git(arguments, environment)
    except ResolveError as error:
        if hub.visibility is Visibility.PUBLIC:
            raise
        raise ResolveError(
            f"{error}. The token of the private hubs must read {hub.name}: the "
            "GitHub App that makes it must be installed on that repository."
        ) from error


def head_patterns(branches: Sequence[str]) -> list[str]:
    """The patterns of `git ls-remote` that name the heads of `branches`."""
    return [f"refs/heads/{branch}" for branch in branches]


def ls_remote(url: str, patterns: Sequence[str]) -> str:
    """What `git ls-remote` reports for `patterns` in the public repository
    at `url`."""
    return run_git(["ls-remote", url, *patterns])


def ls_remote_hub(
    hub: Hub, patterns: Sequence[str], token: PrivateHubsToken | None
) -> str:
    """What `git ls-remote` reports for `patterns` in `hub` at GitHub."""
    return run_hub_git(hub, ["ls-remote", hub.clone_url, *patterns], token)


def hub_heads(
    hub: Hub, branches: Sequence[str], token: PrivateHubsToken | None
) -> dict[str, str]:
    """The heads of `branches` in `hub`; a branch that does not exist is
    absent from the result."""
    return parse_ls_remote(ls_remote_hub(hub, head_patterns(branches), token))


def ls_remote_release_refs(
    hub: Hub, version: str, token: PrivateHubsToken | None
) -> HubRefs:
    """The head of `main` of `hub` and its tag of the release of `version`,
    each absent from the result when the hub has none."""
    output = ls_remote_hub(hub, release_ref_patterns(version), token)
    return HubRefs(heads=parse_ls_remote(output), tags=parse_ls_remote_tags(output))


def read_release_set(version: str, token: PrivateHubsToken) -> HubSet:
    """The release set of `version`, read from every hub."""
    return choose_release_set(
        version, {hub: ls_remote_release_refs(hub, version, token) for hub in HUBS}
    )


def read_release_set_file(path: Path) -> HubSet:
    try:
        text = path.read_text()
    except OSError as error:
        raise ResolveError(f"the release set {path} is unreadable: {error}") from error
    return parse_release_set(text)


def new_repository(destination: Path, *options: str) -> None:
    """Make `destination` a new, empty repository, in place of what it holds."""
    shutil.rmtree(destination, ignore_errors=True)
    destination.mkdir(parents=True)
    run_git(["init", "--quiet", *options, str(destination)])


def fetch_hub_commit(
    resolved: ResolvedHub, repository: Path, token: PrivateHubsToken | None
) -> None:
    """Fetch `resolved` from GitHub into `repository` at its commit alone,
    without its history, whatever branch or tag holds that commit now."""
    run_hub_git(
        resolved.hub,
        [
            "-C",
            str(repository),
            "fetch",
            "--quiet",
            "--depth",
            "1",
            resolved.hub.clone_url,
            resolved.commit,
        ],
        token,
    )


def check_out_commit(
    resolved: ResolvedHub, destination: Path, token: PrivateHubsToken | None
) -> None:
    """Check out `resolved` at its commit in `destination`."""
    new_repository(destination)
    fetch_hub_commit(resolved, destination, token)
    run_git(["-C", str(destination), "checkout", "--quiet", "--detach", "FETCH_HEAD"])
    head = run_git(["-C", str(destination), "rev-parse", "HEAD"]).strip()
    if head != resolved.commit:
        raise ResolveError(
            f"the checkout of {resolved.hub.name} is at {head}, not at "
            f"{resolved.commit}"
        )


def stage_hub(
    resolved: ResolvedHub, destination: Path, token: PrivateHubsToken | None
) -> None:
    """Make `destination` a bare repository that holds `resolved` at its
    commit alone, under STAGED_REF.

    A daemon reads it through a `file://` URL with no credential, pinned at
    that commit (see daemon_git_url). git refuses to write the ref when the
    fetch did not bring the commit.
    """
    new_repository(destination, "--bare")
    fetch_hub_commit(resolved, destination, token)
    run_git(["-C", str(destination), "update-ref", STAGED_REF, resolved.commit])


def stage_private_hubs(
    hub_set: HubSet, staging_dir: Path, token: PrivateHubsToken | None
) -> None:
    """Stage, under `staging_dir`, every hub of `hub_set` that a daemon reads
    in a staged repository."""
    for resolved in hub_set.hubs:
        if is_staged(resolved):
            stage_hub(resolved, staged_repository(staging_dir, resolved.hub), token)


def checkout_head(hub_path: str) -> str:
    return run_git(["-C", hub_path, "rev-parse", "HEAD"]).strip()


def github_request(url: str, token: str) -> urllib.request.Request:
    """A GitHub REST request. The token goes to GitHub alone: an artifact
    download redirects to a storage URL that is signed on its own and refuses
    a second credential, so the header is not carried across redirects."""
    if not token:
        raise ResolveError(
            "the GitHub API needs a token; the `github-token` input is empty"
        )
    request = urllib.request.Request(
        url,
        headers={
            "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28",
            "User-Agent": USER_AGENT,
        },
    )
    request.add_unredirected_header("Authorization", f"Bearer {token}")
    return request


# What a request raises when it fails: an HTTPError for an error status, an
# OSError for a failure of the network (a URLError, a timeout, a reset
# connection), or an HTTPException for a broken response.
REQUEST_ERRORS = (OSError, http.client.HTTPException)


def request_failure(action: str, error: Exception) -> ResolveError:
    """The error of a request that failed, the message naming `action`. A
    server error of GitHub and a failure of the network are transient; an
    error status below 500 (a refused token, a missing run) is not."""
    if isinstance(error, urllib.error.HTTPError):
        failure = (
            TransientError
            if error.code >= HTTPStatus.INTERNAL_SERVER_ERROR
            else ResolveError
        )
        return failure(f"{action} failed: HTTP {error.code} {error.reason}")
    if isinstance(error, urllib.error.URLError):
        return TransientError(f"{action} failed: {error.reason}")
    return TransientError(f"{action} failed: {error}")


@dataclass(frozen=True)
class KnownAnswer:
    etag: str
    answer: dict


class GitHubReader:
    """The GET requests of the GitHub REST API with one token.

    It keeps each answer with its ETag, and sends that ETag with the next GET
    of the same URL. GitHub then answers 304 when the answer did not change,
    and a 304 does not count against the rate limit of the token. It keeps
    each artifact it downloads whole, as an artifact never changes."""

    def __init__(self, token: str):
        self.token = token
        self.known_answers: dict[str, KnownAnswer] = {}
        self.artifacts: dict[str, bytes] = {}

    def get_json(self, path: str, query: Mapping[str, object]) -> dict:
        url = f"{GITHUB_API}{path}"
        if query:
            url = f"{url}?{urllib.parse.urlencode(query)}"
        request = github_request(url, self.token)
        known = self.known_answers.get(url)
        if known is not None:
            request.add_header("If-None-Match", known.etag)
        try:
            with urllib.request.urlopen(
                request, timeout=API_TIMEOUT_SECONDS
            ) as response:
                answer = json.load(response)
                etag = response.headers.get("ETag")
        except urllib.error.HTTPError as error:
            if known is not None and error.code == HTTPStatus.NOT_MODIFIED:
                error.close()
                return known.answer
            raise request_failure(f"GET {url}", error) from error
        except REQUEST_ERRORS as error:
            raise request_failure(f"GET {url}", error) from error
        if etag is not None:
            self.known_answers[url] = KnownAnswer(etag, answer)
        return answer

    def artifact(self, artifact: Artifact) -> bytes:
        """The zip GitHub serves `artifact` as, downloaded once: a small one,
        which every look of a wait reads."""
        url = artifact.download_url
        if url not in self.artifacts:
            request = github_request(url, self.token)
            try:
                with urllib.request.urlopen(
                    request, timeout=DOWNLOAD_TIMEOUT_SECONDS
                ) as response:
                    self.artifacts[url] = response.read()
            except REQUEST_ERRORS as error:
                raise request_failure(f"downloading {url}", error) from error
        return self.artifacts[url]


def download(request: urllib.request.Request, destination: Path) -> None:
    try:
        with (
            urllib.request.urlopen(
                request, timeout=DOWNLOAD_TIMEOUT_SECONDS
            ) as response,
            destination.open("wb") as file,
        ):
            shutil.copyfileobj(response, file)
    except REQUEST_ERRORS as error:
        raise request_failure(f"downloading {request.full_url}", error) from error


def run_artifacts(run_id: int, github: GitHubReader) -> list[Artifact]:
    """The artifacts of a run of the peppy CI: the dev build and the honez
    record of each of its attempts."""
    response = github.get_json(
        f"/repos/{PEPPY_REPOSITORY}/actions/runs/{run_id}/artifacts",
        {"per_page": 100},
    )
    return parse_artifacts(response)


def download_artifact_archive(
    artifact: Artifact, arch: Arch, token: str, work_dir: Path
) -> Path:
    """Download `artifact`, a zip that holds peppy's archive for `arch`, and
    return the archive."""
    bundle_path = work_dir / f"artifact-{artifact.id}.zip"
    download(github_request(artifact.download_url, token), bundle_path)
    with zipfile.ZipFile(bundle_path) as bundle:
        if arch.archive_name not in bundle.namelist():
            raise ResolveError(
                f"the artifact {artifact.download_url} holds "
                f"{', '.join(bundle.namelist()) or 'nothing'}, not {arch.archive_name}"
            )
        archive = Path(bundle.extract(arch.archive_name, work_dir))
    bundle_path.unlink()
    return archive


@dataclass(frozen=True)
class FetchedPeppy:
    build: PeppyBuild
    archive: Path


def fetch_latest_release(arch: Arch, work_dir: Path) -> FetchedPeppy:
    url = latest_release_url(arch)
    archive = work_dir / arch.archive_name
    download(urllib.request.Request(url, headers={"User-Agent": USER_AGENT}), archive)
    return FetchedPeppy(
        PeppyBuild(
            PeppyBuildKind.LATEST_RELEASE,
            url,
            "the latest release",
            ref=None,
            commit=None,
            honez=None,
        ),
        archive,
    )


def peppy_heads(set_name: str | None) -> dict[str, str]:
    """The heads of peppy's branch of the set and of `dev`. peppy is public,
    so a read that fails is a failure of the network or of GitHub."""
    branches = branches_to_look_up(PEPPY_DEV_BRANCH, set_name)
    try:
        return parse_ls_remote(ls_remote(PEPPY_CLONE_URL, head_patterns(branches)))
    except ResolveError as error:
        raise TransientError(str(error)) from error


def honez_branch_head(set_name: str) -> str | None:
    """The head of honez's branch of the set; None when honez has none. honez
    is public, so a read that fails is a failure of the network or of
    GitHub."""
    try:
        heads = parse_ls_remote(ls_remote(HONEZ_CLONE_URL, head_patterns([set_name])))
    except ResolveError as error:
        raise TransientError(str(error)) from error
    return heads.get(set_name)


def read_honez_record(
    dev_build: Artifact, artifacts: Sequence[Artifact], github: GitHubReader
) -> HonezRecord | None:
    """The honez record of the build `dev_build` among the artifacts of its
    run; None when it has none."""
    record = honez_record_of(dev_build, artifacts)
    if record is None:
        return None
    return honez_record_of_bundle(github.artifact(record))


def look_for_dev_build(
    set_name: str | None, github: GitHubReader
) -> UploadedDevBuild | DevBuildPending:
    """The dev build of the head of peppy's branch of the set, else of `dev`,
    or why it is not there yet. Each look reads that head again, so a look
    after a push to the branch looks for the build of the new head.

    Only the runs of that branch count. A release gives `main` the commit at
    the head of `dev`. The run of that push to `main` is newer than the run
    of `dev`, and it builds the dev build only when the install inputs
    changed (install-archive in tests.yml).

    The build of peppy's branch of the set is built with honez's branch of
    the set, so it is not there yet while that branch is not where the run of
    the build found it: a re-run of that run builds with the new head. The
    build of `dev` reads no branch of honez.
    """
    branch, commit = choose_peppy_branch(set_name, peppy_heads(set_name))
    runs = github.get_json(
        f"/repos/{PEPPY_REPOSITORY}/actions/workflows/{PEPPY_CI_WORKFLOW}/runs",
        {"head_sha": commit, "branch": branch, "per_page": 100},
    )
    run = latest_ci_run(runs)
    artifacts = [] if run is None else run_artifacts(run.id, github)
    found = dev_build_artifact(run, dev_builds(artifacts), branch, commit)
    if isinstance(found, DevBuildPending):
        return found
    honez = read_honez_record(found, artifacts, github)
    if branch == set_name:
        moved = honez_moved_reason(honez, honez_branch_head(set_name), run)
        if moved is not None:
            return DevBuildPending(commit, moved)
    return UploadedDevBuild(branch, commit, run, found, honez)


def wait_for_dev_build(
    look: Callable[[], UploadedDevBuild | DevBuildPending],
    monotonic: Callable[[], float],
    sleep: Callable[[float], None],
) -> UploadedDevBuild:
    """Look for the dev build until it is uploaded, DEV_BUILD_POLL_SECONDS
    after each look, for DEV_BUILD_WAIT_SECONDS at most. A look that fails
    for a transient cause is a look that did not find the build. A look that
    finds a build that never comes stops the wait with its error. The log
    gets each new state of the build, not each look."""
    deadline = monotonic() + DEV_BUILD_WAIT_SECONDS
    logged_state = None
    while True:
        try:
            found = look()
        except TransientError as error:
            found = FailedLook(str(error))
        if isinstance(found, UploadedDevBuild):
            return found
        state = found.not_ready()
        if monotonic() >= deadline:
            raise ResolveError(
                f"stopped waiting after {DEV_BUILD_WAIT_SECONDS // 60} minutes: "
                f"{state}; re-run this job when the peppy dev build is uploaded."
            )
        if state != logged_state:
            print(
                f"{state}; looking again every {DEV_BUILD_POLL_SECONDS} s.",
                flush=True,
            )
            logged_state = state
        sleep(DEV_BUILD_POLL_SECONDS)


def fetch_dev_build(set_name: str | None, token: str, work_dir: Path) -> FetchedPeppy:
    found = look_for_dev_build(set_name, GitHubReader(token))
    if isinstance(found, DevBuildPending):
        raise ResolveError(f"{found.not_ready()}; re-run this job when it is uploaded.")
    archive = download_artifact_archive(found.artifact, Arch.X86_64, token, work_dir)
    honez = None if found.honez is None else found.honez.source
    return FetchedPeppy(
        PeppyBuild(
            PeppyBuildKind.DEV_BUILD,
            found.run.url,
            dev_build_description(found.branch, found.commit, honez),
            ref=found.branch,
            commit=found.commit,
            honez=honez,
        ),
        archive,
    )


def dev_build_description(branch: str, commit: str, honez: HonezSource | None) -> str:
    """What a dev build is, for the job summary."""
    description = f"the dev build of peppy branch `{branch}` at `{commit}`"
    if honez is None:
        return description
    return f"{description}, built with honez at `{honez.ref}` `{honez.commit}`"


def unpack_peppy(archive: Path, destination: Path) -> Path:
    """Unpack the whole archive, which the daemon needs around its binary (the
    bundled honezd and apptainer), and return the `peppy` binary."""
    shutil.rmtree(destination, ignore_errors=True)
    destination.mkdir(parents=True)
    result = subprocess.run(
        ["tar", "-xzf", str(archive), "-C", str(destination)],
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        raise ResolveError(f"unpacking {archive} failed: {result.stderr.strip()}")
    peppy = destination / "bin" / "peppy"
    if not peppy.is_file():
        raise ResolveError(f"the peppy archive {archive} holds no bin/peppy")
    return peppy


def peppy_version(peppy: Path) -> str:
    result = subprocess.run(
        [str(peppy), "--version"], capture_output=True, text=True, check=False
    )
    version = result.stdout.strip()
    if result.returncode != 0 or not version or "\n" in version:
        raise ResolveError(
            f"`{peppy} --version` printed {result.stdout!r} and exited "
            f"{result.returncode}: {result.stderr.strip()}"
        )
    return version


def append_to_runner_file(variable: str, text: str) -> None:
    """Append to one of the files the runner reads commands from
    (GITHUB_ENV, GITHUB_PATH, GITHUB_OUTPUT, GITHUB_STEP_SUMMARY)."""
    path = os.environ.get(variable)
    if not path:
        raise ResolveError(
            f"{variable} is not set; this script runs in a GitHub Actions step"
        )
    with open(path, "a") as handle:
        handle.write(text)


def escape_workflow_command(text: str) -> str:
    """`text` as the data of a workflow command such as `::error::`."""
    return text.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")


# The action ------------------------------------------------------------------


@dataclass(frozen=True)
class ActionInputs:
    """The action's inputs and the runner's environment, parsed once."""

    hub_path: str
    github_token: str
    # The token that reads the private hubs; None when the job was given
    # none, as the job of a public hub, which reads no private hub.
    private_hubs_token: PrivateHubsToken | None
    # Wait for the peppy dev build of the job, and install nothing.
    wait_only: bool
    under_test: Hub
    trigger: Trigger
    machine: str
    runner_temp: Path


def parse_hub_path(text: str) -> str:
    if not text:
        raise ResolveError("the `hub-path` input is empty")
    return os.path.abspath(text)


def parse_flag(name: str, text: str) -> bool:
    if text not in ("true", "false"):
        raise ResolveError(f"{name} must be `true` or `false`, got `{text}`")
    return text == "true"


def read_event_payload(path: str) -> dict:
    try:
        with open(path) as handle:
            return json.load(handle)
    except (OSError, json.JSONDecodeError) as error:
        raise ResolveError(
            f"the event payload {path!r} is unreadable: {error}"
        ) from error


def required_environment(name: str) -> str:
    value = os.environ.get(name, "")
    if not value:
        raise ResolveError(
            f"{name} is not set; this script runs in a GitHub Actions step"
        )
    return value


# The variables action.yml gives this script, on top of the runner's own and
# of the token of the private hubs (take_private_hubs_token). An input left
# empty arrives as the empty string.
ACTION_VARIABLES = (
    "INPUT_HUB_PATH",
    "INPUT_GITHUB_TOKEN",
    "INPUT_WAIT_ONLY",
)


def inputs_from_environment() -> ActionInputs:
    # First: an input that is refused below leaves no token behind either.
    private_hubs_token = take_private_hubs_token()
    action = {name: os.environ.get(name, "").strip() for name in ACTION_VARIABLES}
    return ActionInputs(
        hub_path=parse_hub_path(action["INPUT_HUB_PATH"]),
        github_token=action["INPUT_GITHUB_TOKEN"],
        private_hubs_token=private_hubs_token,
        wait_only=parse_flag("`wait-only`", action["INPUT_WAIT_ONLY"]),
        under_test=hub_under_test(required_environment("GITHUB_REPOSITORY")),
        trigger=parse_trigger(
            required_environment("GITHUB_EVENT_NAME"),
            read_event_payload(required_environment("GITHUB_EVENT_PATH")),
        ),
        machine=os.uname().machine,
        runner_temp=Path(required_environment("RUNNER_TEMP")),
    )


def job_private_hubs_token(inputs: ActionInputs) -> PrivateHubsToken | None:
    """The token the job reads the private hubs with. The job of a private
    hub stops without one, before it reads any hub. The job of a public hub
    reads no private hub and holds no credential of them: one that was given
    a token stops too, so that no workflow of a public hub keeps the secrets
    of the App."""
    name = inputs.under_test.name
    if inputs.under_test.visibility is Visibility.PRIVATE:
        return require_private_hubs_token(
            inputs.private_hubs_token, f"The job of {name}"
        )
    if inputs.private_hubs_token is not None:
        raise ResolveError(
            f"The job of {name}, a public hub, was given a token that reads "
            "the private hubs. A public hub reads no private hub and holds no "
            "credential of them: remove the `private-hubs-client-id` and "
            "`private-hubs-private-key` inputs of hub-ci-peppy from the "
            f"workflows of {name}."
        )
    return None


def resolve_hub_set(inputs: ActionInputs, checkout_commit: str) -> HubSet:
    set_name = inputs.trigger.set_name
    branches = branches_to_look_up(HUB_MAIN_BRANCH, set_name)
    token = job_private_hubs_token(inputs)
    heads_by_hub = {
        hub: hub_heads(hub, branches, token) for hub in sibling_hubs(inputs.under_test)
    }
    return choose_hubs_by_branch(
        inputs.under_test, checkout_commit, set_name, heads_by_hub
    )


def fetch_peppy(
    kind: PeppyBuildKind, arch: Arch, inputs: ActionInputs, work_dir: Path
) -> FetchedPeppy:
    if kind is PeppyBuildKind.DEV_BUILD:
        return fetch_dev_build(inputs.trigger.set_name, inputs.github_token, work_dir)
    return fetch_latest_release(arch, work_dir)


def install_peppy(
    kind: PeppyBuildKind, arch: Arch, inputs: ActionInputs
) -> InstalledPeppy:
    """Fetch the peppy archive, unpack it whole and put its `bin` on the PATH
    of the job's later steps."""
    work_dir = inputs.runner_temp / "peppy-download"
    shutil.rmtree(work_dir, ignore_errors=True)
    work_dir.mkdir(parents=True)
    fetched = fetch_peppy(kind, arch, inputs, work_dir)
    dist_dir = inputs.runner_temp / "peppy-dist"
    peppy = unpack_peppy(fetched.archive, dist_dir)
    shutil.rmtree(work_dir)
    append_to_runner_file("GITHUB_PATH", f"{dist_dir / 'bin'}\n")
    return InstalledPeppy(build=fetched.build, version=peppy_version(peppy))


def write_repositories_file(peppy_home: Path, text: str) -> None:
    """Write the repositories.json5 a daemon with the data root `peppy_home`
    reads."""
    conf_dir = peppy_home / "conf"
    conf_dir.mkdir(parents=True, exist_ok=True)
    (conf_dir / "repositories.json5").write_text(text)


def write_peppy_home(hub_set: HubSet, inputs: ActionInputs) -> None:
    """Give the job's later steps a PEPPY_HOME whose repositories.json5 holds
    the hubs of the set, for the daemon they start. The private siblings are
    staged first, each in the repository the daemon reads it in."""
    staging_dir = inputs.runner_temp / "private-hubs"
    stage_private_hubs(hub_set, staging_dir, job_private_hubs_token(inputs))
    peppy_home = inputs.runner_temp / "peppy-home"
    write_repositories_file(
        peppy_home, repositories_file(hub_set, inputs.hub_path, staging_dir)
    )
    append_to_runner_file("GITHUB_ENV", f"PEPPY_HOME={peppy_home}\n")


def write_set_record(runner_temp: Path, resolved_set: str) -> Path:
    """Write the set record the action uploads, and return its path."""
    record = runner_temp / "hub-ci-set" / SET_RECORD_FILE
    record.parent.mkdir(parents=True, exist_ok=True)
    record.write_text(resolved_set + "\n")
    return record


def report_set(
    hub_set: HubSet, installed: InstalledPeppy, inputs: ActionInputs
) -> None:
    """Write the set to the log, the action's outputs, the set record and the
    job summary."""
    resolved_set = compact_json(set_output(hub_set, installed))
    print(f"Installed {installed.version} ({installed.build.source})")
    print(f"set: {resolved_set}")
    record = write_set_record(inputs.runner_temp, resolved_set)
    append_to_runner_file(
        "GITHUB_OUTPUT",
        f"set={resolved_set}\npeppy-version={installed.version}\nrecord={record}\n",
    )
    append_to_runner_file(
        "GITHUB_STEP_SUMMARY",
        summary_markdown(
            hub_set,
            installed,
            inputs.trigger.explanation,
            peppy_build_notes(installed.build.kind, inputs.trigger.from_fork),
        ),
    )


def run(inputs: ActionInputs) -> None:
    kind = choose_peppy_build(PEPPY_BUILD_POLICY, inputs.trigger.from_fork)
    arch = runner_arch(inputs.machine, kind)
    hub_set = resolve_hub_set(inputs, checkout_head(inputs.hub_path))
    installed = install_peppy(kind, arch, inputs)
    write_peppy_home(hub_set, inputs)
    report_set(hub_set, installed, inputs)


def wait_for_peppy(
    inputs: ActionInputs,
    monotonic: Callable[[], float] = time.monotonic,
    sleep: Callable[[float], None] = time.sleep,
) -> None:
    """Wait until the peppy dev build of the job is uploaded. The latest
    release is there before the job starts, so a job that installs it waits
    for nothing."""
    kind = choose_peppy_build(PEPPY_BUILD_POLICY, inputs.trigger.from_fork)
    if kind is not PeppyBuildKind.DEV_BUILD:
        print(
            f"Nothing to wait for: this job installs a `{kind.value}` peppy, not a "
            "dev build."
        )
        return
    set_name = inputs.trigger.set_name
    github = GitHubReader(inputs.github_token)
    found = wait_for_dev_build(
        lambda: look_for_dev_build(set_name, github), monotonic, sleep
    )
    print(
        f"The dev build of peppy branch `{found.branch}` at `{found.commit}` is "
        f"uploaded: {found.run.url}"
    )


# The release subcommand ------------------------------------------------------


def run_release_set(version: str, output: Path) -> None:
    """Record the release set of `version` in `output`, name its hubs in the
    step's `hubs` output, and report it in the log and the job summary."""
    hub_set = read_release_set(version, release_private_hubs_token())
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(release_set_document(hub_set), indent=2) + "\n")
    append_to_runner_file("GITHUB_OUTPUT", f"hubs={hub_names(hub_set)}\n")
    summary = release_set_summary(version, hub_set)
    print(summary, end="")
    print(f"set: {compact_json(release_set_document(hub_set))}")
    append_to_runner_file("GITHUB_STEP_SUMMARY", summary)


# The command line ------------------------------------------------------------


def parse_arguments(argv: Sequence[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=(
            "Without a subcommand, what the hub-ci-peppy action runs: the set "
            "of a hub's CI job, and its peppy. The subcommand serves the peppy "
            "release."
        )
    )
    commands = parser.add_subparsers(dest="command", metavar="subcommand")
    release_set = commands.add_parser(
        "release-set",
        help="Record the hub commits a peppy release tests and tags.",
    )
    release_set.add_argument(
        "--tag", required=True, help="The peppy release (example v0.31.2)."
    )
    release_set.add_argument(
        "--output", required=True, type=Path, help="Where to write the release set."
    )
    return parser.parse_args(argv)


def run_command(arguments: argparse.Namespace) -> None:
    match arguments.command:
        case None:
            inputs = inputs_from_environment()
            if inputs.wait_only:
                wait_for_peppy(inputs)
            else:
                run(inputs)
        case "release-set":
            run_release_set(parse_release_version(arguments.tag), arguments.output)


def main(argv: Sequence[str]) -> int:
    arguments = parse_arguments(argv)
    try:
        run_command(arguments)
    except ResolveError as error:
        print(f"::error::{escape_workflow_command(str(error))}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
