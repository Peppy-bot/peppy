#!/usr/bin/env python3
"""Merge the pull requests of a set together.

A change that spans several repositories lands as pull requests that share one
head branch name, the set name (see .github/actions/hub-ci-peppy/resolve.py).
The CI of each hub pull request tests it with the branches of the set in peppy
and in the other hubs, so the pull requests of a set are green together and
merge together. honez, the transport that peppy builds on, is part of a set
too: the CI of the peppy pull request of a set builds peppy, and the honezd
that it bundles, with the head of honez's branch of the set
(.github/actions/honez-source), so a change of the transport and of its
callers is tested before either merges, and the hubs of the set run that
build. Without a branch of the set in honez, the CI of peppy builds with the
honez commit that the lockfiles of peppy hold. Three other repositories are
part of a set too, so that their `main` and the `main` of the hubs change
together: public-peppy-libs, the libraries that the nodes of the hubs build
on, platform, whose simulation chat drives a stack through the MCP endpoints
that peppy and the hubs serve and shows the viewer page of the simulation,
and peppy-superproject, which holds what spans the repositories: each of them
as a submodule, the scripts and the documentation of the developer workflow,
and the OpenCodeReview review. No hub CI reads their branches of a set: a hub
builds the libraries at the commits that its lockfiles pin, and reads nothing
of the platform or of peppy-superproject.

The `merge-set` commit status is a required check of peppy `dev` and of the
`main` of each other repository of a set, and only the merge-set GitHub App
reports it. Each repository keeps its own other required checks, its
visibility and the review of its code owners:

- A pull request that is alone, because no other repository has a change on
  its branch, gets a green status, and its own merge button merges it. While
  its CI is out of date with its base (see below), its status is pending, and
  its dashboard holds a "Re-run the out-of-date CI" box.
- A pull request of a set gets a pending status, so its merge button stays
  blocked, and a comment, the dashboard, that shows CI and merge readiness.
  Public dashboards list public members and summarize the whole set. Private
  dashboards include all members and the detailed blockers. Each holds a
  "Merge" box, an "Approve" box while a pull request needs an approval the
  bot can give, and a "Re-run the out-of-date CI" box while a run of peppy
  or of a hub of the set is out of date.

A pull request of the set that merged before the rest of it, by its own merge
button or by a merge of the set that stopped part way, stays in the set as
merged: the dashboard lists it with the state `merged`, and the bot keeps its
dashboard in step with the others. A merged pull request from the branch is
part of the set when it was open at the same time as an open pull request of
the set, or as another merged pull request that is part of the set. One that
merged before every pull request of the set opened belongs to an earlier set
of the same name.

Ticking "Merge" asks the bot to merge the set. The bot checks every pull
request of the set, sets the status green on each, checks that GitHub merges
each one, and merges them one after the other, honez first, then peppy, and
peppy-superproject last: the honez commit that peppy was tested with is on
honez `main` before peppy merges. It squashes a platform pull request into one
commit titled as the pull request, as the platform merges each one, and merges
the pull request of each other repository with a merge commit. GitHub commits
each merge separately. The bot rechecks the set and every gate before the first
merge. A transient refusal gets one retry after the remaining set passes the
same checks. On failure the bot restores the gates of the remaining pull
requests, reports the outcome and fails the run.

The bot acts on Merge and Re-run only for the user who opened every pull
request of the set and has write access to every repository of it, or for a
user with the admin role on every repository of the set. The bot acts on
Approve only for an active member of `peppy-core-devs` or `peppy-super-admin`:
it posts an approving review as the merge-set App on each unapproved open pull
request of the set that the requester did not open (skipping drafts, pull
requests targeting another branch, pull requests with changes requested, and
pull requests that already have a standing bot approval). As for any App
approval, a pull request that changes a file with a code owner still needs the
direct approval of that owner, and the bot keeps its own approvals when new
commits are pushed, matching native human approvals in this organisation. The
user who ticked a box is the one who last edited the dashboard. To any other
user who ticks a box, the bot answers why it does nothing.

A user with the admin role on every repository of the set merges it without
the approvals it lacks, as the rulesets let an admin merge a pull request of
their own. The App is a bypass actor, for pull requests, of the rulesets that
require an approval, so the bot enforces the approvals itself: a user
without that role gets no merge of a set that lacks one. The bot reads, for
each pull request that lacks an approval, whether the App bypasses every
ruleset that requires one. When it does not, GitHub refuses the merge of the
App, so that pull request blocks the set for every user, before the bot merges
any pull request of it. A review that requests changes blocks every user.
A required check that has not passed follows the same rule: when the App
bypasses every ruleset that requires the check, the bot enforces the check
itself, and such an admin merges the set without it. A check that a ruleset
requires and the App does not bypass, such as the `test` of the CI, blocks
every user.

A run of the CI of peppy or of a hub is out of date when a job of it ran with
another commit of a branch of the set than the head of that branch, unless that
head differs from the commit by a clean merge of its base alone. A run of peppy
reads honez alone: each of its jobs builds with the honez commit that its first
job chose and recorded. A run of a hub reads peppy and the other hubs, and
reads honez through the peppy dev build of the branch of the set, which carries
the honez it was built with: a new commit of honez's branch makes the run of
peppy out of date, and each hub run that ran its build, a clean merge of honez
`main` into that branch too: a hub job takes no dev build whose run chose its
honez before honez's branch moved. The dev build of `dev`, which a hub runs
when peppy has no branch of the set, reads no branch of honez. The head of a
branch that merged is the head of the pull request that merged it. GitHub
deletes that branch, and a job then reads the base of its repository in its
place: a job that ran that base at a commit that holds the head that merged ran
the change of the branch, so it is not out of date. A run of peppy that starts
once honez's branch merged builds with the head that merged, or with the commit
that the lockfiles of peppy hold when that commit holds it, so it is not out of
date either. A job that ran the branch of the set of a repository that is no
longer part of the set, because that branch was deleted (as when its pull
request closed without a merge), is out of date: the set merges with the base
of that repository, which the job did not run, and a re-run reads that base. A
branch left behind by an earlier set makes no job out of date: it merged before
the set opened, and a re-run reads it all the same. The bot does not ask a pull
request to be up to date with its base, so a branch that merges its base in
does not ask a re-run either: the merge of the set takes in that base all the
same. A hub that tests by project is the exception, as the next paragraph
says. The bot asks git to merge the commit and the base again, in a scratch
repository (GitMerges), and compares the result with the head, so a conflict
resolved by hand or any other change of the branch counts. A job reads the
branches of honez, peppy and the hubs alone, so a change of the
public-peppy-libs, platform or peppy-superproject branch of a set makes no run
out of date. The job of a public hub reads no private hub, so a change of the
branch of a private hub makes no run of a public hub out of date. Every job
that runs the hub-ci-peppy action uploads the set it ran with, its set record,
named after the check run of the job. A job that does not run the action reads
no other repository, so it has no record and is never out of date; nor has the
first job of each hub run, which runs the action with `wait-only` to wait for
the peppy dev build of the set and installs nothing. The first job of each run
of the CI of peppy uploads the honez record of the run, named after its check
run too.

The CI of nodes-hub and of private-nodes-hub (PROJECT_HUBS) tests the head of
a pull request alone, without the commits of `main` that its branch lacks. Git
merges two changes of different files without a conflict, even when the code
of one no longer builds with the other. So the CI of a pull request of these
hubs is out of date too when `main` holds commits that the branch lacks, and
they and the pull request reach a common project. This holds for a pull request
that is alone, and for one from a fork, whose status alone tells it. A project
is a node, a cargo workspace or the libraries of the hub, and the script
project_reach.py of the hub (PROJECT_REACH_SCRIPT) tells which ones a change
reaches. The CI of the hub chooses the tests of a pull request with the same
script. The bot runs the copy on `main`, which has a code owner as this file
does, and never the copy of a pull request. It gives the script the files that
the merge would hold, so a change of a library on `main` reaches a node that
the pull request gives a copy of that library. When the bot cannot compare the
two, it counts them as a common project. The start of the CI run of a push to
`main` of these hubs starts a sync for each open pull request into it, and the
bot compares a pull request with the newest `main` again right before it merges
its set.

Ticking "Re-run" merges the base into each pull request with out-of-date
CI. A push starts CI on the new head. On a conflict, the restricted Claude
CLI of resolve_conflicts.py proposes replacements for the conflicting text.
If the merge cannot be completed safely, the bot reports it and leaves that
branch alone. For a branch that already holds its base, the bot re-runs the
finished stale runs and reports any that are still running. A hub job that
starts while the run of peppy builds again waits for the new dev build (see
resolve.py of the hub-ci-peppy action).

The OpenCodeReview review (in peppy-superproject) reviews the pull
requests of a set in one run. Its GitHub App, the reviewer, keeps one summary
comment on each pull request, with the open findings and the link to the
review, and approves each pull request of the set opened by a member of
`peppy-core-devs` or `peppy-super-admin` when no blocking finding of the set
is open. The last section of the dashboard of a set, "OpenCodeReview", shows
the pull requests that the reviewer approved, as the reviews and the review
decision of GitHub give them. The dashboard of a pull request that is alone has
no such section: GitHub shows the approvals of a pull request that its own
merge button merges. When the head of a pull request moves away from the commit
that the reviewer approved, the bot dismisses that approval before it writes
the `merge-set` status of the new head, unless the head differs from that
commit by a clean merge of its base alone. It does so for a pull request that
is in no set too (one from a fork, or from a branch that no set is named
after), which the reviewer reviews alone and can approve. The bot never
dismisses the review of a person or an approval of the merge-set App.

GitHub sends every event of each repository of a set to the webhook of the
merge-set App (webhook.py, in AWS Lambda), which hands it to the relay
(`relay`). For an event that can change the set, the relay starts the Merge set
workflow of peppy (merge-set.yml) for the branch of the event. The start and
the end of each CI run, a re-run included, are such events, so the dashboard
follows the state of the CI. So is the end of each run of the PR title check
(pr-title), so the dashboard follows that check when a title changes. So are
the reviews, those of the reviewer included, so it follows the approvals. So is
the end of each run of the workflow `OpenCodeReview set` of peppy-superproject
for a pull request of a set, so it follows the `open-code-review` status that
the OpenCodeReview review of the set sets. When the event is a box that a user
ticked, the relay also answers at once on that pull request, with a link to the
run it started. The Merge set workflow runs `sync`, one run at a time for each
set, and for each pull request and each integration branch that is in no set.
`sync` holds no state of its own: it reads the whole set from GitHub on
every run (the branches, the pull requests, their checks, CI runs and reviews,
the records of the runs of peppy and of the hubs, the dashboards and the user
who last edited each one), so a run that GitHub drops from its queue loses
nothing: the next run of the same queue does its work, and finds the same
ticked box.

The decisions are pure functions of their inputs, tested in test_merge_set.py.
The I/O around them is kept thin, in GitHubGateway and GitMerges. Standard
library only: the sync runs on the runner's python3 and git, and the relay in
the Python runtime of AWS Lambda.
"""

from __future__ import annotations

import argparse
import base64
import io
import json
import os
import re
import subprocess
import sys
import tempfile
import time
import traceback
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from collections.abc import Callable, Collection, Mapping, Sequence
from dataclasses import dataclass, replace
from datetime import datetime
from enum import Enum
from pathlib import Path

# resolve.py of the hub-ci-peppy action holds the one model of the hubs, of the
# set name and of the set records, and the GitHub request every script of
# this repository makes.
sys.path.insert(
    0, str(Path(__file__).resolve().parents[1] / "actions" / "hub-ci-peppy")
)
import resolve


class MergeSetError(Exception):
    """A reason this run cannot go on."""


class ApiError(MergeSetError):
    """A GitHub API call that failed."""

    def __init__(
        self,
        action: str,
        status: int | None,
        message: str,
        request_id: str | None = None,
    ):
        prefix = f"HTTP {status}: " if status is not None else ""
        super().__init__(f"{action} failed: {prefix}{message}")
        self.status = status
        self.message = message
        self.request_id = request_id


class MergeRefused(MergeSetError):
    """A refusal of a merge, with a retry only for a possible transient failure."""

    def __init__(self, reason: str, retryable: bool = False):
        super().__init__(reason)
        self.retryable = retryable


# The repositories -----------------------------------------------------------


class MergeMethod(Enum):
    """How GitHub merges a pull request, as its merge endpoint names it."""

    # The commits of the pull request, under a merge commit.
    MERGE = "merge"
    # One commit that holds every change of the pull request.
    SQUASH = "squash"


@dataclass(frozen=True)
class Repository:
    name: str
    # The branch every pull request of a set targets in this repository.
    integration_branch: str
    # The hub this repository is; None for a repository that is not a hub.
    hub: resolve.Hub | None
    # How the bot merges the pull request of a set in this repository.
    merge_method: MergeMethod = MergeMethod.MERGE

    @property
    def full_name(self) -> str:
        return f"{resolve.ORGANISATION}/{self.name}"

    @property
    def url(self) -> str:
        return f"https://github.com/{self.full_name}"

    @property
    def tests_by_project(self) -> bool:
        """Whether the CI of a pull request tests only the projects that the
        pull request reaches, as PROJECT_REACH_SCRIPT of the repository tells
        them."""
        return self.name in PROJECT_HUBS

    @property
    def public(self) -> bool:
        if self.hub is not None:
            return self.hub.visibility is resolve.Visibility.PUBLIC
        return self in (HONEZ, PEPPY, PUBLIC_PEPPY_LIBS)


# The hubs that hold PROJECT_REACH_SCRIPT.
PROJECT_HUBS = frozenset({"nodes-hub", "private-nodes-hub"})
# The one definition, in each of PROJECT_HUBS, of the projects of the hub and
# of the projects that a change reaches. The CI of the hub chooses the tests of
# a pull request with it. It has a code owner, so the bot can run it.
PROJECT_REACH_SCRIPT = ".github/scripts/project_reach.py"

# honez, the transport that peppy builds on. It is no hub: no daemon reads it
# as a repository of nodes. The CI of peppy builds with its branch of a set,
# and the hubs run that build.
HONEZ = Repository("honez", resolve.HONEZ_MAIN_BRANCH, None)
PEPPY = Repository("peppy", resolve.PEPPY_DEV_BRANCH, None)
# The libraries that the nodes of the hubs build on. No hub CI reads its branch
# of a set.
PUBLIC_PEPPY_LIBS = Repository("public-peppy-libs", "main", None)
# The platform, whose studio chat drives a stack through the MCP endpoints
# that peppy and the hubs serve and shows the viewer page of the simulation. No
# hub CI reads it. Each commit of its `main` is one squashed pull request, so
# that a deploy names one change.
PLATFORM = Repository("platform", "main", None, MergeMethod.SQUASH)

# The superproject, which holds what spans the repositories: each of them as
# a submodule, the scripts and the documentation of the developer workflow,
# and the OpenCodeReview review. No hub CI reads it.
SUPERPROJECT = Repository("peppy-superproject", "main", None)

# Every repository a set can span, in the order the bot merges them: honez
# first, so that peppy never merges a change tested with a honez commit that
# is not on honez `main`, then peppy, then public-peppy-libs, which the hubs
# build on, then the hubs in the order of their repository ids, then platform,
# which uses what they serve, then peppy-superproject, which describes them
# all. The order is fixed, so every report of a merge reads the same way.
REPOSITORIES = (
    HONEZ,
    PEPPY,
    PUBLIC_PEPPY_LIBS,
    *(Repository(hub.name, resolve.HUB_MAIN_BRANCH, hub) for hub in resolve.HUBS),
    PLATFORM,
    SUPERPROJECT,
)
REPOSITORIES_BY_NAME = {repository.name: repository for repository in REPOSITORIES}


def repository_named(name: str) -> Repository:
    repository = REPOSITORIES_BY_NAME.get(name)
    if repository is None:
        names = ", ".join(REPOSITORIES_BY_NAME)
        raise MergeSetError(
            f"`{name}` is not a repository a set spans; the repositories are {names}"
        )
    return repository


def repository_of_full_name(full_name: str) -> Repository | None:
    """The repository that `<organisation>/<name>` names, if a set spans it."""
    organisation, _, name = full_name.partition("/")
    if organisation.casefold() != resolve.ORGANISATION.casefold():
        return None
    return REPOSITORIES_BY_NAME.get(name)


def repository_list() -> str:
    """Every repository of a set, comma-separated: the `repositories` of the
    token of the sync, which reaches all of them."""
    return ",".join(repository.name for repository in REPOSITORIES)


# The OpenCodeReview review, as the bot and the review job of
# peppy-superproject both name it.

# The repository whose workflow `OpenCodeReview set` reviews each set. It is a
# repository of a set too.
REVIEW_REPOSITORY = SUPERPROJECT
# The reviewer: the bot user of the GitHub App of the review, which approves
# each pull request of a set when no finding of the set is open.
REVIEWER_LOGIN = "peppy-open-code-review[bot]"


# The gate --------------------------------------------------------------------

# The commit status the rulesets require, which only the merge-set App reports.
STATUS_CONTEXT = "merge-set"
# The most characters GitHub keeps of a commit status description.
STATUS_DESCRIPTION_LIMIT = 140


@dataclass(frozen=True)
class Gate:
    """The `merge-set` status of a head commit."""

    state: str
    description: str
    target_url: str | None


def status_description(text: str) -> str:
    if len(text) <= STATUS_DESCRIPTION_LIMIT:
        return text
    return text[: STATUS_DESCRIPTION_LIMIT - 1] + "…"


def alone_gate(set_name: str) -> Gate:
    return Gate(
        "success",
        status_description(
            f"Alone: no other repository has a change on the branch {set_name}"
        ),
        None,
    )


def member_gate(set_name: str, dashboard_url: str) -> Gate:
    return Gate(
        "pending",
        status_description(
            f"Part of the set {set_name}: merge it with the others from the "
            "merge-set comment"
        ),
        dashboard_url,
    )


def out_of_date_gate(
    pull_request: PullRequest, changes: BaseChanges, dashboard_url: str | None
) -> Gate:
    """The gate of a pull request that its own merge button merges, while its
    CI is out of date with its base."""
    base = pull_request.base_branch
    if changes.projects is None:
        reason = f"{base} holds commits that it lacks"
    else:
        projects = named([project_name(name) for name in changes.projects], "project")
        commits = named([commit.name for commit in changes.commits], "commit")
        reason = f"{base} changed {projects}" + (f" ({commits})" if commits else "")
    return Gate(
        "pending",
        status_description(
            f"CI out of date: merge {base} into the branch, since {reason}"
        ),
        dashboard_url,
    )


def merging_gate(set_name: str, requester: str, run_url: str) -> Gate:
    return Gate(
        "success",
        status_description(f"Merging with the set {set_name}, as @{requester} asked"),
        run_url,
    )


# The event -------------------------------------------------------------------


@dataclass(frozen=True)
class Event:
    """The pull request or the branch an event of a repository is about."""

    repository: Repository
    branch: str
    pull_request: int | None
    from_fork: bool

    @property
    def set_name(self) -> str | None:
        return set_name_of(self.branch, self.from_fork)

    @property
    def moves_the_base(self) -> bool:
        """Whether the event is a push to the integration branch of a hub that
        tests by project (base_push_subject)."""
        return (
            self.repository.tests_by_project
            and self.branch == self.repository.integration_branch
            and self.pull_request is None
            and not self.from_fork
        )


def set_name_of(branch: str, from_fork: bool) -> str | None:
    """The set of a branch: the branch, unless it is in a fork or is an
    integration branch, which no set is named after."""
    if from_fork or branch in resolve.BRANCHES_WITHOUT_SET_NAME:
        return None
    return branch


def parse_pull_request_number(text: str) -> int | None:
    if not text:
        return None
    if not text.isdigit():
        raise MergeSetError(f"a pull request number is digits, got `{text}`")
    return int(text)


def parse_event(
    repository: str, branch: str, head_repository: str, pull_request: str
) -> Event:
    """The event the relay names in the inputs of the Merge set workflow."""
    if not branch:
        raise MergeSetError("the event names no branch")
    event_repository = repository_named(repository)
    return Event(
        repository=event_repository,
        branch=branch,
        pull_request=parse_pull_request_number(pull_request),
        from_fork=head_repository.casefold() != event_repository.full_name.casefold(),
    )


@dataclass(frozen=True)
class RelaySubject:
    """What an event payload says about the pull request or branch it is
    about. A comment names its pull request alone: the relay reads the branch
    of that pull request."""

    pull_request: int | None
    branch: str | None
    head_repository: str | None
    # The repository of the set that the event is about, when it is not the
    # repository of the event: the end of a run of the OpenCodeReview review
    # of a set, in REVIEW_REPOSITORY, is about the pull request that the name
    # of the run gives.
    repository: Repository | None = None


def relay_subject(
    event_name: str, payload: Mapping, bot_login: str
) -> RelaySubject | None:
    """The subject of a webhook event that can change a set; None for every
    other event. `bot_login` is the login of the merge-set App, which alone
    writes the dashboards."""
    try:
        match event_name:
            case "pull_request":
                return pull_request_subject(payload)
            case "pull_request_review":
                return review_subject(payload)
            case "issue_comment":
                return dashboard_edit_subject(payload, bot_login)
            case "workflow_run":
                return workflow_run_subject(payload)
            case "delete":
                return deleted_branch_subject(payload)
            case _:
                return None
    except (KeyError, TypeError, IndexError) as error:
        raise MergeSetError(f"the `{event_name}` event lacks {error}") from error


# The actions of a pull request that can change its set: it opens, gets a new
# head, closes, reopens, becomes a draft or ready for review, or moves onto
# another base branch (an edit whose `changes` name the base).
PULL_REQUEST_ACTIONS = frozenset(
    {
        "opened",
        "reopened",
        "synchronize",
        "closed",
        "ready_for_review",
        "converted_to_draft",
        "edited",
    }
)

# The actions of a review that change the approvals of its pull request.
REVIEW_ACTIONS = frozenset({"submitted", "dismissed"})

# GitHub sends `requested` when a CI run starts, and not when it is re-run: the
# start of a re-run comes as `in_progress`, of a run attempt after the first.
# The `in_progress` of a first attempt adds nothing to its `requested`, so the
# relay drops it.
CI_RUN_ACTIONS = frozenset({"requested", "in_progress", "completed"})


def is_into_default_branch(payload: Mapping) -> bool:
    """Whether the pull request of the event is into the default branch of its
    repository: the one branch that the rulesets require the `merge-set` check
    on."""
    return (
        payload["pull_request"]["base"]["ref"]
        == payload["repository"]["default_branch"]
    )


def pull_request_subject(payload: Mapping) -> RelaySubject | None:
    action = payload["action"]
    if action not in PULL_REQUEST_ACTIONS or not is_into_default_branch(payload):
        return None
    if action == "edited" and (payload.get("changes") or {}).get("base") is None:
        return None
    return subject_of_pull_request(payload["pull_request"])


def subject_of_pull_request(item: Mapping) -> RelaySubject:
    head = item["head"]
    return RelaySubject(
        pull_request=item["number"],
        branch=head["ref"],
        head_repository=(head.get("repo") or {}).get("full_name"),
    )


def review_subject(payload: Mapping) -> RelaySubject | None:
    if payload["action"] not in REVIEW_ACTIONS or not is_into_default_branch(payload):
        return None
    return subject_of_pull_request(payload["pull_request"])


def dashboard_edit_subject(payload: Mapping, bot_login: str) -> RelaySubject | None:
    """A user's edit of a dashboard, where the user ticks its boxes: the one
    comment event that can change a set. The edits of the bot itself start
    nothing. It names its pull request alone."""
    comment = payload["comment"]
    if (
        payload["action"] != "edited"
        or payload["issue"].get("pull_request") is None
        or comment["user"]["login"] != bot_login
        or payload["sender"]["type"] == "Bot"
        or not comment["body"].startswith(DASHBOARD_MARKER)
    ):
        return None
    return RelaySubject(payload["issue"]["number"], None, None)


def body_before_edit(payload: Mapping) -> str:
    """The text of the comment of an edit event from before the edit. An edit
    event without that text did not change the text."""
    before = ((payload.get("changes") or {}).get("body") or {}).get("from")
    return payload["comment"]["body"] if before is None else before


def workflow_run_subject(payload: Mapping) -> RelaySubject | None:
    """The start or the end of a CI run, the end of a run of the PR title
    check, or the end of a run of the OpenCodeReview review of a set. The
    review runs in REVIEW_REPOSITORY alone, whose own CI and title check are
    those of a repository of a set. A run of any other workflow changes no
    set."""
    workflow = payload["workflow"]["name"]
    if workflow == CI_WORKFLOW:
        return ci_run_subject(payload)
    if workflow == TITLE_CHECK_WORKFLOW:
        return title_check_run_subject(payload)
    if workflow == OPEN_CODE_REVIEW_WORKFLOW and is_review_repository(
        payload["repository"]["full_name"]
    ):
        return open_code_review_run_subject(payload)
    return None


def base_push_subject(payload: Mapping) -> RelaySubject | None:
    """The start of the CI run of a push to the integration branch of a hub
    that tests by project, by a merge or by a commit pushed to it. The push can
    make the CI of each open pull request of the hub out of date. The subject
    names that branch, and its sync starts one for each of them."""
    repository = repository_of_full_name(payload["repository"]["full_name"])
    if (
        repository is None
        or not repository.tests_by_project
        or payload["action"] != "requested"
        or payload["workflow_run"]["head_branch"] != repository.integration_branch
    ):
        return None
    return RelaySubject(None, repository.integration_branch, repository.full_name)


def ci_run_subject(payload: Mapping) -> RelaySubject | None:
    """The start or the end of a CI run of a pull request, or the start of the
    CI run of a push to an integration branch."""
    action = payload["action"]
    run = payload["workflow_run"]
    if run["event"] == "push":
        return base_push_subject(payload)
    if (
        run["event"] != "pull_request"
        or action not in CI_RUN_ACTIONS
        or (action == "in_progress" and run["run_attempt"] == 1)
    ):
        return None
    return subject_of_run(run)


def title_check_run_subject(payload: Mapping) -> RelaySubject | None:
    """The end of a run of the PR title check of a pull request, which runs on
    `pull_request_target`. The relay hands on the end alone: the check ends
    within seconds of its start, and the sync reads its state when it runs."""
    run = payload["workflow_run"]
    if payload["action"] != "completed" or run["event"] != "pull_request_target":
        return None
    return subject_of_run(run)


def open_code_review_run_subject(payload: Mapping) -> RelaySubject | None:
    """The end of a run of the OpenCodeReview review of a set: the pull
    request of its event, as the name of the run gives it, whose branch the
    relay reads, as for a comment. The run posts on each pull request of the
    set, which is the set of that branch or a pull request alone, so the sync
    of that branch reads each status that the run set. The relay hands on the
    end alone. A run whose plan skipped it (an event of another sender)
    changes nothing, so it starts no sync, and nor does a run whose name has
    another form or names a repository that no set spans."""
    run = payload["workflow_run"]
    if (
        payload["action"] != "completed"
        or run["event"] != OPEN_CODE_REVIEW_EVENT
        or run["conclusion"] == "skipped"
    ):
        return None
    named = OPEN_CODE_REVIEW_RUN_NAME.fullmatch(run["display_title"])
    if named is None:
        return None
    repository = REPOSITORIES_BY_NAME.get(named["repository"])
    if repository is None:
        return None
    return RelaySubject(int(named["number"]), None, None, repository)


def is_review_repository(full_name: str) -> bool:
    return full_name.casefold() == REVIEW_REPOSITORY.full_name.casefold()


def subject_of_run(run: Mapping) -> RelaySubject:
    """The pull request of a workflow run. GitHub lists none for a run of a pull
    request from a fork, nor for a run on `pull_request_target`, so the subject
    of such a run is its head branch alone."""
    pull_requests = run.get("pull_requests") or []
    return RelaySubject(
        pull_request=pull_requests[0]["number"] if pull_requests else None,
        branch=run["head_branch"],
        head_repository=(run.get("head_repository") or {}).get("full_name"),
    )


def deleted_branch_subject(payload: Mapping) -> RelaySubject | None:
    if payload["ref_type"] != "branch":
        return None
    return RelaySubject(None, payload["ref"], payload["repository"]["full_name"])


# The pull requests and the set ------------------------------------------------


@dataclass(frozen=True)
class PullRequest:
    repository: Repository
    number: int
    url: str
    title: str
    # The login of the user who opened the pull request; None when GitHub
    # names no user.
    author: str | None
    is_open: bool
    created_at: datetime
    # None while it has not merged.
    merged_at: datetime | None
    draft: bool
    head_commit: str
    head_branch: str
    base_branch: str
    base_commit: str
    from_fork: bool

    @property
    def merged(self) -> bool:
        return self.merged_at is not None

    @property
    def label(self) -> str:
        return f"{self.repository.name}#{self.number}"

    @property
    def reference(self) -> str:
        """The pull request as GitHub links it from any repository."""
        return f"{self.repository.full_name}#{self.number}"

    @property
    def link(self) -> str:
        """The label of the pull request, linked to it."""
        return f"[{self.label}]({self.url})"


def parse_pull_request(repository: Repository, item: Mapping) -> PullRequest:
    """A pull request as the REST API returns it, in a list or alone."""
    head_repository = (item["head"].get("repo") or {}).get("full_name")
    merged_at = item.get("merged_at")
    return PullRequest(
        repository=repository,
        number=item["number"],
        url=item["html_url"],
        title=item["title"],
        author=(item.get("user") or {}).get("login"),
        is_open=item["state"] == "open",
        created_at=resolve.parse_github_time(item["created_at"]),
        merged_at=None if merged_at is None else resolve.parse_github_time(merged_at),
        draft=bool(item.get("draft")),
        head_commit=item["head"]["sha"],
        head_branch=item["head"]["ref"],
        base_branch=item["base"]["ref"],
        base_commit=item["base"]["sha"],
        from_fork=head_repository != item["base"]["repo"]["full_name"],
    )


@dataclass(frozen=True)
class Member:
    """A repository of the set that has a change on the branch of the set
    that did not merge yet."""

    repository: Repository
    # The head of the branch of the set in this repository.
    head: str
    # Its open pull requests from the branch. A member that can merge has one.
    open_pull_requests: tuple[PullRequest, ...]

    @property
    def pull_request(self) -> PullRequest | None:
        if len(self.open_pull_requests) == 1:
            return self.open_pull_requests[0]
        return None


@dataclass(frozen=True)
class MergedMember:
    """A repository of the set whose change merged before the rest of the
    set. GitHub deleted its branch of the set, or the branch is left at the
    head that merged."""

    repository: Repository
    # Its pull requests from the branch that merged into its integration
    # branch as part of the set, in the order they merged.
    pull_requests: tuple[PullRequest, ...]

    @property
    def head(self) -> str:
        """The head of the newest merge, which holds the older ones."""
        return self.pull_requests[-1].head_commit


@dataclass(frozen=True)
class SetState:
    name: str
    # Ordered as REPOSITORIES.
    members: tuple[Member, ...]
    # Ordered as REPOSITORIES. A repository is a member or merged, not both.
    merged: tuple[MergedMember, ...]
    # The repositories that still hold the branch of a pull request that
    # merged it before every open pull request of the set opened: a branch
    # left behind by an earlier set of the same name, not a change of this
    # set.
    left_behind: tuple[Repository, ...]

    @property
    def is_alone(self) -> bool:
        """Whether fewer than two repositories have a change of the set left
        to merge. The merged members do not count."""
        return len(self.members) < 2

    @property
    def private_count(self) -> int:
        return sum(
            not member.repository.public for member in (*self.members, *self.merged)
        )

    def summarize_for(self, destination: PullRequest) -> bool:
        return destination.repository.public and self.private_count > 0

    def open_pull_requests(self) -> list[PullRequest]:
        return [
            pull_request
            for member in self.members
            for pull_request in member.open_pull_requests
        ]

    def merged_pull_requests(self) -> list[PullRequest]:
        return [
            pull_request
            for merged in self.merged
            for pull_request in merged.pull_requests
        ]

    def member_of(self, repository: Repository) -> Member | None:
        return next(
            (member for member in self.members if member.repository is repository),
            None,
        )


def is_left_behind(head: str, pull_requests: Sequence[PullRequest]) -> bool:
    """Whether the branch at `head` is the branch of a merged pull request, as
    that pull request merged it. GitHub deletes the branch of a merged pull
    request in every repository of a set, so a branch still there is one the
    deletion missed, not a change that waits for its merge."""
    closed = [
        pull_request for pull_request in pull_requests if not pull_request.is_open
    ]
    if not closed:
        return False
    newest = max(closed, key=lambda pull_request: pull_request.number)
    return newest.merged and newest.head_commit == head


def merged_while_the_set_was_open(
    open_pull_requests: Sequence[PullRequest],
    merged_pull_requests: Sequence[PullRequest],
) -> list[PullRequest]:
    """The merged pull requests that are part of the set, in the order they
    merged: each one merged after an open pull request of the set opened, or
    after another merged pull request that is part of the set opened, so the
    two were open at the same time. A set with no open pull request has
    none."""
    if not open_pull_requests:
        return []
    set_opened = min(pull_request.created_at for pull_request in open_pull_requests)
    newest_first = sorted(
        merged_pull_requests,
        key=lambda pull_request: pull_request.merged_at,
        reverse=True,
    )
    in_the_set = []
    for pull_request in newest_first:
        if pull_request.merged_at < set_opened:
            break
        in_the_set.append(pull_request)
        set_opened = min(set_opened, pull_request.created_at)
    return in_the_set[::-1]


def choose_set(
    name: str,
    heads: Mapping[Repository, str | None],
    pull_requests: Mapping[Repository, Sequence[PullRequest]],
) -> SetState:
    """The set named `name`, from the head of its branch in each repository
    (None where there is no such branch) and the pull requests from that
    branch in each repository, open, closed and merged."""
    own = {
        repository: [
            pull_request
            for pull_request in pull_requests[repository]
            if not pull_request.from_fork and pull_request.head_branch == name
        ]
        for repository in REPOSITORIES
    }
    open_ones = {
        repository: tuple(
            pull_request for pull_request in own[repository] if pull_request.is_open
        )
        for repository in REPOSITORIES
    }
    merged_in_the_set = merged_while_the_set_was_open(
        [pull_request for found in open_ones.values() for pull_request in found],
        [
            pull_request
            for repository in REPOSITORIES
            for pull_request in own[repository]
            if pull_request.merged
            and pull_request.base_branch == repository.integration_branch
        ],
    )
    members, merged, left_behind = [], [], []
    for repository in REPOSITORIES:
        head = heads[repository]
        merged_here = tuple(
            pull_request
            for pull_request in merged_in_the_set
            if pull_request.repository is repository
        )
        if head is not None and (
            open_ones[repository] or not is_left_behind(head, own[repository])
        ):
            members.append(Member(repository, head, open_ones[repository]))
        elif merged_here:
            merged.append(MergedMember(repository, merged_here))
        elif head is not None:
            left_behind.append(repository)
    return SetState(name, tuple(members), tuple(merged), tuple(left_behind))


# The checks, the reviews and the rules --------------------------------------


@dataclass(frozen=True)
class RequiredCheck:
    context: str
    # The App that must report the check; None when any may.
    integration_id: int | None


@dataclass(frozen=True)
class BranchRules:
    """What the rulesets of an integration branch require of a pull request
    before it merges, the `merge-set` check aside."""

    # Each required check, with the ids of the rulesets that require it.
    required_checks: Mapping[RequiredCheck, tuple[int, ...]]
    # Whether the pull request must be up to date with its base.
    strict: bool
    # The rulesets whose pull request rule requires an approval, by id.
    approval_rulesets: tuple[int, ...]
    allowed_methods: frozenset[MergeMethod] = frozenset(MergeMethod)
    # A blocked merge state alone cannot tell these apart from a waiver.
    unverified: tuple[str, ...] = ()


def requires_approval(pull_request_rule: Mapping) -> bool:
    parameters = pull_request_rule["parameters"]
    return bool(
        parameters.get("required_approving_review_count")
        or parameters.get("require_code_owner_review")
        or parameters.get("required_reviewers")
    )


def parse_branch_rules(rules: Sequence[Mapping]) -> BranchRules:
    """The rules of a branch as `GET /repos/{repo}/rules/branches/{branch}`
    lists them, one entry per rule of each ruleset that applies."""
    checks: dict[RequiredCheck, list[int]] = {}
    strict = False
    approval_rulesets: list[int] = []
    methods = set(MergeMethod)
    unverified = set()
    for rule in rules:
        kind = rule["type"]
        if kind == "pull_request":
            params = rule["parameters"]
            if requires_approval(rule) and rule["ruleset_id"] not in approval_rulesets:
                approval_rulesets.append(rule["ruleset_id"])
            if "allowed_merge_methods" in params:
                methods = {
                    method
                    for method in methods
                    if method.value in params["allowed_merge_methods"]
                }
            if params.get("required_review_thread_resolution"):
                unverified.add("required_review_thread_resolution")
        elif kind == "required_linear_history":
            methods.discard(MergeMethod.MERGE)
        elif kind not in {
            "deletion",
            "non_fast_forward",
            "creation",
            "required_status_checks",
        }:
            unverified.add(kind)
        if kind != "required_status_checks":
            continue
        parameters = rule["parameters"]
        strict = strict or bool(parameters.get("strict_required_status_checks_policy"))
        for check in parameters["required_status_checks"]:
            required = RequiredCheck(check["context"], check.get("integration_id"))
            if required.context == STATUS_CONTEXT:
                continue
            rulesets = checks.setdefault(required, [])
            if rule["ruleset_id"] not in rulesets:
                rulesets.append(rule["ruleset_id"])
    return BranchRules(
        {check: tuple(rulesets) for check, rulesets in checks.items()},
        strict,
        tuple(approval_rulesets),
        frozenset(methods),
        tuple(sorted(unverified)),
    )


# The values of `current_user_can_bypass` that let the App merge a pull request
# the ruleset blocks.
BYPASSING_VALUES = frozenset({"always", "pull_requests_only", "exempt"})


@dataclass(frozen=True)
class RulesetBypass:
    """Whether the App bypasses a ruleset when it merges a pull request."""

    name: str
    bypassed: bool


def parse_ruleset_bypass(ruleset: Mapping) -> RulesetBypass:
    """A ruleset as `GET /repos/{repo}/rulesets/{id}` gives it to the App,
    whose bypass `current_user_can_bypass` names. A ruleset that does not name
    it is not bypassed."""
    return RulesetBypass(
        name=ruleset["name"],
        bypassed=ruleset.get("current_user_can_bypass") in BYPASSING_VALUES,
    )


class CheckState(Enum):
    PASSED = "passed"
    FAILED = "failed"
    RUNNING = "running"
    MISSING = "missing"


@dataclass(frozen=True)
class CheckRun:
    id: int
    name: str
    app_id: int | None
    completed: bool
    conclusion: str | None


@dataclass(frozen=True)
class CommitStatus:
    context: str
    state: str
    description: str
    target_url: str | None
    # The login of the user or of the bot user of the App that created it.
    creator: str | None


# The check run conclusions GitHub accepts for a required check. A job that
# its `if` skips concludes `skipped`.
PASSING_CONCLUSIONS = frozenset({"success", "neutral", "skipped"})


def parse_check_runs(items: Sequence[Mapping]) -> list[CheckRun]:
    return [
        CheckRun(
            id=item["id"],
            name=item["name"],
            app_id=(item.get("app") or {}).get("id"),
            completed=item["status"] == "completed",
            conclusion=item.get("conclusion"),
        )
        for item in items
    ]


def parse_statuses(items: Sequence[Mapping]) -> list[CommitStatus]:
    """The statuses of a commit, newest first, as GitHub lists them."""
    return [
        CommitStatus(
            context=item["context"],
            state=item["state"],
            description=item.get("description") or "",
            target_url=item.get("target_url"),
            creator=(item.get("creator") or {}).get("login"),
        )
        for item in items
    ]


def run_state(completed: bool, conclusion: str | None) -> CheckState:
    """The state of a check run or of a workflow run."""
    if not completed:
        return CheckState.RUNNING
    if conclusion in PASSING_CONCLUSIONS:
        return CheckState.PASSED
    return CheckState.FAILED


# The suffix of the login of the bot user of a GitHub App, after the slug of
# the App. A login of a user holds no bracket.
BOT_LOGIN_SUFFIX = "[bot]"


def bot_app_slug(login: str) -> str | None:
    """The slug of the App whose bot user has the login; None for the login
    of a user."""
    if not login.endswith(BOT_LOGIN_SUFFIX):
        return None
    return login.removesuffix(BOT_LOGIN_SUFFIX) or None


def status_answers(
    check: RequiredCheck, status: CommitStatus, creator_apps: Mapping[str, int]
) -> bool:
    """Whether a commit status answers a required check: it has the context of
    the check, and, when the check names an App, the bot user of that App
    created it. `creator_apps` gives the App of each bot creator, by login."""
    if status.context != check.context:
        return False
    if check.integration_id is None:
        return True
    return (
        status.creator is not None
        and creator_apps.get(status.creator) == check.integration_id
    )


def required_check_state(
    check: RequiredCheck,
    runs: Sequence[CheckRun],
    statuses: Sequence[CommitStatus],
    creator_apps: Mapping[str, int],
) -> CheckState:
    """The state of a required check on a commit: its newest check run, else
    its newest commit status, of the App that the check names. A user with
    write access can create a status of any context, so a status of another
    creator does not answer a check that names an App, as GitHub does not
    count it for the ruleset either. `creator_apps` gives the App of each bot
    creator of the statuses, by login (creator_apps_of)."""
    matching = [
        run
        for run in runs
        if run.name == check.context
        and (check.integration_id is None or run.app_id == check.integration_id)
    ]
    if matching:
        newest = max(matching, key=lambda run: run.id)
        return run_state(newest.completed, newest.conclusion)
    status = next(
        (status for status in statuses if status_answers(check, status, creator_apps)),
        None,
    )
    if status is None:
        return CheckState.MISSING
    if status.state == "success":
        return CheckState.PASSED
    if status.state == "pending":
        return CheckState.RUNNING
    return CheckState.FAILED


def current_gate(statuses: Sequence[CommitStatus], bot_login: str) -> Gate | None:
    """The newest `merge-set` status the bot reported on a commit."""
    for status in statuses:
        if status.context == STATUS_CONTEXT and status.creator == bot_login:
            return Gate(status.state, status.description, status.target_url)
    return None


class ReviewDecision(Enum):
    APPROVED = "APPROVED"
    CHANGES_REQUESTED = "CHANGES_REQUESTED"
    REVIEW_REQUIRED = "REVIEW_REQUIRED"
    # No rule asks for a review.
    NOT_REQUIRED = "NOT_REQUIRED"


def parse_review_decision(value: str | None) -> ReviewDecision:
    """The `reviewDecision` of a pull request, which GraphQL gives as null
    when no rule asks for a review."""
    if value is None:
        return ReviewDecision.NOT_REQUIRED
    try:
        return ReviewDecision(value)
    except ValueError as error:
        raise MergeSetError(f"`{value}` is not a review decision") from error


# The CI runs -----------------------------------------------------------------

# The name of the one CI workflow of each repository of a set, whose runs the
# relay hands on.
CI_WORKFLOW = "Tests"
# The name of the workflow of the PR title check of each repository of a set
# (.github/actions/pr-title), whose ends the relay hands on: a change of a
# title can pass or fail that check.
TITLE_CHECK_WORKFLOW = "pr-title"
# The name of the workflow of the OpenCodeReview review of a set
# (open-code-review-set.yml of REVIEW_REPOSITORY), whose ends the relay
# hands on: the review sets the `open-code-review` status of each head that it
# read. The review runs on the event `repository_dispatch` that the workflow
# `OpenCodeReview` of the repository of a pull request sends, and GitHub lists
# no pull request for it, so its `run-name` names the pull request of the event
# (OPEN_CODE_REVIEW_RUN_NAME).
OPEN_CODE_REVIEW_WORKFLOW = "OpenCodeReview set"
OPEN_CODE_REVIEW_EVENT = "repository_dispatch"
OPEN_CODE_REVIEW_RUN_NAME = re.compile(
    r"\AOpenCodeReview of (?P<repository>[A-Za-z0-9._-]+)#(?P<number>[1-9][0-9]*)\Z"
)


@dataclass(frozen=True)
class CiRun:
    """The newest run of the CI workflow of the head commit of a pull
    request."""

    url: str
    # Passed, failed or running.
    state: CheckState


def ci_workflow_ids(
    repository: Repository, workflows: Sequence[Mapping]
) -> frozenset[int]:
    """The ids of the workflows of the repository named as the CI workflow,
    as the workflow_run trigger finds them: by the name of the workflow. A run
    carries the `run-name` of its workflow as its own name, so the runs are
    matched by the id of their workflow."""
    ids = frozenset(
        workflow["id"] for workflow in workflows if workflow["name"] == CI_WORKFLOW
    )
    if not ids:
        raise MergeSetError(
            f"{repository.name} has no workflow named {CI_WORKFLOW}: the "
            "merge-set bot reads the CI of a pull request from it"
        )
    return ids


def latest_ci_run(
    runs: Sequence[Mapping], ci_workflows: frozenset[int]
) -> CiRun | None:
    """The newest run of the CI workflow among the runs of a head commit;
    None when the CI has not started on it. A re-run keeps its run id."""
    ci_runs = [run for run in runs if run["workflow_id"] in ci_workflows]
    if not ci_runs:
        return None
    newest = max(ci_runs, key=lambda run: run["id"])
    return CiRun(
        url=newest["html_url"],
        state=run_state(newest["status"] == "completed", newest.get("conclusion")),
    )


# The set records of the runs --------------------------------------------------


@dataclass(frozen=True)
class TestedRef:
    ref: str
    commit: str


@dataclass(frozen=True)
class TestedSet:
    """What one job of a run of a hub or of peppy ran with, as its record
    says: the set record of a hub job, or the honez record of a run of
    peppy."""

    hubs: Mapping[str, TestedRef]
    # The peppy branch and commit of the dev build it ran; None for any other
    # peppy, which no branch of a set gives, and for a job of peppy itself.
    peppy: TestedRef | None
    # The honez that a job of peppy built with, or that the peppy dev build
    # of a hub job was built with; None when no record names it.
    honez: TestedRef | None = None

    def honez_of_the_set(self, set_name: str) -> TestedRef | None:
        """The honez the job ran, when it reads honez's branch of the set: a
        job of peppy does, and a hub job does through the dev build of
        peppy's branch of the set. The dev build of another branch, `dev`,
        is built with the honez that the lockfiles of peppy hold, whatever
        the set."""
        if self.peppy is not None and self.peppy.ref != set_name:
            return None
        return self.honez


def parse_tested_ref(owner: str, entry: object) -> TestedRef:
    if (
        not isinstance(entry, Mapping)
        or not isinstance(entry.get("ref"), str)
        or not isinstance(entry.get("commit"), str)
        or not resolve.COMMIT_PATTERN.fullmatch(entry["commit"])
    ):
        raise MergeSetError(
            f"the set record names {owner} as {json.dumps(entry)}, not as "
            '{"ref": "<branch>", "commit": "<40 hex>"}'
        )
    return TestedRef(entry["ref"], entry["commit"])


def parse_tested_set(text: str) -> TestedSet:
    """A set record, the `set` output of the hub-ci-peppy action."""
    try:
        document = json.loads(text)
    except json.JSONDecodeError as error:
        raise MergeSetError(f"the set record is not JSON: {error}") from error
    if (
        not isinstance(document, Mapping)
        or not isinstance(document.get("hubs"), Mapping)
        or not isinstance(document.get("peppy"), Mapping)
    ):
        raise MergeSetError(f"the set record has no `hubs` and `peppy`: {text}")
    peppy = document["peppy"]
    honez = peppy.get("honez")
    return TestedSet(
        hubs={
            name: parse_tested_ref(name, entry)
            for name, entry in document["hubs"].items()
        },
        peppy=(
            parse_tested_ref("peppy", peppy)
            if peppy.get("build") == resolve.PeppyBuildKind.DEV_BUILD.value
            else None
        ),
        honez=None if honez is None else parse_tested_ref("honez", honez),
    )


def tested_set_of_honez_record(record: resolve.HonezRecord) -> TestedSet:
    """What each job of a run of peppy ran with, as the honez record of the
    run says: honez alone."""
    return TestedSet(
        hubs={},
        peppy=None,
        honez=TestedRef(record.source.ref, record.source.commit),
    )


@dataclass(frozen=True)
class JobRecord:
    job: str
    # None when the record expired: nothing tells what the job ran with.
    tested: TestedSet | None


@dataclass(frozen=True)
class RecordedRun:
    """The latest run of one workflow of the head commit of a pull request of
    a hub or of peppy, with the record of each of its latest jobs that has
    one."""

    repository: Repository
    id: int
    name: str
    url: str
    completed: bool
    records: tuple[JobRecord, ...]


@dataclass(frozen=True)
class Artifact:
    name: str
    expired: bool
    download_url: str


def latest_run_of_each_workflow(runs: Sequence[Mapping]) -> list[Mapping]:
    """The newest run of each workflow, by workflow id. A re-run keeps its run
    id, and a new run of the same commit (a reopened pull request) gets a
    higher one."""
    newest: dict[int, Mapping] = {}
    for run in runs:
        known = newest.get(run["workflow_id"])
        if known is None or run["id"] > known["id"]:
            newest[run["workflow_id"]] = run
    return sorted(newest.values(), key=lambda run: run["id"])


def recorded_jobs(
    jobs: Sequence[Mapping],
    artifacts: Sequence[Artifact],
    artifact_name: Callable[[int], str],
) -> list[tuple[str, Artifact]]:
    """Each latest job of a run that uploaded a record, with its record.
    `artifact_name` names the record of a job by the id of its check run. A
    job re-run in a later attempt gets a new id, so the id of each latest job
    names the record of the attempt whose result counts."""
    by_name = {artifact.name: artifact for artifact in artifacts}
    recorded = []
    for job in jobs:
        artifact = by_name.get(artifact_name(job["id"]))
        if artifact is not None:
            recorded.append((job["name"], artifact))
    return recorded


def parse_artifacts(items: Sequence[Mapping]) -> list[Artifact]:
    return [
        Artifact(
            name=item["name"],
            expired=item["expired"],
            download_url=item["archive_download_url"],
        )
        for item in items
    ]


def set_record_of_bundle(bundle: bytes) -> str:
    """The set record in the zip GitHub serves an artifact as."""
    with zipfile.ZipFile(io.BytesIO(bundle)) as archive:
        if resolve.SET_RECORD_FILE not in archive.namelist():
            raise MergeSetError(
                f"the set record artifact holds {', '.join(archive.namelist())}, "
                f"not {resolve.SET_RECORD_FILE}"
            )
        return archive.read(resolve.SET_RECORD_FILE).decode()


@dataclass(frozen=True)
class RunRecords:
    """How the CI of a repository records what its jobs ran with of the other
    repositories of the set."""

    # The name of the record of a job, by the id of its check run.
    artifact_name: Callable[[int], str]
    # What the job ran with, from the zip GitHub serves its record as.
    tested_set: Callable[[bytes], TestedSet]


# A hub job that runs the hub-ci-peppy action uploads its set record.
HUB_RUN_RECORDS = RunRecords(
    resolve.set_record_artifact_name,
    lambda bundle: parse_tested_set(set_record_of_bundle(bundle)),
)
# The first job of a run of peppy uploads the honez record of the run.
PEPPY_RUN_RECORDS = RunRecords(
    resolve.honez_record_artifact_name,
    lambda bundle: tested_set_of_honez_record(resolve.honez_record_of_bundle(bundle)),
)


def run_records_of(repository: Repository) -> RunRecords | None:
    """The records of the CI of a repository; None for a repository whose CI
    reads no branch of a set: honez, public-peppy-libs, platform and
    peppy-superproject."""
    if repository.hub is not None:
        return HUB_RUN_RECORDS
    if repository == PEPPY:
        return PEPPY_RUN_RECORDS
    return None


@dataclass(frozen=True)
class Mismatch:
    """A member of the set a job ran at another commit than the head of its
    branch. A job that ran `main` at the commit a branch of the set still
    points at ran the same content, so it is no mismatch."""

    repository: Repository
    tested: TestedRef
    # The head of the branch, or the head that merged for a merged member.
    current: str
    # Whether the member merged.
    merged: bool


@dataclass(frozen=True)
class DepartedBranch:
    """A repository a job ran at its branch of the set, whose branch then left
    the set (see branch_left_the_set). The set merges with its integration
    branch, which the job did not run."""

    repository: Repository
    tested: TestedRef


@dataclass(frozen=True)
class StaleJob:
    run: RecordedRun
    job: str
    mismatches: tuple[Mismatch, ...]
    departed: tuple[DepartedBranch, ...]
    record_expired: bool


def tested_ref_of(
    tested: TestedSet, repository: Repository, set_name: str
) -> TestedRef | None:
    """What a job ran of `repository` in the set `set_name`; None when it did
    not read it (the job of a public hub, which reads no private hub, a job
    with no peppy dev build, or a hub job whose dev build is not the build of
    peppy's branch of the set, for honez), and always None for a repository
    that is neither honez, peppy nor a hub, whose branch of a set no job
    reads."""
    if repository.hub is not None:
        return tested.hubs.get(repository.name)
    if repository == PEPPY:
        return tested.peppy
    if repository == HONEZ:
        return tested.honez_of_the_set(set_name)
    return None


def mismatch_of(
    tested: TestedSet, repository: Repository, set_name: str, head: str, merged: bool
) -> Mismatch | None:
    """What a job ran of a repository of the set, when it ran another commit
    than `head`."""
    recorded = tested_ref_of(tested, repository, set_name)
    if recorded is None or recorded.commit == head:
        return None
    return Mismatch(repository, recorded, head, merged)


def ref_read_after_a_merge(repository: Repository) -> str:
    """What a job reads of a repository in place of its branch of the set,
    once that branch merged and GitHub deleted it: its integration branch,
    or, for honez, the commit that the lockfiles of peppy hold."""
    if repository == HONEZ:
        return resolve.LOCKED_HONEZ_REF
    return repository.integration_branch


# Whether a commit of a repository holds another one: (repository, commit,
# ancestor).
Holds = Callable[[Repository, str, str], bool]


def ran_the_base_after_the_merge(mismatch: Mismatch, holds: Holds) -> bool:
    """Whether a job ran a merged member at a commit that holds the head that
    merged: GitHub deleted the branch of the set, and the job read, in its
    place, the integration branch of the member, or the honez commit that the
    lockfiles of peppy hold."""
    repository = mismatch.repository
    return (
        mismatch.merged
        and mismatch.tested.ref == ref_read_after_a_merge(repository)
        and holds(repository, mismatch.tested.commit, mismatch.current)
    )


def mismatches_of(
    tested: TestedSet,
    state: SetState,
    under_test: Repository,
    is_clean_base_merge: Callable[[Mismatch], bool],
    holds: Holds,
) -> tuple[Mismatch, ...]:
    found = [
        *(
            mismatch_of(
                tested, member.repository, state.name, member.head, merged=False
            )
            for member in state.members
            if member.repository is not under_test
        ),
        *(
            mismatch_of(tested, merged.repository, state.name, merged.head, merged=True)
            for merged in state.merged
        ),
    ]
    return tuple(
        mismatch
        for mismatch in found
        if mismatch is not None
        and not ran_the_base_after_the_merge(mismatch, holds)
        and not moved_by_a_clean_base_merge(mismatch, is_clean_base_merge)
    )


def moved_by_a_clean_base_merge(
    mismatch: Mismatch, is_clean_base_merge: Callable[[Mismatch], bool]
) -> bool:
    """Whether the branch of a mismatch differs from the commit the job ran
    by a clean merge of its base alone, which leaves the job current. A move
    of honez's branch never does: a hub job takes no dev build of peppy
    whose run chose its honez before honez's branch moved, whatever the move
    (honez_moved_reason of resolve.py), so each move of that branch makes the
    run of peppy out of date, and the Re-run box builds peppy again."""
    return mismatch.repository != HONEZ and is_clean_base_merge(mismatch)


def branch_left_the_set(state: SetState, repository: Repository) -> bool:
    """Whether the repository has neither a branch of the set nor a change of
    the set that merged: its branch of the set was deleted, as when its pull
    request closed without a merge. A branch left behind by an earlier set did
    not leave the set: it merged before the set opened, and a re-run reads it
    all the same."""
    return (
        state.member_of(repository) is None
        and all(merged.repository is not repository for merged in state.merged)
        and repository not in state.left_behind
    )


def departed_branches_of(
    tested: TestedSet, state: SetState
) -> tuple[DepartedBranch, ...]:
    """What a job ran at the branch of the set of each repository whose
    branch then left the set, in the order of REPOSITORIES."""
    departed = []
    for repository in REPOSITORIES:
        recorded = tested_ref_of(tested, repository, state.name)
        if recorded is None or recorded.ref != state.name:
            continue
        if branch_left_the_set(state, repository):
            departed.append(DepartedBranch(repository, recorded))
    return tuple(departed)


def stale_jobs(
    state: SetState,
    runs: Sequence[RecordedRun],
    is_clean_base_merge: Callable[[Mismatch], bool],
    holds: Holds,
) -> list[StaleJob]:
    """The jobs of the runs of a pull request of a hub or of peppy that did
    not run with the head of every branch of the set, or that ran a branch
    that then left the set. A job that ran a branch at an older commit is not
    stale when `is_clean_base_merge` tells that the head differs from that
    commit by a clean merge of its base alone, nor, for a merged member, when
    `holds` tells that the job ran, in place of its branch, a commit that
    holds the head that merged."""
    stale = []
    for run in runs:
        for record in run.records:
            if record.tested is None:
                stale.append(StaleJob(run, record.job, (), (), record_expired=True))
                continue
            mismatches = mismatches_of(
                record.tested, state, run.repository, is_clean_base_merge, holds
            )
            departed = departed_branches_of(record.tested, state)
            if mismatches or departed:
                stale.append(
                    StaleJob(
                        run, record.job, mismatches, departed, record_expired=False
                    )
                )
    return stale


@dataclass(frozen=True)
class Comparison:
    """Two commits as `GET /repos/{repo}/compare/{base}...{head}` compares
    them."""

    # The commit of base.
    base: str
    # The commits of base that head does not hold.
    behind_by: int
    # The newest commit that both hold.
    merge_base: str


def parse_comparison(item: Mapping) -> Comparison:
    return Comparison(
        item["base_commit"]["sha"], item["behind_by"], item["merge_base_commit"]["sha"]
    )


# The changes of the base ------------------------------------------------------


@dataclass(frozen=True)
class BaseCommit:
    """A commit that a merge or a push put on an integration branch."""

    commit: str
    # The pull request that the commit merged; None for any other commit.
    pull_request: int | None

    @property
    def name(self) -> str:
        if self.pull_request is None:
            return short(self.commit)
        return f"#{self.pull_request}"


# The subject of the commit that merges a pull request, as GitHub titles it.
MERGE_COMMIT_SUBJECT = re.compile(r"\AMerge pull request #(?P<number>[1-9][0-9]*) from ")


def parse_base_commit(line: str) -> BaseCommit:
    """A line of `git log --format='%H %s'`."""
    commit, _, subject = line.partition(" ")
    merge = MERGE_COMMIT_SUBJECT.match(subject)
    return BaseCommit(commit, None if merge is None else int(merge["number"]))


@dataclass(frozen=True)
class BaseChanges:
    """What makes the CI of a pull request out of date with its base: the base
    holds commits that the head lacks, and they and the pull request reach a
    common project."""

    # The common projects; None when the bot could not tell which projects the
    # two reach, which counts as a common project.
    projects: tuple[str, ...] | None
    # The commits that reach one of them, newest first.
    commits: tuple[BaseCommit, ...]


UNKNOWN_BASE_CHANGES = BaseChanges(None, ())


def merged_files(
    merge_base: Collection[str], base: Collection[str], head: Collection[str]
) -> list[str]:
    """The paths of the files of the merge of `base` and `head`: each file
    that neither side deleted, and each one that a side added. So a node that
    the pull request gives a copy of a library counts for a change of that
    library on the base."""
    kept = set(merge_base) & set(base) & set(head)
    added = (set(base) | set(head)) - set(merge_base)
    return sorted(kept | added)


def common_changes(
    base_reach: Collection[str],
    head_reach: Collection[str],
    commits: Sequence[tuple[BaseCommit, Collection[str]]],
) -> BaseChanges | None:
    """The changes of the base that reach a project of the pull request, from
    the projects that each side reaches, and each commit of the base with the
    projects that it reaches; None when the sides have no common project."""
    common = set(base_reach) & set(head_reach)
    if not common:
        return None
    return BaseChanges(
        projects=tuple(sorted(common)),
        commits=tuple(
            commit for commit, reached in commits if not common.isdisjoint(reached)
        ),
    )


# The most projects and commits of the base that a text names.
NAMED_BASE_CHANGES = 5


def named(items: Sequence[str], noun: str) -> str:
    """The items, separated by commas, up to NAMED_BASE_CHANGES of them."""
    shown = ", ".join(items[:NAMED_BASE_CHANGES])
    rest = len(items) - NAMED_BASE_CHANGES
    if rest <= 0:
        return shown
    return f"{shown} and {rest} more {noun if rest == 1 else noun + 's'}"


def project_name(project: str) -> str:
    """The directory of a project in a text of the bot. A pull request can add
    a directory of any name, and no name gives markup to a comment."""
    return re.sub(r"[^\w./+-]", "?", project)


def base_commit_link(repository: Repository, commit: BaseCommit) -> str:
    if commit.pull_request is None:
        return f"[{commit.name}]({repository.url}/commit/{commit.commit})"
    return f"[{commit.name}]({repository.url}/pull/{commit.pull_request})"


def base_changes_text(pull_request: PullRequest, changes: BaseChanges) -> str:
    """The blocker of a pull request whose CI is out of date with its base."""
    base, label = pull_request.base_branch, pull_request.label
    if changes.projects is None:
        return (
            f"`{base}` holds commits that {label} lacks, and the bot could not tell "
            "which projects they change, so its CI is out of date: re-run it."
        )
    projects = named(
        [f"`{project_name(project)}`" for project in changes.projects], "project"
    )
    commits = named(
        [base_commit_link(pull_request.repository, commit) for commit in changes.commits],
        "commit",
    )
    source = f" in {commits}" if commits else ""
    return (
        f"`{base}` changed {projects}{source} after {label} last took it in, so the "
        f"CI of {label} is out of date: re-run it."
    )


# The readiness of the set ---------------------------------------------------


@dataclass(frozen=True)
class PullRequestReport:
    """What decides whether a pull request of the set can merge, and the CI
    of its head commit, which the dashboard shows."""

    pull_request: PullRequest
    # Whether it merges into its base without conflicts; None while GitHub
    # has not computed it.
    mergeable: bool | None
    review: ReviewDecision
    checks: tuple[tuple[RequiredCheck, CheckState], ...]
    # None while the CI has not started on the head commit.
    ci: CiRun | None
    # Behind its base while its rules require it up to date.
    behind: bool
    stale: tuple[StaleJob, ...]
    # The rulesets that require the approval it lacks and that the App does
    # not bypass, by name. GitHub refuses the merge of the App until the pull
    # request gets that approval, so no admin merges it without one.
    unbypassed_approval_rulesets: tuple[str, ...]
    # The required checks that have not passed and that only rulesets the App
    # bypasses require, so an admin of every repository of the set merges
    # without them.
    waivable_checks: tuple[RequiredCheck, ...]
    merge_state: str = "unknown"
    gate: Gate | None = None
    # What makes the CI out of date with the base; None when nothing does.
    base_changes: BaseChanges | None = None

    @property
    def ci_out_of_date(self) -> bool:
        return bool(self.stale) or self.base_changes is not None


class BlockerKind(Enum):
    # Blocks every user.
    BLOCKING = "blocking"
    # A missing approval that only rulesets the App bypasses require, so an
    # admin of every repository of the set merges without it.
    MISSING_APPROVAL = "missing approval"
    # A required check that has not passed and that only rulesets the App
    # bypasses require, so an admin of every repository of the set merges
    # without it.
    WAIVABLE_CHECK = "waivable check"
    # A job of peppy or of a hub that ran with another commit of a branch of
    # the set, or with a branch that left the set, or whose record expired, or
    # a base that changed a project of the pull request: the Re-run box clears
    # it.
    OUT_OF_DATE_CI = "out-of-date CI"


# The blockers that an admin of every repository of the set merges without.
ADMIN_WAIVED_KINDS = frozenset(
    {BlockerKind.MISSING_APPROVAL, BlockerKind.WAIVABLE_CHECK}
)


@dataclass(frozen=True)
class Blocker:
    repository: Repository
    text: str
    kind: BlockerKind = BlockerKind.BLOCKING

    @property
    def waived_for_admins(self) -> bool:
        return self.kind in ADMIN_WAIVED_KINDS

    @property
    def out_of_date_ci(self) -> bool:
        return self.kind is BlockerKind.OUT_OF_DATE_CI


def short(commit: str) -> str:
    return commit[:7]


def run_link(run: RecordedRun) -> str:
    return f"[{run.name}]({run.url})"


def stale_job_text(label: str, stale: StaleJob) -> str:
    where = f"The job `{stale.job}` of {run_link(stale.run)} of {label}"
    if stale.record_expired:
        return (
            f"{where} has an expired set record, so nothing tells what it ran "
            "with: re-run it."
        )
    ran = "; ".join(
        [
            *(mismatch_text(mismatch) for mismatch in stale.mismatches),
            *(departed_branch_text(departed) for departed in stale.departed),
        ]
    )
    return f"{where} ran with {ran}: re-run it."


def tested_ref_text(repository: Repository, tested: TestedRef) -> str:
    return f"{repository.name} at `{tested.ref}` `{short(tested.commit)}`"


def mismatch_text(mismatch: Mismatch) -> str:
    ran = tested_ref_text(mismatch.repository, mismatch.tested)
    if mismatch.merged:
        return f"{ran}, and its branch of the set merged at `{short(mismatch.current)}`"
    return f"{ran}, and its branch of the set is now at `{short(mismatch.current)}`"


def departed_branch_text(departed: DepartedBranch) -> str:
    ran = tested_ref_text(departed.repository, departed.tested)
    return f"{ran}, whose branch is no longer in the set"


CHECK_STATE_TEXTS = {
    CheckState.FAILED: "failed",
    CheckState.RUNNING: "is running",
    CheckState.MISSING: "has not reported yet",
}


def missing_approval_text(label: str, unbypassed_rulesets: Sequence[str]) -> str:
    if not unbypassed_rulesets:
        return f"{label} needs an approving review."
    noun = "ruleset" if len(unbypassed_rulesets) == 1 else "rulesets"
    names = ", ".join(f"`{name}`" for name in unbypassed_rulesets)
    return (
        f"{label} needs an approving review. No admin merges it without one: "
        f"the merge-set App is not a bypass actor of the {noun} {names}."
    )


def missing_approval_kind(unbypassed_rulesets: Sequence[str]) -> BlockerKind:
    """GitHub refuses the merge of the App while a ruleset that it does not
    bypass requires the approval, so no admin merges without it."""
    if unbypassed_rulesets:
        return BlockerKind.BLOCKING
    return BlockerKind.MISSING_APPROVAL


def pull_request_blockers(report: PullRequestReport) -> list[Blocker]:
    pull_request = report.pull_request
    repository = pull_request.repository
    label = pull_request.label
    blockers = []

    def block(text: str, kind: BlockerKind = BlockerKind.BLOCKING) -> None:
        blockers.append(Blocker(repository, text, kind))

    if pull_request.base_branch != repository.integration_branch:
        block(
            f"{label} targets `{pull_request.base_branch}`: retarget it onto "
            f"`{repository.integration_branch}`."
        )
    if pull_request.draft:
        block(f"{label} is a draft: mark it ready for review.")
    merge_text = (
        f"{label} changed during the merge checks. Refresh the set."
        if report.merge_state == "changed"
        else merge_state_text(pull_request, report.mergeable)
    )
    if merge_text is not None:
        block(merge_text)
    if report.behind:
        block(
            f"{label} is behind `{pull_request.base_branch}`, and the ruleset of "
            "that branch requires it up to date: update the branch."
        )
    if report.review is ReviewDecision.CHANGES_REQUESTED:
        block(f"A reviewer requested changes on {label}.")
    if report.review is ReviewDecision.REVIEW_REQUIRED:
        block(
            missing_approval_text(label, report.unbypassed_approval_rulesets),
            missing_approval_kind(report.unbypassed_approval_rulesets),
        )
    for check, state in report.checks:
        if state is not CheckState.PASSED:
            block(
                f"The required check `{check.context}` of {label} {CHECK_STATE_TEXTS[state]}.",
                (
                    BlockerKind.WAIVABLE_CHECK
                    if check in report.waivable_checks
                    else BlockerKind.BLOCKING
                ),
            )
    if report.base_changes is not None:
        block(
            base_changes_text(pull_request, report.base_changes),
            BlockerKind.OUT_OF_DATE_CI,
        )
    for stale in report.stale:
        block(stale_job_text(label, stale), BlockerKind.OUT_OF_DATE_CI)
    return blockers


def merge_state_text(pull_request: PullRequest, mergeable: bool | None) -> str | None:
    """What keeps a pull request from merging into its base, as GitHub
    computed it; None when it merges without conflicts."""
    if mergeable is False:
        return (
            f"{pull_request.label} has conflicts with `{pull_request.base_branch}`: "
            "resolve them."
        )
    if mergeable is None:
        return (
            f"GitHub has not yet computed whether {pull_request.label} merges "
            f"cleanly into `{pull_request.base_branch}`."
        )
    return None


def pull_request_count_text(set_name: str, member: Member) -> str | None:
    """What is wrong with the open pull requests of a member from the branch
    of the set; None when it has one."""
    repository = member.repository
    if not member.open_pull_requests:
        return (
            f"{repository.name} has a change on the branch `{set_name}` "
            f"(`{short(member.head)}`) but no open pull request from it: "
            "open one, or delete the branch."
        )
    if member.pull_request is None:
        labels = ", ".join(
            pull_request.label for pull_request in member.open_pull_requests
        )
        return (
            f"{repository.name} has more than one open pull request from "
            f"`{set_name}` ({labels}): close all of them but one."
        )
    return None


def member_blockers(
    set_name: str, member: Member, reports: Mapping[str, PullRequestReport]
) -> list[Blocker]:
    count_text = pull_request_count_text(set_name, member)
    if count_text is not None:
        return [Blocker(member.repository, count_text)]
    if member.head != member.pull_request.head_commit:
        return [
            Blocker(
                member.repository,
                f"The branch and pull request heads of {member.pull_request.label} disagree. Refresh the set.",
            )
        ]
    return pull_request_blockers(reports[member.pull_request.label])


def set_blockers(
    state: SetState, reports: Mapping[str, PullRequestReport]
) -> list[Blocker]:
    """What keeps the set from merging, by member in the order of
    REPOSITORIES. Reports are keyed by pull request label."""
    return [
        blocker
        for member in state.members
        for blocker in member_blockers(state.name, member, reports)
    ]


def blockers_for(blockers: Sequence[Blocker], admin: bool) -> list[Blocker]:
    """What keeps the set from merging for a user, an admin of every
    repository of the set or not."""
    return [
        blocker for blocker in blockers if not (admin and blocker.waived_for_admins)
    ]


def stale_runs(reports: Mapping[str, PullRequestReport]) -> list[RecordedRun]:
    """Every run with an out-of-date job, each once, in the order of the
    reports."""
    runs: dict[tuple[str, int], RecordedRun] = {}
    for report in reports.values():
        for stale in report.stale:
            runs.setdefault((stale.run.repository.name, stale.run.id), stale.run)
    return list(runs.values())


# The dashboard ---------------------------------------------------------------

DASHBOARD_MARKER = "<!-- peppy-merge-set -->"


class Action(Enum):
    MERGE = "merge"
    APPROVE = "approve"
    RERUN = "rerun"


def box_line(action: Action, text: str) -> str:
    """An unticked box. The marker, not the text, names what the box asks."""
    return f"- [ ] <!-- merge-set:{action.value} --> {text}"


TICKED_BOX = re.compile(
    r"^[ \t]*[-*] \[[xX]\] <!-- merge-set:(?P<action>[a-z]+) -->", re.MULTILINE
)


def ticked_actions(body: str) -> list[Action]:
    """The actions whose box is ticked in a dashboard, in the order of the
    boxes, each once."""
    actions = []
    for match in TICKED_BOX.finditer(body):
        try:
            action = Action(match["action"])
        except ValueError:
            continue
        if action not in actions:
            actions.append(action)
    return actions


def number_link(pull_request: PullRequest) -> str:
    return f"[#{pull_request.number}]({pull_request.url})"


def pull_request_cell(member: Member) -> str:
    if member.pull_request is not None:
        return number_link(member.pull_request)
    if not member.open_pull_requests:
        return "no open pull request"
    return f"{len(member.open_pull_requests)} open pull requests"


def ci_cell(member: Member, reports: Mapping[str, PullRequestReport]) -> str:
    """The CI of the head of a member, linked to its run. A member without
    one open pull request has no report, and the Pull request cell says why."""
    if member.pull_request is None:
        return ""
    ci = reports[member.pull_request.label].ci
    if ci is None:
        return "not started"
    return f"[{ci.state.value}]({ci.url})"


def approvable_pull_requests(
    state: SetState,
    reports: Mapping[str, PullRequestReport],
    approvals: SetApprovals,
) -> list[PullRequest]:
    """The open pull requests of the set that need an approving review and
    have no standing approval of the reviewer or of the merge-set bot yet. A
    pull request that already has a standing bot approval and still needs a
    review changes a file with a code owner, so a bot approval does not clear
    it."""
    by_label = {
        approval.pull_request.label: approval for approval in approvals.pull_requests
    }
    approvable = []
    for member in state.members:
        pull_request = member.pull_request
        if (
            pull_request is None
            or pull_request.draft
            or pull_request.base_branch != pull_request.repository.integration_branch
        ):
            continue
        report = reports[pull_request.label]
        if report.review is not ReviewDecision.REVIEW_REQUIRED:
            continue
        known = by_label.get(pull_request.label)
        if known is not None and (
            known.approved_at is not None or known.merge_set_approved
        ):
            continue
        approvable.append(pull_request)
    return approvable


def render_set_dashboard(
    state: SetState,
    reports: Mapping[str, PullRequestReport],
    approvals: SetApprovals,
    *,
    public_only: bool = False,
) -> str:
    """Calculate readiness and available actions over the entire set."""
    summary = public_only and state.private_count > 0
    blockers = set_blockers(state, reports)
    approvable_count = len(approvable_pull_requests(state, reports, approvals))
    out_of_date_count = sum(report.ci_out_of_date for report in reports.values())
    lines = [
        DASHBOARD_MARKER,
        f"### Set `{state.name}`",
        "",
        (
            f"These pull requests share the branch name `{state.name}`, so they "
            "merge together: the CI of peppy builds it with the branch of the "
            "set in honez, the CI of each hub pull request tests it with the "
            "branches of the set in peppy and in the other hubs, and the "
            "`merge-set` check keeps the merge button of each one blocked. Tick "
            "the first box below to merge all of them. The bot acts on Merge "
            f"and Re-run only for {WHO_MAY_ASK}, and on Approve only for "
            f"{WHO_MAY_APPROVE}."
        ),
        "",
        "| Repository | Pull request | Head | CI | State |",
        "| --- | --- | --- | --- | --- |",
        *dashboard_rows(state, reports, blockers, public_only=public_only),
    ]
    left_behind = [
        repo for repo in state.left_behind if not public_only or repo.public
    ]
    if left_behind:
        lines.append("")
        lines.extend(
            f"{repository.name} still has the branch `{state.name}` of a pull "
            "request that merged it before the pull requests of this set "
            "opened, so it is not part of the set."
            for repository in left_behind
        )
    lines.append("")
    if summary:
        count = state.private_count
        hidden = (
            "1 private repository is" if count == 1 else f"{count} private repositories are"
        )
        lines.extend([f"{hidden} part of this set. Actions apply to the entire set.", ""])
    lines.extend(readiness_lines(blockers, summary=summary))
    lines.extend(
        [
            "",
            box_line(
                Action.MERGE,
                f"Merge the {len(state.members)} pull requests of this set together",
            ),
        ]
    )
    if approvable_count:
        unapproved = (
            "1 pull request"
            if approvable_count == 1
            else f"{approvable_count} pull requests"
        )
        lines.append(
            box_line(
                Action.APPROVE,
                f"Approve the pull requests of this set ({unapproved})",
            )
        )
    if out_of_date_count:
        out_of_date = (
            "1 pull request"
            if out_of_date_count == 1
            else f"{out_of_date_count} pull requests"
        )
        lines.append(
            box_line(
                Action.RERUN,
                "Re-run the out-of-date CI of this set and automatically fix "
                f"conflicts with Claude ({out_of_date})",
            )
        )
    if not summary:
        lines.extend(["", *review_section(approvals)])
    return "\n".join(lines) + "\n"


def merged_pull_requests_cell(merged: MergedMember) -> str:
    return ", ".join(number_link(pull_request) for pull_request in merged.pull_requests)


def dashboard_rows(
    state: SetState,
    reports: Mapping[str, PullRequestReport],
    blockers: Sequence[Blocker],
    *,
    public_only: bool = False,
) -> list[str]:
    """A row of the table of the dashboard for each repository of the set,
    merged or not, in the order of REPOSITORIES."""
    rows = {
        member.repository: (
            f"| {member.repository.name} | {pull_request_cell(member)} "
            f"| `{short(member.head)}` | {ci_cell(member, reports)} "
            f"| {member_state(member.repository, blockers)} |"
        )
        for member in state.members
        if not public_only or member.repository.public
    }
    rows.update(
        {
            merged.repository: (
                f"| {merged.repository.name} | {merged_pull_requests_cell(merged)} "
                f"| `{short(merged.head)}` |  | merged |"
            )
            for merged in state.merged
            if not public_only or merged.repository.public
        }
    )
    return [rows[repository] for repository in REPOSITORIES if repository in rows]


def member_state(repository: Repository, blockers: Sequence[Blocker]) -> str:
    """The State cell of a member: what its own blockers leave it, with the
    cause when a re-run alone clears them."""
    own = [blocker for blocker in blockers if blocker.repository is repository]
    if not own:
        return "ready"
    hard = blockers_for(own, admin=True)
    if not hard:
        if all(blocker.kind is BlockerKind.MISSING_APPROVAL for blocker in own):
            return "not approved"
        return "ready for an admin"
    if all(blocker.out_of_date_ci for blocker in hard):
        return "CI out of date"
    return "blocked"


ADMIN_WAIVER = "An admin of every repository of the set merges it without them."
# What makes the CI of a set current, as the dashboard and the reports word
# it.
CURRENT_RUNS = (
    "each run of peppy and of a hub ran with the head of every branch of the "
    "set that it reads, "
    "or, for a branch other than honez's, with a commit that differs from that "
    "head by a clean merge of its base alone, or, for a branch that merged, "
    "with a commit of its base that holds that head, and with no branch that "
    "is no longer in the set, and each pull request of a hub that tests by "
    "project holds every change of its base to a project that it changes"
)


def sentence_start(text: str) -> str:
    return text[:1].upper() + text[1:]


def waived_clause(waived: Sequence[Blocker]) -> str:
    """What an admin of every repository of the set merges it without: the
    approvals that are missing, the required checks that have not passed, or
    both."""
    kinds = {blocker.kind for blocker in waived}
    parts = []
    if BlockerKind.MISSING_APPROVAL in kinds:
        parts.append("approvals are missing")
    if BlockerKind.WAIVABLE_CHECK in kinds:
        parts.append("required checks have not passed")
    return " and ".join(parts)


def admin_readiness(waived: Sequence[Blocker]) -> str:
    """The first line of a dashboard whose blockers an admin of every
    repository of the set waives, each of them: what the set meets, and what
    it lacks."""
    kinds = {blocker.kind for blocker in waived}
    if BlockerKind.MISSING_APPROVAL not in kinds:
        met = f"each pull request is approved and {CURRENT_RUNS}"
    elif BlockerKind.WAIVABLE_CHECK not in kinds:
        met = f"each required check passed and {CURRENT_RUNS}"
    else:
        met = CURRENT_RUNS
    return (
        f"**Ready to merge for an admin.** {sentence_start(met)}, but "
        f"{waived_clause(waived)}. {ADMIN_WAIVER}"
    )


def readiness_lines(blockers: Sequence[Blocker], *, summary: bool = False) -> list[str]:
    """What the dashboard says of the merge: ready, ready for an admin alone,
    or what blocks it."""
    if not blockers:
        return [
            (
                "**Ready to merge.** Each pull request is approved, its required "
                f"checks passed, and {CURRENT_RUNS}."
            )
        ]
    hard = blockers_for(blockers, admin=True)
    if summary:
        return ["**Merge blocked.**" if hard else "**Ready to merge for an admin.**"]
    if not hard:
        return [
            admin_readiness(blockers),
            "",
            *(f"- {blocker.text}" for blocker in blockers),
        ]
    waived = [blocker for blocker in blockers if blocker.waived_for_admins]
    lines = [
        "**What blocks the merge**",
        "",
        *(f"- {blocker.text}" for blocker in hard),
    ]
    if waived:
        lines.extend(
            ["", f"{sentence_start(waived_clause(waived))} too. {ADMIN_WAIVER}", ""]
        )
        lines.extend(f"- {blocker.text}" for blocker in waived)
    return lines


def merged_links(state: SetState) -> str:
    return ", ".join(pull_request.link for pull_request in state.merged_pull_requests())


def out_of_date_lines(
    pull_requests: Sequence[PullRequest], out_of_date: Mapping[str, BaseChanges]
) -> list[str]:
    """What blocks the merge button of the pull requests whose CI is out of
    date, and the box that clears it; empty when there is none."""
    blockers = [
        f"- {base_changes_text(pull_request, out_of_date[pull_request.label])}"
        for pull_request in pull_requests
        if pull_request.label in out_of_date
    ]
    if not blockers:
        return []
    return [
        "",
        "**What blocks the merge**",
        "",
        *blockers,
        "",
        box_line(
            Action.RERUN,
            "Re-run the out-of-date CI: merge the base into the branch and "
            "automatically fix conflicts with Claude",
        ),
        "",
        f"The bot acts on this box only for {WHO_MAY_ASK}.",
    ]


def own_merge_button_text(out_of_date: Mapping[str, BaseChanges]) -> str:
    text = "its own merge button merges it"
    return f"{text} once its CI is up to date." if out_of_date else f"{text}."


def render_alone_dashboard(
    state: SetState, out_of_date: Mapping[str, BaseChanges]
) -> str:
    """The dashboard of a set that is alone. The bot writes it on the merged
    pull requests of the set too, so with merged members it names the pull
    request that is alone and the ones that merged. `out_of_date` gives, by
    label, what makes the CI of an open pull request out of date."""
    lines = [DASHBOARD_MARKER, f"### Set `{state.name}`", ""]
    if not state.merged:
        lines.append(
            f"No other repository has a change on the branch `{state.name}`, so "
            f"this pull request is alone: {own_merge_button_text(out_of_date)}"
        )
    else:
        alone = ", ".join(
            pull_request.link for pull_request in state.open_pull_requests()
        )
        lines.extend(
            [
                f"No other repository has a change on the branch `{state.name}` "
                f"left to merge, so {alone} is alone: "
                f"{own_merge_button_text(out_of_date)}",
                "",
                f"Merged from the set: {merged_links(state)}.",
            ]
        )
    lines.extend(out_of_date_lines(state.open_pull_requests(), out_of_date))
    return "\n".join(lines) + "\n"


def render_alone_summary(state: SetState, out_of_date: Mapping[str, BaseChanges]) -> str:
    """The dashboard of a set that is alone on a public pull request, when the
    set has a private one, which it does not name."""
    public = [
        pull_request
        for pull_request in state.open_pull_requests()
        if pull_request.repository.public
    ]
    lines = [
        DASHBOARD_MARKER,
        f"### Set `{state.name}`",
        "",
        f"One pull request is left to merge: {own_merge_button_text(out_of_date)}",
        *out_of_date_lines(public, out_of_date),
    ]
    return "\n".join(lines) + "\n"


# The approvals of the reviewer -------------------------------------------------


@dataclass(frozen=True)
class Review:
    """A review of a pull request, as `GET /repos/{repo}/pulls/{n}/reviews`
    lists it, oldest first."""

    id: int
    # None when GitHub names no user.
    author: str | None
    # APPROVED, CHANGES_REQUESTED, COMMENTED, DISMISSED or PENDING.
    state: str
    # The head of the pull request that the review is of.
    commit: str | None


def parse_reviews(items: Sequence[Mapping]) -> list[Review]:
    return [
        Review(
            id=item["id"],
            author=(item.get("user") or {}).get("login"),
            state=item["state"],
            commit=item.get("commit_id"),
        )
        for item in items
    ]


def standing_approvals_of(reviews: Sequence[Review], login: str) -> list[Review]:
    """The approvals of `login` that stand, oldest first: GitHub counts each
    one until it is dismissed."""
    return [
        review
        for review in reviews
        if review.author == login and review.state == "APPROVED"
    ]


def reviewer_approvals(reviews: Sequence[Review]) -> list[Review]:
    """The approvals of the reviewer that stand, oldest first: GitHub counts
    each one until it is dismissed."""
    return standing_approvals_of(reviews, REVIEWER_LOGIN)


# Whether the head of a repository differs from a commit by a clean merge of
# its base alone: (repository, commit, head).
CleanBaseMerge = Callable[[Repository, str, str], bool]


def stale_reviewer_approvals(
    pull_request: PullRequest,
    reviews: Sequence[Review],
    differs_by_clean_base_merge: CleanBaseMerge,
) -> list[Review]:
    """The approvals of the reviewer at a commit that is not the head of the
    pull request, and from which the head differs by more than a clean merge
    of its base: the review did not read the change."""
    head = pull_request.head_commit
    return [
        approval
        for approval in reviewer_approvals(reviews)
        if approval.commit != head
        and (
            approval.commit is None
            or not differs_by_clean_base_merge(
                pull_request.repository, approval.commit, head
            )
        )
    ]


def dismissal_message(pull_request: PullRequest) -> str:
    return (
        f"The head of {pull_request.label} moved to "
        f"`{short(pull_request.head_commit)}`, which the OpenCodeReview review "
        "did not read. The reviewer approves the pull request again when a "
        "review of that head leaves no finding of the set open."
    )


# The section of the review ---------------------------------------------------


@dataclass(frozen=True)
class PullRequestApproval:
    """The approval of the reviewer on one open pull request of the set, and
    whether the merge-set bot also holds a standing approval on it."""

    pull_request: PullRequest
    # The commit of the approval of the reviewer that stands, as the reviews
    # of GitHub give it; None without one.
    approved_at: str | None
    # The review decision of GitHub, read when the reviewer approved it: a
    # pull request that changes a file with a code owner still needs the
    # approval of that owner. None without an approval of the reviewer.
    decision: ReviewDecision | None
    # True when the merge-set App holds a standing approving review on this
    # pull request.
    merge_set_approved: bool = False


@dataclass(frozen=True)
class SetApprovals:
    """The approvals of the reviewer on the open pull requests of a set, as
    the section of its dashboard shows them."""

    # Ordered as the open pull requests of the set.
    pull_requests: tuple[PullRequestApproval, ...]


# The reviewer, as the dashboard names it.
REVIEWER_TEXT = f"`{REVIEWER_LOGIN}`"


def review_section(approvals: SetApprovals) -> list[str]:
    """The section "OpenCodeReview" of the dashboard of a set: the pull
    requests that the reviewer approved."""
    return ["### OpenCodeReview", "", *approval_lines(approvals)]


def approval_lines(approvals: SetApprovals) -> list[str]:
    """The pull requests that the reviewer approved, each with the commit of
    its approval, then the ones that it did not approve. A pull request that
    GitHub does not count as approved with the approval of the reviewer gets a
    line that names the code owner."""
    approved = [
        approval
        for approval in approvals.pull_requests
        if approval.approved_at is not None
    ]
    if not approved:
        return [f"{REVIEWER_TEXT} approved no pull request of this set."]
    commits = ", ".join(
        f"{approval.pull_request.link} at `{short(approval.approved_at)}`"
        for approval in approved
    )
    text = f"Approved by {REVIEWER_TEXT}: {commits}."
    unapproved = ", ".join(
        approval.pull_request.link
        for approval in approvals.pull_requests
        if approval.approved_at is None
    )
    if unapproved:
        text = f"{text} Not approved: {unapproved}."
    return [
        text,
        *(
            f"- {approval.pull_request.label} changes a file with a code owner, "
            "so it also needs the approval of that owner."
            for approval in approved
            if approval.decision is ReviewDecision.REVIEW_REQUIRED
        ),
    ]


# The requests ----------------------------------------------------------------


@dataclass(frozen=True)
class Dashboard:
    pull_request: PullRequest
    id: int
    node_id: str
    url: str
    body: str


@dataclass(frozen=True)
class Request:
    action: Action
    requester: str
    dashboard: Dashboard


def parse_editor(node: Mapping | None) -> str | None:
    """The user who last edited a comment; None when it was a bot or when
    nobody edited it since it was written."""
    editor = (node or {}).get("editor")
    if not editor or editor.get("__typename") != "User":
        return None
    return editor["login"]


def mention(logins: Sequence[str]) -> str:
    return ", ".join(f"@{login}" for login in logins)


def requesters_of(requests: Sequence[Request]) -> list[str]:
    """The user of each request once, in the order of the requests."""
    return list(dict.fromkeys(request.requester for request in requests))


WRITE_PERMISSIONS = frozenset({"admin", "maintain", "write"})
ADMIN_PERMISSION = "admin"
# The permission of a user who is no collaborator of the repository.
NO_PERMISSION = "none"
# The teams of the organisation whose active members may tick Approve to
# approve the pull requests of a set together.
APPROVAL_TEAMS = ("peppy-core-devs", "peppy-super-admin")
# The users the bot acts for when they tick Merge or Re-run, as the dashboard
# and the refusals word it.
WHO_MAY_ASK = (
    "the user who opened every pull request of the set and has write access "
    "to every repository of it, or an admin of every repository of the set"
)
# The users the bot acts for when they tick Approve, as the dashboard and the
# refusals word it.
WHO_MAY_APPROVE = "a member of `peppy-core-devs` or `peppy-super-admin`"


def is_admin_of_the_set(state: SetState, permissions: Mapping[Repository, str]) -> bool:
    """Whether a user, whose permission on each repository of the set is in
    `permissions`, has the admin role on every repository of the set."""
    return all(
        permissions[member.repository] == ADMIN_PERMISSION for member in state.members
    )


@dataclass(frozen=True)
class AccessRefusal:
    """Why the bot does not act for a user who ticked a box: the pull requests
    of the set the user did not open, and the repositories of the set the user
    has no write access to."""

    not_opened: tuple[PullRequest, ...]
    no_write_access: tuple[Repository, ...]


def access_refusal(
    state: SetState, login: str, permissions: Mapping[Repository, str]
) -> AccessRefusal | None:
    """Why the bot does not act for the user `login`, whose permission on each
    repository of the set is in `permissions`; None when it acts. It acts for
    an admin of every repository of the set, and for the user who opened
    every pull request of the set and has write access to every repository
    of it."""
    if is_admin_of_the_set(state, permissions):
        return None
    refusal = AccessRefusal(
        not_opened=tuple(
            pull_request
            for pull_request in state.open_pull_requests()
            if pull_request.author != login
        ),
        no_write_access=tuple(
            member.repository
            for member in state.members
            if permissions[member.repository] not in WRITE_PERMISSIONS
        ),
    )
    if not refusal.not_opened and not refusal.no_write_access:
        return None
    return refusal


# The merge -------------------------------------------------------------------

# GitHub computes whether a pull request merges in the background, after it is
# asked and after each change of the pull request, its base or its checks:
# the bot asks this many times, this far apart, before it takes the answer.
MERGE_STATE_ATTEMPTS = 5
MERGE_STATE_INTERVAL_SECONDS = 2
# The `mergeable_state` of a pull request GitHub has not computed yet.
MERGE_STATE_UNKNOWN = "unknown"
# The `mergeable_state` of a pull request a rule blocks. Right after the bot
# sets the gate green, GitHub can still answer it from before.
MERGE_STATE_BLOCKED = "blocked"
# The `mergeable_state` values of a pull request GitHub merges: `unstable`
# has a failed check that no rule requires, `has_hooks` a pre-receive hook.
MERGEABLE_STATES = frozenset({"clean", "unstable", "has_hooks"})


@dataclass(frozen=True)
class MergedPullRequest:
    pull_request: PullRequest
    commit: str


@dataclass(frozen=True)
class MergeFailure:
    """The pull request GitHub did not merge, and GitHub's reason."""

    pull_request: PullRequest
    reason: str


@dataclass(frozen=True)
class MergeOutcome:
    merged: tuple[MergedPullRequest, ...]
    # None when every pull request merged.
    failure: MergeFailure | None
    not_tried: tuple[PullRequest, ...]

    @property
    def unmerged(self) -> tuple[PullRequest, ...]:
        if self.failure is None:
            return self.not_tried
        return (self.failure.pull_request, *self.not_tried)


@dataclass(frozen=True)
class MergeCommit:
    """The commit that merges a pull request of the set."""

    method: MergeMethod
    # None for the title GitHub gives a merge commit.
    title: str | None
    message: str


def merge_commit(
    set_name: str, pull_request: PullRequest, pull_requests: Sequence[PullRequest]
) -> MergeCommit:
    """A merge commit carries the title of the pull request first in its
    message; a squashed commit is titled as the merge button of GitHub titles
    it. Public commits reference only public pull requests."""
    others = ", ".join(
        other.reference
        for other in pull_requests
        if other is not pull_request
        and (other.repository.public or not pull_request.repository.public)
    )
    together = f"Merged together with the set `{set_name}`"
    together += f": {others}." if others else "."
    method = pull_request.repository.merge_method
    if method is MergeMethod.SQUASH:
        return MergeCommit(
            method, f"{pull_request.title} (#{pull_request.number})", together
        )
    return MergeCommit(method, None, f"{pull_request.title}\n\n{together}")


@dataclass(frozen=True)
class AdminWaiver:
    """What a merge of an admin of every repository of the set takes a pull
    request in without: its approval, the required checks that have not
    passed, or both."""

    approval: bool
    checks: tuple[RequiredCheck, ...]

    @property
    def waives_anything(self) -> bool:
        return self.approval or bool(self.checks)


NO_WAIVER = AdminWaiver(approval=False, checks=())


def admin_waiver(report: PullRequestReport) -> AdminWaiver:
    """What an admin merges the pull request of the report without. A merge
    that goes on has no other blocker: the other blockers stop it first."""
    return AdminWaiver(
        approval=report.review is ReviewDecision.REVIEW_REQUIRED,
        checks=report.waivable_checks,
    )


def waiver_text(waiver: AdminWaiver) -> str:
    """The part of a merge report line that names what a pull request merged
    without; empty when it merged with everything that its rules require."""
    parts = []
    if waiver.approval:
        parts.append("an approval")
    if waiver.checks:
        noun = "check" if len(waiver.checks) == 1 else "checks"
        names = ", ".join(f"`{check.context}`" for check in waiver.checks)
        parts.append(f"the required {noun} {names}")
    if not parts:
        return ""
    return f" without {' and '.join(parts)}"


def merged_line(merged: MergedPullRequest, waiver: AdminWaiver) -> str:
    """The line of a merge report for a pull request that merged."""
    return (
        f"- {merged.pull_request.label} merged as `{short(merged.commit)}`"
        f"{waiver_text(waiver)}."
    )


def render_merge_report(
    set_name: str,
    requesters: Sequence[str],
    outcome: MergeOutcome,
    waivers: Mapping[str, AdminWaiver],
    restore_error: str | None = None,
) -> str:
    """The detailed report of a merge. `waivers`
    give, by label, what an admin merged each pull request without."""
    merged_lines = [
        merged_line(merged, waivers.get(merged.pull_request.label, NO_WAIVER))
        for merged in outcome.merged
    ]
    if outcome.failure is None:
        lines = [
            f"The set `{set_name}` merged, as {mention(requesters)} asked:",
            "",
            *merged_lines,
        ]
        return "\n".join(lines) + "\n"
    failure = outcome.failure
    waiver = waiver_text(waivers.get(failure.pull_request.label, NO_WAIVER))
    lines = [
        (
            f"The merge of the set `{set_name}`, which {mention(requesters)} asked "
            "for, stopped:"
        ),
        "",
        *merged_lines,
        f"- {failure.pull_request.label} did not merge: {failure.reason}",
        f"  The requested merge was{waiver}."
        if waiver
        else "  No admin waiver was used.",
        *(
            f"- {pull_request.label} was not tried."
            for pull_request in outcome.not_tried
        ),
        "",
        (
            (restore_error or "The pull requests that did not merge are blocked again.")
            + " Remove the cause, then merge the rest: tick the box of their merge-set comment "
            "again, or, when one pull request is left alone, use its merge button."
        ),
    ]
    return "\n".join(lines) + "\n"


def render_merged_dashboard(state: SetState, outcome: MergeOutcome) -> str:
    """The dashboard of the pull requests of the set that merged, after a
    merge of the set. `state` is the set before the merge: its merged
    members merged before it."""
    labels = ", ".join(merged.pull_request.label for merged in outcome.merged)
    text = f"{DASHBOARD_MARKER}\n### Set `{state.name}`\n\nMerged together: {labels}."
    if state.merged:
        before = ", ".join(
            pull_request.label for pull_request in state.merged_pull_requests()
        )
        text += f" Merged before them: {before}."
    if outcome.unmerged:
        rest = ", ".join(pull_request.label for pull_request in outcome.unmerged)
        text += f" Not merged: {rest}."
    return text + "\n"


def render_refusal(
    requesters: Sequence[str], set_name: str, reasons: Sequence[str]
) -> str:
    return (
        "\n".join(
            [
                f"{mention(requesters)}, the set `{set_name}` did not merge, because:",
                "",
                *(f"- {reason}" for reason in reasons),
            ]
        )
        + "\n"
    )


def access_refusal_reasons(refusal: AccessRefusal) -> str:
    reasons = []
    if refusal.not_opened:
        reasons.append(
            "you did not open "
            + ", ".join(pull_request.label for pull_request in refusal.not_opened)
        )
    if refusal.no_write_access:
        reasons.append(
            "you have no write access to "
            + ", ".join(repository.name for repository in refusal.no_write_access)
        )
    return ", and ".join(reasons)


# What the bot does for each box, as its refusals word it.
ACTION_TEXTS = {
    Action.MERGE: "merge the set",
    Action.RERUN: "re-run the CI of the set",
}


def render_access_refusal(action: Action, refusals: Mapping[str, AccessRefusal]) -> str:
    what = ACTION_TEXTS[action]
    lines = [
        f"@{login}, the bot did not {what} for you: "
        f"{access_refusal_reasons(refusal)}. It does that only for {WHO_MAY_ASK}."
        for login, refusal in refusals.items()
    ]
    return "\n\n".join(lines) + "\n"


def render_approval_access_refusal(logins: Sequence[str]) -> str:
    lines = [
        f"@{login}, the bot did not approve the pull requests of the set for you: "
        f"you are not {WHO_MAY_APPROVE}."
        for login in logins
    ]
    return "\n\n".join(lines) + "\n"


@dataclass(frozen=True)
class ApprovalEntry:
    """The result of a set approval request for one member of the set."""

    text: str
    # The label and refreshed review decision of a pull request that the bot
    # approved; None when the bot did not approve it.
    label: str | None = None
    decision: ReviewDecision | None = None


def approvers_for(
    pull_request: PullRequest, requesters: Sequence[str]
) -> list[str]:
    """The requesters who did not open the pull request, so they may approve
    it."""
    author = (pull_request.author or "").casefold()
    return [
        requester for requester in requesters if requester.casefold() != author
    ]


def approval_review_body(set_name: str, approvers: Sequence[str]) -> str:
    return f"Approved for the set `{set_name}`, as {mention(approvers)} asked."


def pre_approval_skip_text(
    pull_request: PullRequest,
    report: PullRequestReport,
    requesters: Sequence[str],
    approvers: Sequence[str],
    reviews: Sequence[Review],
    bot_login: str,
) -> str | None:
    """Why the bot skips approving `pull_request`; None when the bot should
    post an approving review."""
    label = pull_request.label
    if report.review is ReviewDecision.APPROVED:
        return f"{label} is already approved."
    if report.review is ReviewDecision.NOT_REQUIRED:
        return f"{label} needs no approval."
    if not approvers:
        return f"{label} was not approved: {mention(requesters)} opened it."
    if pull_request.draft:
        return f"{label} was not approved: it is a draft."
    if pull_request.base_branch != pull_request.repository.integration_branch:
        return (
            f"{label} was not approved: it targets `{pull_request.base_branch}`, "
            f"not `{pull_request.repository.integration_branch}`."
        )
    if report.review is ReviewDecision.CHANGES_REQUESTED:
        return f"{label} was not approved: a reviewer requested changes on it."
    if standing_approvals_of(reviews, bot_login) or reviewer_approvals(reviews):
        return (
            f"{label} already has a bot approval and changes a file with a code "
            "owner, so it needs the approval of that owner."
        )
    return None


def render_approval_report(
    set_name: str, requesters: Sequence[str], entries: Sequence[ApprovalEntry]
) -> str:
    lines = [
        f"{mention(requesters)}, the approval of the set `{set_name}`:",
        "",
        *(f"- {entry.text}" for entry in entries),
    ]
    return "\n".join(lines) + "\n"


def render_rerun_report(
    requesters: Sequence[str],
    set_name: str,
    rerun: Sequence[RecordedRun],
    running: Sequence[RecordedRun],
    updates: Sequence[str],
) -> str:
    lines = [f"{mention(requesters)}, the out-of-date CI of the set `{set_name}`:", ""]
    if updates:
        lines.extend(f"- {update}" for update in updates)
        if rerun or running:
            lines.append("")
    if rerun:
        lines.append("Re-run now:")
        lines.extend(f"- {run_link(run)} of {run.repository.name}" for run in rerun)
    if running:
        if rerun:
            lines.append("")
        lines.append("Still running, so not re-run (tick the box again when it ends):")
        lines.extend(f"- {run_link(run)} of {run.repository.name}" for run in running)
    return "\n".join(lines) + "\n"


def render_nothing_to_rerun(requesters: Sequence[str], set_name: str) -> str:
    return (
        f"{mention(requesters)}, no CI of the set `{set_name}` is out of date: "
        f"{CURRENT_RUNS}.\n"
    )


# The GitHub API --------------------------------------------------------------


class GitHubApi:
    """The REST and GraphQL calls of the bot, with one installation token of
    the merge-set App."""

    PAGE_SIZE = 100

    def __init__(self, token: str):
        self.token = token

    def request(
        self,
        method: str,
        path: str,
        query: Mapping[str, object] | None = None,
        body: object = None,
    ) -> object:
        url = f"{resolve.GITHUB_API}{path}"
        if query:
            url = f"{url}?{urllib.parse.urlencode(query)}"
        request = resolve.github_request(url, self.token)
        request.method = method
        if body is not None:
            request.data = json.dumps(body).encode()
            request.add_header("Content-Type", "application/json")
        text = read_response(request, resolve.API_TIMEOUT_SECONDS, f"{method} {url}")
        return json.loads(text) if text else None

    def pages(
        self,
        path: str,
        query: Mapping[str, object] | None = None,
        key: str | None = None,
    ) -> list:
        """Every item of a list endpoint. `key` names the list in a response
        that wraps it in an object."""
        items: list = []
        page = 1
        while True:
            response = self.request(
                "GET", path, {**(query or {}), "per_page": self.PAGE_SIZE, "page": page}
            )
            batch = response if key is None else response[key]
            items.extend(batch)
            if len(batch) < self.PAGE_SIZE:
                return items
            page += 1

    def graphql(self, query: str, variables: Mapping[str, object]) -> Mapping:
        response = self.request(
            "POST", "/graphql", body={"query": query, "variables": variables}
        )
        if response.get("errors"):
            raise ApiError("GraphQL query", None, json.dumps(response["errors"]))
        return response["data"]

    def download(self, url: str) -> bytes:
        return read_response(
            resolve.github_request(url, self.token),
            resolve.DOWNLOAD_TIMEOUT_SECONDS,
            f"downloading {url}",
        )


def read_response(
    request: urllib.request.Request, timeout: float, action: str
) -> bytes:
    """The body of the response to `request`. A call that fails raises an
    ApiError that names `action`."""
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            return response.read()
    except urllib.error.HTTPError as error:
        request_id = (error.headers or {}).get("X-GitHub-Request-Id")
        raise ApiError(action, error.code, error_message(error), request_id) from error
    except urllib.error.URLError as error:
        raise ApiError(action, None, str(error.reason)) from error
    except resolve.REQUEST_ERRORS as error:
        # urlopen wraps only the failures of sending the request in a
        # URLError: a timeout or a reset connection while it waits for the
        # response, or a response that breaks off, comes as itself.
        raise ApiError(action, None, str(error)) from error


def error_message(error: urllib.error.HTTPError) -> str:
    """The message GitHub puts in the body of a refused call, else the HTTP
    reason: for a body that breaks off, that is no JSON object, or that has
    no message."""
    reason = str(error.reason)
    try:
        body = error.read()
    except resolve.REQUEST_ERRORS:
        return reason
    try:
        document = json.loads(body)
    except (json.JSONDecodeError, UnicodeDecodeError):
        return reason
    if not isinstance(document, Mapping):
        return reason
    message = document.get("message")
    if not isinstance(message, str) or not message:
        message = reason
    details = document.get("errors")
    if isinstance(details, list):
        for detail in details[:5]:
            if isinstance(detail, Mapping):
                detail = detail.get("message") or detail.get("code")
            if isinstance(detail, str) and detail.strip():
                message += " / " + " ".join(detail.split())[:300]
    return message


MERGE_METHOD_QUERY = """
query($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    mergeCommitAllowed
    squashMergeAllowed
    isArchived
  }
}
"""

REVIEW_DECISION_QUERY = """
query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) { reviewDecision }
  }
}
"""

COMMENT_EDITOR_QUERY = """
query($id: ID!) {
  node(id: $id) {
    ... on IssueComment { editor { __typename login } }
  }
}
"""


def quoted(branch: str) -> str:
    """A branch name as a segment of an API path."""
    return urllib.parse.quote(branch, safe="/")


def pull_request_path(repository: Repository, number: int) -> str:
    return f"/repos/{repository.full_name}/pulls/{number}"


def comment_path(dashboard: Dashboard) -> str:
    repository = dashboard.pull_request.repository
    return f"/repos/{repository.full_name}/issues/comments/{dashboard.id}"


def issue_comments_path(repository: Repository, number: int) -> str:
    return f"/repos/{repository.full_name}/issues/{number}/comments"


class GitHubGateway:
    """Everything the sync reads from and writes to GitHub."""

    def __init__(self, api: GitHubApi, bot_login: str, git: GitMerges):
        self.api = api
        self.bot_login = bot_login
        self.git = git
        self.clean_base_merges: dict[tuple[str, str, str], bool] = {}
        self.known_base_changes: dict[tuple[str, str, str], BaseChanges | None] = {}
        self.held_commits: dict[tuple[str, str, str], bool] = {}
        self.rules: dict[str, BranchRules] = {}
        self.bypasses: dict[tuple[str, int], RulesetBypass] = {}
        self.app_ids: dict[str, int | None] = {}
        self.permissions: dict[tuple[str, str], str] = {}
        self.team_memberships: dict[tuple[str, str], bool] = {}
        self.ci_workflows: dict[str, frozenset[int]] = {}

    # Reading the set.

    def branch_head(self, repository: Repository, branch: str) -> str | None:
        try:
            ref = self.api.request(
                "GET", f"/repos/{repository.full_name}/git/ref/heads/{quoted(branch)}"
            )
        except ApiError as error:
            if error.status == 404:
                return None
            raise
        # A ref that names no branch exactly lists the refs it prefixes.
        if not isinstance(ref, Mapping) or ref.get("ref") != f"refs/heads/{branch}":
            return None
        return ref["object"]["sha"]

    def pull_requests_from(
        self, repository: Repository, branch: str
    ) -> list[PullRequest]:
        items = self.api.pages(
            f"/repos/{repository.full_name}/pulls",
            {"state": "all", "head": f"{resolve.ORGANISATION}:{branch}"},
        )
        return [parse_pull_request(repository, item) for item in items]

    def pull_request(self, repository: Repository, number: int) -> PullRequest:
        item = self.api.request("GET", pull_request_path(repository, number))
        return parse_pull_request(repository, item)

    def merge_state(self, pull_request: PullRequest) -> tuple[bool | None, str]:
        """Whether the pull request merges without conflicts (None while GitHub
        computes it), and its `mergeable_state`."""
        item = self.api.request(
            "GET", pull_request_path(pull_request.repository, pull_request.number)
        )
        if parse_pull_request(pull_request.repository, item) != pull_request:
            return None, "changed"
        return item.get("mergeable"), item.get("mergeable_state") or MERGE_STATE_UNKNOWN

    def refresh_protection(self) -> None:
        self.rules.clear()
        self.bypasses.clear()

    def allows_merge_method(self, repository: Repository) -> bool:
        settings = self.api.graphql(
            MERGE_METHOD_QUERY, {"owner": resolve.ORGANISATION, "name": repository.name}
        )["repository"]
        field = (
            "squashMergeAllowed"
            if repository.merge_method is MergeMethod.SQUASH
            else "mergeCommitAllowed"
        )
        return settings[field] and not settings["isArchived"]

    def branch_rules(self, repository: Repository) -> BranchRules:
        if repository.name not in self.rules:
            self.rules[repository.name] = parse_branch_rules(
                self.api.pages(
                    f"/repos/{repository.full_name}/rules/branches/"
                    f"{quoted(repository.integration_branch)}"
                )
            )
        return self.rules[repository.name]

    def ruleset_bypass(self, repository: Repository, ruleset_id: int) -> RulesetBypass:
        """Whether the App bypasses a ruleset that applies to the repository,
        one of its own or one of the organisation."""
        key = (repository.name, ruleset_id)
        if key not in self.bypasses:
            self.bypasses[key] = parse_ruleset_bypass(
                self.api.request(
                    "GET", f"/repos/{repository.full_name}/rulesets/{ruleset_id}"
                )
            )
        return self.bypasses[key]

    def app_id(self, slug: str) -> int | None:
        """The id of the GitHub App of a slug; None when GitHub has no App of
        that slug."""
        if slug not in self.app_ids:
            try:
                item = self.api.request(
                    "GET", f"/apps/{urllib.parse.quote(slug, safe='')}"
                )
            except ApiError as error:
                if error.status != 404:
                    raise
                self.app_ids[slug] = None
            else:
                self.app_ids[slug] = item["id"]
        return self.app_ids[slug]

    def check_runs(self, repository: Repository, commit: str) -> list[CheckRun]:
        return parse_check_runs(
            self.api.pages(
                f"/repos/{repository.full_name}/commits/{commit}/check-runs",
                {"filter": "latest"},
                key="check_runs",
            )
        )

    def statuses(self, repository: Repository, commit: str) -> list[CommitStatus]:
        return parse_statuses(
            self.api.pages(f"/repos/{repository.full_name}/commits/{commit}/statuses")
        )

    def review_decision(self, pull_request: PullRequest) -> ReviewDecision:
        data = self.api.graphql(
            REVIEW_DECISION_QUERY,
            {
                "owner": resolve.ORGANISATION,
                "name": pull_request.repository.name,
                "number": pull_request.number,
            },
        )
        return parse_review_decision(
            data["repository"]["pullRequest"]["reviewDecision"]
        )

    def ci_workflows_of(self, repository: Repository) -> frozenset[int]:
        if repository.name not in self.ci_workflows:
            self.ci_workflows[repository.name] = ci_workflow_ids(
                repository,
                self.api.pages(
                    f"/repos/{repository.full_name}/actions/workflows", key="workflows"
                ),
            )
        return self.ci_workflows[repository.name]

    def ci_run(self, pull_request: PullRequest) -> CiRun | None:
        return latest_ci_run(
            self.pull_request_runs(pull_request),
            self.ci_workflows_of(pull_request.repository),
        )

    def compare(self, repository: Repository, base: str, head: str) -> Comparison:
        """The comparison of `base`, a branch or a commit, with the commit
        `head`. It asks for one commit a page: the bot reads none of the
        commits of the comparison."""
        return parse_comparison(
            self.api.request(
                "GET",
                f"/repos/{repository.full_name}/compare/{quoted(base)}...{head}",
                {"per_page": 1},
            )
        )

    def is_behind(self, pull_request: PullRequest) -> bool:
        comparison = self.compare(
            pull_request.repository, pull_request.base_branch, pull_request.head_commit
        )
        return comparison.behind_by > 0

    def base_changes(self, pull_request: PullRequest) -> BaseChanges | None:
        """What makes the CI of the pull request out of date with its base;
        None when nothing does. Every call reads the head of the base again,
        and each pair of a base and a head is compared once a sync."""
        repository = pull_request.repository
        if (
            not repository.tests_by_project
            or pull_request.base_branch != repository.integration_branch
        ):
            return None
        head = pull_request.head_commit
        comparison = self.compare(repository, pull_request.base_branch, head)
        if not comparison.behind_by:
            return None
        key = (repository.name, comparison.base, head)
        if key not in self.known_base_changes:
            self.known_base_changes[key] = self.check_base_changes(
                repository, comparison, head
            )
        return self.known_base_changes[key]

    def check_base_changes(
        self, repository: Repository, comparison: Comparison, head: str
    ) -> BaseChanges | None:
        """A comparison that the bot cannot make counts as a common project: a
        run that cannot tell what changed covers every project."""
        try:
            return self.git.base_changes(
                repository, comparison.merge_base, comparison.base, head
            )
        except (GitError, ProjectReachError, UnicodeError) as error:
            detail = f" {error}" if repository.public else ""
            warn(
                "The bot could not compare the projects of a pull request of a "
                f"{'public' if repository.public else 'private'} hub with the "
                f"changes of its base.{detail}"
            )
            return UNKNOWN_BASE_CHANGES

    def open_pull_requests_into_the_base(
        self, repository: Repository
    ) -> list[RelaySubject]:
        items = self.api.pages(
            f"/repos/{repository.full_name}/pulls",
            {"state": "open", "base": repository.integration_branch},
        )
        return [subject_of_pull_request(item) for item in items]

    def start_sync(self, repository: Repository, subject: RelaySubject) -> None:
        start_sync(self.api, dispatch_inputs(repository, subject))

    def is_clean_base_merge(self, mismatch: Mismatch) -> bool:
        """Whether the head of the branch differs from the commit the job ran
        with by a clean merge of its base alone."""
        return self.differs_by_clean_base_merge(
            mismatch.repository, mismatch.tested.commit, mismatch.current
        )

    def differs_by_clean_base_merge(
        self, repository: Repository, tested: str, head: str
    ) -> bool:
        """Whether `head` differs from the commit `tested` by a clean merge of
        the base of the repository alone. Each pair is checked once a sync:
        the jobs of a run share the commits they ran with."""
        key = (repository.name, tested, head)
        if key not in self.clean_base_merges:
            self.clean_base_merges[key] = self.check_clean_base_merge(
                repository, tested, head
            )
        return self.clean_base_merges[key]

    def check_clean_base_merge(
        self, repository: Repository, tested: str, head: str
    ) -> bool:
        """Whether git merges the commit `tested` and the newest commit of
        the base that the head holds, without a conflict, into the tree of
        the head. A merge that the bot cannot check counts as no clean merge:
        a job that ran `tested` stays out of date, and an approval of
        `tested` is dismissed."""
        try:
            base = self.compare(repository, repository.integration_branch, head)
            merge_base = self.compare(repository, base.merge_base, tested)
        except ApiError as error:
            # GitHub knows no such commit, or no history that the two share.
            if error.status == 404:
                return False
            raise
        try:
            return self.git.is_clean_merge(
                repository, merge_base.merge_base, tested, base.merge_base, head
            )
        except GitError as error:
            if not repository.public:
                warn("Git could not confirm a clean base merge in a private repository.")
                return False
            warn(
                f"The bot counts {repository.name} at {short(tested)} and at "
                f"{short(head)} as different: it did not check whether "
                f"{short(head)} differs from {short(tested)} by a clean merge of "
                f"`{repository.integration_branch}` alone. {error}"
            )
            return False

    def holds(self, repository: Repository, commit: str, ancestor: str) -> bool:
        """Whether `commit` holds `ancestor`. Each pair is checked once a
        sync: the jobs of a run share the commits they ran with."""
        key = (repository.name, commit, ancestor)
        if key not in self.held_commits:
            self.held_commits[key] = self.check_holds(repository, commit, ancestor)
        return self.held_commits[key]

    def check_holds(self, repository: Repository, commit: str, ancestor: str) -> bool:
        """Whether `ancestor` has no commit that `commit` lacks."""
        try:
            comparison = self.compare(repository, ancestor, commit)
        except ApiError as error:
            # GitHub knows no such commit, or no history that the two share.
            if error.status == 404:
                return False
            raise
        return comparison.behind_by == 0

    def pull_request_runs(self, pull_request: PullRequest) -> list[Mapping]:
        """Every workflow run of the head commit of the pull request, for the
        pull_request event."""
        return self.api.pages(
            f"/repos/{pull_request.repository.full_name}/actions/runs",
            {"head_sha": pull_request.head_commit, "event": "pull_request"},
            key="workflow_runs",
        )

    def recorded_runs(
        self, pull_request: PullRequest, records: RunRecords
    ) -> list[RecordedRun]:
        runs = latest_run_of_each_workflow(self.pull_request_runs(pull_request))
        return [
            self.recorded_run(pull_request.repository, run, records) for run in runs
        ]

    def recorded_run(
        self, repository: Repository, run: Mapping, records: RunRecords
    ) -> RecordedRun:
        path = f"/repos/{repository.full_name}/actions/runs/{run['id']}"
        jobs = self.api.pages(f"{path}/jobs", {"filter": "latest"}, key="jobs")
        artifacts = parse_artifacts(
            self.api.pages(f"{path}/artifacts", key="artifacts")
        )
        return RecordedRun(
            repository=repository,
            id=run["id"],
            name=f"{run['name']} #{run['run_number']}",
            url=run["html_url"],
            completed=run["status"] == "completed",
            records=tuple(
                JobRecord(
                    job,
                    None
                    if artifact.expired
                    else records.tested_set(self.api.download(artifact.download_url)),
                )
                for job, artifact in recorded_jobs(
                    jobs, artifacts, records.artifact_name
                )
            ),
        )

    # The gate.

    def gate(self, pull_request: PullRequest) -> Gate | None:
        return current_gate(
            self.statuses(pull_request.repository, pull_request.head_commit),
            self.bot_login,
        )

    def post_gate(self, pull_request: PullRequest, gate: Gate) -> None:
        body = {
            "state": gate.state,
            "context": STATUS_CONTEXT,
            "description": gate.description,
        }
        if gate.target_url is not None:
            body["target_url"] = gate.target_url
        self.api.request(
            "POST",
            f"/repos/{pull_request.repository.full_name}/statuses/{pull_request.head_commit}",
            body=body,
        )

    # The comments.

    def dashboard(self, pull_request: PullRequest) -> Dashboard | None:
        """The oldest dashboard the bot wrote on the pull request."""
        path = issue_comments_path(pull_request.repository, pull_request.number)
        for comment in self.api.pages(path):
            if self.is_dashboard(comment):
                return self.dashboard_of(pull_request, comment)
        return None

    def is_dashboard(self, comment: Mapping) -> bool:
        """Whether the bot wrote the comment as a dashboard. Anyone can write
        the marker; only the bot can write as the bot."""
        written_by_the_bot = comment["user"]["login"] == self.bot_login
        return written_by_the_bot and comment["body"].startswith(DASHBOARD_MARKER)

    @staticmethod
    def dashboard_of(pull_request: PullRequest, comment: Mapping) -> Dashboard:
        return Dashboard(
            pull_request=pull_request,
            id=comment["id"],
            node_id=comment["node_id"],
            url=comment["html_url"],
            body=comment["body"],
        )

    def comment_body(self, dashboard: Dashboard) -> str:
        return self.api.request("GET", comment_path(dashboard))["body"]

    def comment_editor(self, dashboard: Dashboard) -> str | None:
        data = self.api.graphql(COMMENT_EDITOR_QUERY, {"id": dashboard.node_id})
        return parse_editor(data["node"])

    def create_comment(self, pull_request: PullRequest, body: str) -> str:
        """Write a comment on the pull request, and return its URL."""
        comment = self.api.request(
            "POST",
            issue_comments_path(pull_request.repository, pull_request.number),
            body={"body": body},
        )
        return comment["html_url"]

    def update_comment(self, dashboard: Dashboard, body: str) -> None:
        self.api.request("PATCH", comment_path(dashboard), body={"body": body})

    # The actions.

    def permission(self, repository: Repository, login: str) -> str:
        key = (repository.name, login)
        if key not in self.permissions:
            self.permissions[key] = read_permission(self.api, repository, login)
        return self.permissions[key]

    def is_team_member(self, team_slug: str, login: str) -> bool:
        """Whether `login` is an active member of `team_slug` in the
        organisation."""
        key = (team_slug.casefold(), login.casefold())
        if key not in self.team_memberships:
            self.team_memberships[key] = read_team_membership(
                self.api, team_slug, login
            )
        return self.team_memberships[key]

    def approve(self, pull_request: PullRequest, body: str) -> None:
        path = pull_request_path(pull_request.repository, pull_request.number)
        self.api.request(
            "POST",
            f"{path}/reviews",
            body={
                "commit_id": pull_request.head_commit,
                "event": "APPROVE",
                "body": body,
            },
        )

    def merged_commit(self, pr: PullRequest, reason: str) -> str | None:
        """Confirm a merge only for this exact head and target."""
        try:
            item = self.api.request("GET", pull_request_path(pr.repository, pr.number))
            if item["merged"] is False:
                return None
            if (
                item["merged"] is True
                and item["head"]["sha"] == pr.head_commit
                and item["base"]["ref"] == pr.base_branch
                and item["merge_commit_sha"]
            ):
                return item["merge_commit_sha"]
        except MERGE_ERRORS as error:
            raise MergeRefused(
                f"{reason} GitHub could not confirm the merge outcome. Check {pr.label} before resuming."
            ) from error
        raise MergeRefused(
            f"{reason} GitHub did not confirm the expected merge of {pr.label}."
        )

    def merge(self, pull_request: PullRequest, commit: MergeCommit) -> str:
        """Merge the pull request at its head commit, and return the merge
        commit. A call that fails is checked against the pull request: GitHub
        can merge it and still fail the response."""
        path = pull_request_path(pull_request.repository, pull_request.number)
        body = {
            "merge_method": commit.method.value,
            "sha": pull_request.head_commit,
            "commit_message": commit.message,
        }
        if commit.title is not None:
            body["commit_title"] = commit.title
        try:
            response = self.api.request("PUT", f"{path}/merge", body=body)
            if response.get("merged") is False:
                raise MergeRefused(
                    response.get("message") or "GitHub declined the merge."
                )
            return response["sha"]
        except ApiError as error:
            reason = " ".join(error.message.split())[:2000]
            if error.status is not None:
                reason += f" (HTTP {error.status})"
            if error.request_id:
                reason += f" GitHub request ID `{error.request_id}`."
            protected = error.message.rstrip(".") == "Protected branch update failed"
            if protected:
                reason += (
                    f" GitHub did not identify a rule. Check the [rules for "
                    f"{pull_request.repository.integration_branch}](https://github.com/"
                    f"{pull_request.repository.full_name}/rules?ref=refs%2Fheads%2F"
                    f"{pull_request.repository.integration_branch}) and the required checks "
                    f"on `{short(pull_request.head_commit)}`."
                )
            merged = self.merged_commit(pull_request, reason)
            if merged is not None:
                return merged
            retryable = error.status in (None, 500, 502, 503, 504) or (
                protected and error.status in (405, 409)
            )
            raise MergeRefused(reason, retryable) from error

    def update_branch(self, pr: PullRequest) -> BranchUpdate | None:
        """Merge the integration branch into the PR, or return None when
        the PR already holds its base. Check both tips again before pushing."""
        repository = pr.repository
        if (
            not pr.is_open
            or not set_name_of(pr.head_branch, pr.from_fork)
            or pr.base_branch != repository.integration_branch
        ):
            raise UpdateRefused("Check the head and target branches.")

        def checked_base() -> str:
            base = self.branch_head(repository, pr.base_branch)
            if not base or self.pull_request(repository, pr.number) != pr:
                raise UpdateRefused("The PR changed. Check the dashboard again.")
            return base

        base = checked_base()
        if not self.compare(repository, base, pr.head_commit).behind_by:
            return None

        def check_tips() -> None:
            if checked_base() != base:
                raise UpdateRefused("The base moved. Check the dashboard again.")

        return self.git.merge_base_into_branch(pr, base, check_tips)

    def rerun(self, run: RecordedRun) -> None:
        self.api.request(
            "POST", f"/repos/{run.repository.full_name}/actions/runs/{run.id}/rerun"
        )

    # The OpenCodeReview review.

    def reviews(self, pull_request: PullRequest) -> list[Review]:
        path = pull_request_path(pull_request.repository, pull_request.number)
        return parse_reviews(self.api.pages(f"{path}/reviews"))

    def dismiss_review(
        self, pull_request: PullRequest, review: Review, message: str
    ) -> None:
        path = pull_request_path(pull_request.repository, pull_request.number)
        self.api.request(
            "PUT",
            f"{path}/reviews/{review.id}/dismissals",
            body={"message": message, "event": "DISMISS"},
        )

    @staticmethod
    def sleep(seconds: float) -> None:
        time.sleep(seconds)


def warn(text: str) -> None:
    """A warning on the run of the sync, which goes on."""
    print(f"::warning::{resolve.escape_workflow_command(text)}")


# The merges git checks -------------------------------------------------------

# The exit code of `git merge-tree` for a merge with conflicts.
MERGE_TREE_CONFLICTS = 1
# A git command that runs longer fails, well within the 15 minutes of the
# sync job.
GIT_TIMEOUT_SECONDS = 120


@dataclass(frozen=True)
class BranchUpdate:
    commit: str
    used_claude: bool


class UpdateRefused(MergeSetError):
    """A fixed, public reason for leaving a PR branch alone."""


class GitError(MergeSetError):
    """A git command that failed."""


def read_permission(api: GitHubApi, repository: Repository, login: str) -> str:
    """The permission of a user on a repository (`admin`, `write`, `read`),
    or NO_PERMISSION for a user that GitHub does not know there."""
    try:
        response = api.request(
            "GET", f"/repos/{repository.full_name}/collaborators/{login}/permission"
        )
    except ApiError as error:
        if error.status != 404:
            raise
        return NO_PERMISSION
    return response["permission"]


def read_team_membership(api: GitHubApi, team_slug: str, login: str) -> bool:
    """Whether `login` is an active member of `team_slug` in the organisation.
    GitHub answers 404 when the user is not a member of the team, and 200 with
    state `pending` for an invitation that is not yet accepted."""
    try:
        response = api.request(
            "GET",
            f"/orgs/{resolve.ORGANISATION}/teams/"
            f"{urllib.parse.quote(team_slug, safe='')}/memberships/"
            f"{urllib.parse.quote(login, safe='')}",
        )
    except ApiError as error:
        if error.status != 404:
            raise
        return False
    return isinstance(response, Mapping) and response.get("state") == "active"


def github_remote(repository: Repository) -> str:
    return f"{repository.url}.git"


class GitMerges:
    """The merges the sync asks git for. Each one runs in a scratch
    repository that fetches the commits it merges from GitHub, with their
    trees and without their files: git fetches the files the merge reads,
    those that both sides changed, as it reads them."""

    def __init__(
        self, token: str, remote_of: Callable[[Repository], str] = github_remote
    ):
        self.remote_of = remote_of
        self.claude = None
        credentials = base64.b64encode(f"x-access-token:{token}".encode()).decode()
        self.environment = {
            **resolve.git_environment(),
            # The git configuration of the host changes no merge, and the
            # token of the App is the one credential that goes to GitHub.
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_COUNT": "1",
            "GIT_CONFIG_KEY_0": "http.https://github.com/.extraHeader",
            "GIT_CONFIG_VALUE_0": f"AUTHORIZATION: basic {credentials}",
        }

        self.environment.pop("CLAUDE_CODE_OAUTH_TOKEN", None)

    def is_clean_merge(
        self,
        repository: Repository,
        merge_base: str,
        ours: str,
        theirs: str,
        head: str,
    ) -> bool:
        """Whether `head` holds the merge of `ours` and `theirs` from
        `merge_base` and nothing else: git merges the two without a
        conflict, into the tree of `head`."""
        with tempfile.TemporaryDirectory(prefix="merge-set-") as scratch:
            self.fetch(
                scratch, repository, (merge_base, ours, theirs, head), shallow=True
            )
            merge = (
                "merge-tree",
                "--write-tree",
                f"--merge-base={merge_base}",
                ours,
                theirs,
            )
            merged = self.run(scratch, *merge)
            if merged.returncode == MERGE_TREE_CONFLICTS:
                return False
            if merged.returncode != 0:
                raise git_failure(merge, merged)
            head_tree = self.git(scratch, "rev-parse", f"{head}^{{tree}}")
            return merged.stdout.splitlines()[0] == head_tree.strip()

    def base_changes(
        self, repository: Repository, merge_base: str, base: str, head: str
    ) -> BaseChanges | None:
        """The commits of `base` that `head` lacks and that reach a project
        that the changes of `head` since `merge_base` reach. The definition of
        the projects is the one that `base` holds, never the one of the pull
        request, which nobody may have reviewed."""
        with tempfile.TemporaryDirectory(prefix="merge-set-") as scratch:
            self.fetch(scratch, repository, (base, head), shallow=False)
            commits = [
                parse_base_commit(line)
                for line in self.git(
                    scratch, "log", "--first-parent", "--format=%H %s", f"{head}..{base}"
                ).splitlines()
            ]
            changes = [
                self.changed_files(scratch, merge_base, base),
                self.changed_files(scratch, merge_base, head),
                *(
                    self.changed_files(scratch, f"{commit.commit}^1", commit.commit)
                    for commit in commits
                ),
            ]
            files = merged_files(
                *(self.regular_files(scratch, tree) for tree in (merge_base, base, head))
            )
            script = self.git(
                scratch, "cat-file", "blob", f"{base}:{PROJECT_REACH_SCRIPT}"
            )
        base_reach, head_reach, *reached = projects_reached(script, files, changes)
        return common_changes(
            base_reach, head_reach, list(zip(commits, reached, strict=True))
        )

    def changed_files(self, scratch: str, before: str, after: str) -> list[str]:
        """The paths that differ between two commits, as the CI of a hub reads
        them: a file that moved counts at its old and at its new path."""
        listing = self.git(
            scratch, "diff", "--no-renames", "--name-only", "-z", before, after
        )
        return listing.split("\0")[:-1]

    def regular_files(self, scratch: str, commit: str) -> list[str]:
        """The path of each file of a commit that is no symbolic link and no
        submodule."""
        entries = self.git(scratch, "ls-tree", "-r", "-z", commit).split("\0")[:-1]
        return [
            path
            for metadata, _, path in (entry.partition("\t") for entry in entries)
            if metadata.startswith("100")
        ]

    def fetch(
        self,
        scratch: str,
        repository: Repository,
        commits: Sequence[str],
        *,
        shallow: bool,
    ) -> None:
        self.git(scratch, "init", "--quiet", "--bare")
        self.git(scratch, "remote", "add", "origin", self.remote_of(repository))
        self.git(scratch, "config", "remote.origin.promisor", "true")
        self.git(scratch, "config", "remote.origin.partialCloneFilter", "blob:none")
        self.git(
            scratch,
            "fetch",
            "--quiet",
            "--no-tags",
            "--filter=blob:none",
            *(["--depth=1"] if shallow else []),
            "origin",
            *dict.fromkeys(commits),
        )

    def merge_base_into_branch(
        self, pr: PullRequest, base: str, check_tips: Callable[[], None]
    ) -> BranchUpdate:
        """Create a two-parent commit without checking out either branch.
        The lease rejects even a concurrent rewind or deletion of the PR ref."""
        with tempfile.TemporaryDirectory(prefix="merge-set-") as scratch:
            self.fetch(scratch, pr.repository, (pr.head_commit, base), shallow=False)
            merge = (
                "-c",
                "merge.conflictStyle=diff3",
                "merge-tree",
                "--write-tree",
                "-z",
                "--no-messages",
                pr.head_commit,
                base,
            )
            result = self.run(scratch, *merge)
            if result.returncode not in (0, MERGE_TREE_CONFLICTS):
                raise git_failure(merge, result)
            tree, *stages = result.stdout.rstrip("\0").split("\0")
            conflicts = result.returncode == MERGE_TREE_CONFLICTS
            if conflicts:
                tree = self.resolve_tree(scratch, tree, stages)
            message = f"Merge {pr.base_branch} into {pr.head_branch}"
            if conflicts:
                message += " with conflicts resolved by Claude"
            commit = self.git(
                scratch,
                "-c",
                "user.name=peppy-merge-set[bot]",
                "-c",
                "user.email=peppy-merge-set[bot]@users.noreply.github.com",
                "commit-tree",
                tree,
                "-p",
                pr.head_commit,
                "-p",
                base,
                "-m",
                message,
            ).strip()
            check_tips()
            ref = f"refs/heads/{pr.head_branch}"
            self.git(
                scratch,
                "push",
                "--quiet",
                f"--force-with-lease={ref}:{pr.head_commit}",
                "origin",
                f"{commit}:{ref}",
            )
            return BranchUpdate(commit, conflicts)

    def resolve_tree(self, scratch: str, tree: str, stages: Sequence[str]) -> str:
        # The relay and the OpenCodeReview triggers also import merge_set,
        # but only the sync has the Claude runner.
        import resolve_conflicts

        # Each record from merge-tree -z is mode, object, stage, TAB, path.
        # Stages 2 and 3 are the PR and its base. Require regular files of
        # the same mode on both sides so no path or mode decision goes to Claude.
        entries: dict[str, dict[str, str]] = {}
        for record in stages:
            metadata, path = record.split("\t", 1)
            mode, _, stage = metadata.split()
            entries.setdefault(path, {})[stage] = mode
        if not entries or any(
            modes.get("2") not in ("100644", "100755") or modes["2"] != modes.get("3")
            for modes in entries.values()
        ):
            raise UpdateRefused(
                "Resolve the file type, path or mode conflict manually."
            )

        files = {
            path: self.git(scratch, "cat-file", "blob", f"{tree}:{path}")
            for path in entries
        }
        if self.claude is None:
            self.claude = resolve_conflicts.Claude()
        try:
            resolutions = self.claude.resolve(files)
        except resolve_conflicts.ConflictError as error:
            raise UpdateRefused(str(error)) from error

        self.git(scratch, "read-tree", tree)
        for path, text in resolutions.items():
            blob = self.git(scratch, "hash-object", "-w", "--stdin", data=text).strip()
            self.git(
                scratch, "update-index", "--cacheinfo", entries[path]["2"], blob, path
            )
        return self.git(scratch, "write-tree").strip()

    def git(self, scratch: str, *arguments: str, data: str | None = None) -> str:
        """What git prints; a git that fails raises a GitError."""
        result = self.run(scratch, *arguments, data=data)
        if result.returncode != 0:
            raise git_failure(arguments, result)
        return result.stdout

    def run(
        self, scratch: str, *arguments: str, data: str | None = None
    ) -> subprocess.CompletedProcess:
        command = ["git", "-C", scratch, *arguments]
        try:
            # Keep the original line endings of Git blobs and file names.
            result = subprocess.run(
                command,
                input=None if data is None else data.encode(),
                capture_output=True,
                env=self.environment,
                timeout=GIT_TIMEOUT_SECONDS,
                check=False,
            )
            return subprocess.CompletedProcess(
                command,
                result.returncode,
                result.stdout.decode(),
                result.stderr.decode(errors="replace"),
            )
        except subprocess.TimeoutExpired as error:
            raise GitError(
                f"`git {' '.join(arguments)}` did not end within "
                f"{GIT_TIMEOUT_SECONDS} seconds"
            ) from error


def git_failure(
    arguments: Sequence[str], result: subprocess.CompletedProcess
) -> GitError:
    return GitError(f"`git {' '.join(arguments)}` failed: {result.stderr.strip()}")


class ProjectReachError(MergeSetError):
    """A PROJECT_REACH_SCRIPT that gave no answer."""


# A run of PROJECT_REACH_SCRIPT that takes longer fails: it reads no file and
# makes no request.
PROJECT_REACH_TIMEOUT_SECONDS = 60


def projects_reached(
    script: str, files: Sequence[str], changes: Sequence[Sequence[str]]
) -> list[list[str]]:
    """The projects that each change reaches in a tree of `files`, as the text
    `script` of PROJECT_REACH_SCRIPT tells them. The script runs alone, with
    none of the variables of the sync, which hold its token."""
    with tempfile.TemporaryDirectory(prefix="merge-set-") as directory:
        path = Path(directory) / Path(PROJECT_REACH_SCRIPT).name
        path.write_text(script)
        try:
            run = subprocess.run(
                [sys.executable, "-I", "-X", "utf8", str(path)],
                input=json.dumps({"files": files, "changes": changes}),
                capture_output=True,
                encoding="utf-8",
                cwd=directory,
                env={},
                timeout=PROJECT_REACH_TIMEOUT_SECONDS,
                check=False,
            )
        except subprocess.TimeoutExpired as error:
            raise ProjectReachError(
                f"`{PROJECT_REACH_SCRIPT}` did not end within "
                f"{PROJECT_REACH_TIMEOUT_SECONDS} seconds"
            ) from error
    if run.returncode != 0:
        raise ProjectReachError(f"`{PROJECT_REACH_SCRIPT}` failed: {run.stderr.strip()}")
    return parse_projects_reached(run.stdout, len(changes))


def parse_projects_reached(text: str, change_count: int) -> list[list[str]]:
    try:
        answer = json.loads(text)
    except json.JSONDecodeError as error:
        raise ProjectReachError(
            f"the answer of `{PROJECT_REACH_SCRIPT}` is not JSON: {error}"
        ) from error
    if (
        not isinstance(answer, list)
        or len(answer) != change_count
        or not all(
            isinstance(reached, list)
            and all(isinstance(project, str) for project in reached)
            for reached in answer
        )
    ):
        raise ProjectReachError(
            f"the answer of `{PROJECT_REACH_SCRIPT}` is not a list of projects for "
            f"each of {change_count} changes"
        )
    return answer


# The sync --------------------------------------------------------------------


def read_set(gateway: GitHubGateway, name: str) -> SetState:
    heads = {
        repository: gateway.branch_head(repository, name) for repository in REPOSITORIES
    }
    # A repository without the branch can hold a merged pull request of the
    # set: GitHub deletes the branch of a merged pull request.
    pull_requests = {
        repository: gateway.pull_requests_from(repository, name)
        for repository in REPOSITORIES
    }
    return choose_set(name, heads, pull_requests)


def read_report(
    gateway: GitHubGateway,
    state: SetState,
    pull_request: PullRequest,
    previous: PullRequestReport | None = None,
) -> PullRequestReport:
    """For a final check, reuse the CI artifacts of the same heads and refresh
    the live branch protections, checks, approval, changes of the base and
    GitHub merge state."""
    repository = pull_request.repository
    rules = gateway.branch_rules(repository)
    runs = gateway.check_runs(repository, pull_request.head_commit)
    statuses = gateway.statuses(repository, pull_request.head_commit)
    waiting = {MERGE_STATE_UNKNOWN}
    if previous is not None and not admin_waiver(previous).waives_anything:
        waiting.add(MERGE_STATE_BLOCKED)
    mergeable, merge_state = computed_merge_state(gateway, pull_request, waiting)
    review = gateway.review_decision(pull_request)
    creator_apps = creator_apps_of(gateway, rules, statuses)
    checks = tuple(
        (check, required_check_state(check, runs, statuses, creator_apps))
        for check in rules.required_checks
    )
    return PullRequestReport(
        pull_request=pull_request,
        mergeable=mergeable,
        review=review,
        checks=checks,
        merge_state=merge_state,
        gate=current_gate(statuses, gateway.bot_login),
        ci=gateway.ci_run(pull_request) if previous is None else previous.ci,
        behind=rules.strict and gateway.is_behind(pull_request),
        stale=previous.stale
        if previous is not None
        else read_stale_jobs(gateway, state, pull_request),
        unbypassed_approval_rulesets=(
            unbypassed_approval_rulesets(gateway, repository, rules)
            if review is ReviewDecision.REVIEW_REQUIRED
            else ()
        ),
        waivable_checks=waivable_checks(gateway, repository, rules, checks),
        base_changes=gateway.base_changes(pull_request),
    )


def read_stale_jobs(
    gateway: GitHubGateway, state: SetState, pull_request: PullRequest
) -> tuple[StaleJob, ...]:
    """The out-of-date jobs of the runs of a pull request of peppy or of a
    hub. The CI of every other repository reads no branch of a set."""
    records = run_records_of(pull_request.repository)
    if records is None:
        return ()
    return tuple(
        stale_jobs(
            state,
            gateway.recorded_runs(pull_request, records),
            gateway.is_clean_base_merge,
            gateway.holds,
        )
    )


def creator_apps_of(
    gateway: GitHubGateway, rules: BranchRules, statuses: Sequence[CommitStatus]
) -> dict[str, int]:
    """The App of each bot user that created a status of a required check that
    names an App, by login. The bot asks GitHub only for these creators: the
    status of any other creator answers no such check. A creator that is a
    user, or whose App GitHub does not have, is not in it."""
    contexts = {
        check.context for check in rules.required_checks if check.integration_id
    }
    creators = {
        status.creator
        for status in statuses
        if status.context in contexts and status.creator is not None
    }
    apps = {}
    for creator in sorted(creators):
        slug = bot_app_slug(creator)
        app_id = None if slug is None else gateway.app_id(slug)
        if app_id is not None:
            apps[creator] = app_id
    return apps


def waivable_checks(
    gateway: GitHubGateway,
    repository: Repository,
    rules: BranchRules,
    checks: Sequence[tuple[RequiredCheck, CheckState]],
) -> tuple[RequiredCheck, ...]:
    """The required checks that have not passed and that only rulesets the App
    bypasses require: GitHub merges the pull request of the App without them,
    so the bot enforces them itself, and an admin of every repository of the
    set merges without them. The bot asks for the bypass of a ruleset only for
    a check that has not passed."""
    return tuple(
        check
        for check, state in checks
        if state is not CheckState.PASSED
        and rules.required_checks[check]
        and all(
            gateway.ruleset_bypass(repository, ruleset_id).bypassed
            for ruleset_id in rules.required_checks[check]
        )
    )


def unbypassed_approval_rulesets(
    gateway: GitHubGateway, repository: Repository, rules: BranchRules
) -> tuple[str, ...]:
    """The rulesets that require an approval on the integration branch of the
    repository and that the App does not bypass, by name."""
    bypasses = [
        gateway.ruleset_bypass(repository, ruleset_id)
        for ruleset_id in rules.approval_rulesets
    ]
    return tuple(bypass.name for bypass in bypasses if not bypass.bypassed)


def read_reports(
    gateway: GitHubGateway, state: SetState
) -> dict[str, PullRequestReport]:
    """A report of each open pull request of the set, by its label."""
    return {
        pull_request.label: read_report(gateway, state, pull_request)
        for pull_request in state.open_pull_requests()
    }


def read_dashboards(gateway: GitHubGateway, state: SetState) -> dict[str, Dashboard]:
    """The dashboard of each open and merged pull request of the set that has
    one, by its label."""
    dashboards = {}
    for pull_request in [*state.open_pull_requests(), *state.merged_pull_requests()]:
        dashboard = gateway.dashboard(pull_request)
        if dashboard is not None:
            dashboards[pull_request.label] = dashboard
    return dashboards


def read_requests(
    gateway: GitHubGateway, dashboards: Mapping[str, Dashboard]
) -> list[Request]:
    """The ticked boxes of the dashboards, each with the user who ticked it:
    the one who last edited the dashboard. A box no user ticked is dropped;
    the next write of its dashboard clears it."""
    requests = []
    for dashboard in dashboards.values():
        actions = ticked_actions(dashboard.body)
        if not actions:
            continue
        editor = gateway.comment_editor(dashboard)
        if editor is None:
            continue
        requests.extend(Request(action, editor, dashboard) for action in actions)
    return requests


def permissions_in_the_set(
    gateway: GitHubGateway, state: SetState, login: str
) -> dict[Repository, str]:
    """The permission of the user on each repository of the set."""
    return {
        member.repository: gateway.permission(member.repository, login)
        for member in state.members
    }


def access_refusals(
    gateway: GitHubGateway, state: SetState, logins: Sequence[str]
) -> dict[str, AccessRefusal]:
    """Why the bot does not act for each of the users it refuses. A user it
    acts for has no entry."""
    refusals = {}
    for login in logins:
        refusal = access_refusal(
            state, login, permissions_in_the_set(gateway, state, login)
        )
        if refusal is not None:
            refusals[login] = refusal
    return refusals


def set_gate(gateway: GitHubGateway, pull_request: PullRequest, gate: Gate) -> None:
    """Report `gate` on the head of the pull request, unless it is there
    already."""
    if gateway.gate(pull_request) == gate:
        return
    gateway.post_gate(pull_request, gate)


def write_dashboard(
    gateway: GitHubGateway,
    pull_request: PullRequest,
    existing: Dashboard | None,
    body: str,
) -> str:
    """Write `body` as the dashboard of the pull request, and return the URL
    of the dashboard. A dashboard someone edited since this run read it keeps
    that edit: the edit, most likely a ticked box, started a sync that waits
    behind this one and acts on it."""
    if existing is None:
        return gateway.create_comment(pull_request, body)
    if existing.body == body:
        return existing.url
    if gateway.comment_body(existing) != existing.body:
        return existing.url
    gateway.update_comment(existing, body)
    return existing.url


def dashboard_url(
    dashboards: Mapping[str, Dashboard], pull_request: PullRequest
) -> str:
    dashboard = dashboards.get(pull_request.label)
    return dashboard.url if dashboard is not None else pull_request.url


def computed_merge_state(
    gateway: GitHubGateway,
    pull_request: PullRequest,
    waiting_states: frozenset[str] | set[str],
) -> tuple[bool | None, str]:
    """Whether the pull request merges without conflicts and its
    `mergeable_state`, asked again while GitHub has not computed whether it
    merges or while its state is one of `waiting_states`. The last answer
    stands once every attempt is spent."""
    for attempt in range(MERGE_STATE_ATTEMPTS):
        mergeable, state = gateway.merge_state(pull_request)
        if state == "changed" or (
            mergeable is not None and state not in waiting_states
        ):
            break
        if attempt + 1 < MERGE_STATE_ATTEMPTS:
            gateway.sleep(MERGE_STATE_INTERVAL_SECONDS)
    return mergeable, state


def mergeable_states(waived: bool) -> frozenset[str]:
    """The merge states of a pull request the bot merges. GitHub reports a
    pull request that lacks an approval, or a required check, as blocked, and
    the App, a bypass actor of the rulesets that require them, merges it all
    the same when an admin waives them (`waived`)."""
    if waived:
        return MERGEABLE_STATES | {MERGE_STATE_BLOCKED}
    return MERGEABLE_STATES


def preflight(
    gateway: GitHubGateway,
    state: SetState,
    reports: Mapping[str, PullRequestReport],
    gate: Gate,
    remaining: Sequence[PullRequest],
) -> list[str]:
    """Confirm every outstanding merge against the exact set the user requested.
    A retry may have a shorter list, but never new heads, bases or waivers."""
    gateway.refresh_protection()
    reasons = []
    for pr in remaining:
        previous = reports[pr.label]
        fresh = read_report(gateway, state, pr, previous)
        if fresh.gate != gate:
            reasons.append(
                f"The merge-set status of {pr.label} does not confirm this run."
            )
        reasons.extend(
            block.text
            for block in pull_request_blockers(fresh)
            if not block.waived_for_admins
        )
        waiver = admin_waiver(fresh)
        if waiver != admin_waiver(previous):
            reasons.append(
                f"The approval or required checks of {pr.label} changed. Refresh the set."
            )
        rules = gateway.branch_rules(pr.repository)
        if (
            pr.repository.merge_method not in rules.allowed_methods
            or not gateway.allows_merge_method(pr.repository)
        ):
            reasons.append(
                f"{pr.label} does not allow the configured merge method `{pr.repository.merge_method.value}`."
            )
        if waiver.approval and not rules.approval_rulesets:
            reasons.append(
                f"GitHub requires an approval for {pr.label} but the bot cannot verify the bypass."
            )
        if fresh.merge_state == "changed":
            continue
        if fresh.merge_state not in mergeable_states(waiver.waives_anything):
            reasons.append(
                f"GitHub does not merge {pr.label} yet: its merge state is `{fresh.merge_state}`."
            )
        elif fresh.merge_state == MERGE_STATE_BLOCKED and rules.unverified:
            reasons.append(
                f"{pr.label} is blocked. The bot cannot verify {', '.join(rules.unverified)} under an admin waiver."
            )

    # Re-read membership last. The merge endpoint checks only the head of
    # the individual pull request it is about to merge.
    current = read_set(gateway, state.name)
    if current.members != state.members[-len(remaining) :]:
        reasons.append(
            "Set membership, a branch or a pull request changed during the checks. Refresh the set."
        )
    return reasons


# Keep confirmed merges in the report on API failures or malformed responses.
# The workflow reports the error type and safe diagnostics for these failures.
MERGE_ERRORS = (
    MergeSetError,
    resolve.ResolveError,
    OSError,
    ValueError,
    LookupError,
    TypeError,
    AttributeError,
)


def merge_in_order(
    gateway: GitHubGateway,
    state: SetState,
    pull_requests: Sequence[PullRequest],
    reports: Mapping[str, PullRequestReport],
    gate: Gate,
) -> MergeOutcome:
    """Reconcile a possible transient rejection once, without replaying
    merges that GitHub already committed."""

    def recheck(index: int) -> list[str]:
        try:
            return preflight(gateway, state, reports, gate, pull_requests[index:])
        except MERGE_ERRORS as error:
            # A failed read or malformed response must not discard the
            # confirmations for earlier members.
            warn(f"Set recheck failed ({type(error).__name__}).")
            return ["GitHub could not confirm the remaining set."]

    merged = []
    recheck_next = False
    for index, pr in enumerate(pull_requests):
        message = merge_commit(state.name, pr, pull_requests)
        try:
            if recheck_next:
                reasons = recheck(index)
                if reasons:
                    raise MergeRefused(
                        f"Stopped before attempting this merge. {' '.join(reasons)}"
                    )
                recheck_next = False
            try:
                commit = gateway.merge(pr, message)
            except MergeRefused as refusal:
                if not refusal.retryable:
                    raise
                warn("Merge refused. Rechecking the remaining set.")
                gateway.sleep(MERGE_STATE_INTERVAL_SECONDS)
                reasons = recheck(index)
                # A timed-out PUT can finish during the recheck, including
                # when the recheck itself fails or observes a changed set.
                reason = str(refusal)
                if reasons:
                    reason += f" Retry stopped. {' '.join(reasons)}"
                commit = gateway.merged_commit(pr, reason)
                if commit is not None:
                    recheck_next = True
                elif reasons:
                    raise MergeRefused(reason) from refusal
                else:
                    commit = gateway.merge(pr, message)
        except MERGE_ERRORS as error:
            reason = (
                str(error)
                if isinstance(error, MergeRefused)
                else f"Could not confirm the merge ({type(error).__name__}). Check the pull request before resuming."
            )
            return MergeOutcome(
                merged=tuple(merged),
                failure=MergeFailure(pr, reason),
                not_tried=tuple(pull_requests[index + 1 :]),
            )
        merged.append(MergedPullRequest(pr, commit))
    return MergeOutcome(tuple(merged), None, ())


def block_again(
    gateway: GitHubGateway,
    set_name: str,
    pull_requests: Sequence[PullRequest],
    dashboards: Mapping[str, Dashboard],
) -> str | None:
    """Try every gate and preserve the merge outcome even on cleanup failure."""
    failures = []
    for pull_request in pull_requests:
        pending = member_gate(set_name, dashboard_url(dashboards, pull_request))
        try:
            try:
                gateway.post_gate(pull_request, pending)
            except ApiError:
                set_gate(gateway, pull_request, pending)
        except MERGE_ERRORS as error:
            warn(f"Gate restoration failed ({type(error).__name__}).")
            failures.append(pull_request.label)
    if failures:
        return f"Failed to restore merge-set status on {', '.join(failures)}. Check the gates before resuming."
    return None


def report_action(
    gateway: GitHubGateway,
    state: SetState,
    destination: PullRequest,
    details: str,
    summary: str,
) -> None:
    """Replies can include errors, links and reviews from any member."""
    gateway.create_comment(
        destination, summary + "\n" if state.summarize_for(destination) else details
    )


def merge_the_set(
    gateway: GitHubGateway,
    state: SetState,
    reports: Mapping[str, PullRequestReport],
    dashboards: Mapping[str, Dashboard],
    request: Request,
    requesters: Sequence[str],
    run_url: str,
) -> MergeFailure | None:
    asked_on = request.dashboard.pull_request
    admin = is_admin_of_the_set(
        state, permissions_in_the_set(gateway, state, request.requester)
    )
    blockers = blockers_for(set_blockers(state, reports), admin)
    if blockers:
        report_action(
            gateway,
            state,
            asked_on,
            render_refusal(
                requesters, state.name, [blocker.text for blocker in blockers]
            ),
            "The set is blocked. Check the merge-set dashboard.",
        )
        return
    pull_requests = [member.pull_request for member in state.members]
    waivers = {
        pull_request.label: admin_waiver(reports[pull_request.label])
        for pull_request in pull_requests
    }
    gate = merging_gate(state.name, request.requester, run_url)
    pending = []
    outcome = None
    try:
        for pull_request in pull_requests:
            # A lost response can still mean the gate turned green.
            pending.append(pull_request)
            gateway.post_gate(pull_request, gate)
        reasons = preflight(gateway, state, reports, gate, pull_requests)
        if not reasons:
            outcome = merge_in_order(gateway, state, pull_requests, reports, gate)
            if outcome.failure:
                warn("Merge stopped. Check the merge report.")
    finally:
        restore_error = block_again(
            gateway,
            state.name,
            pending if outcome is None else outcome.unmerged,
            dashboards,
        )
    if outcome is None:
        if restore_error:
            reasons.append(restore_error)
        report_action(
            gateway,
            state,
            asked_on,
            render_refusal(requesters, state.name, reasons),
            "Preflight stopped the merge. Check the gates before resuming.",
        )
        return MergeFailure(asked_on, restore_error) if restore_error else None
    report = render_merge_report(
        state.name, requesters, outcome, waivers, restore_error
    )
    # The merged pull requests of the set get the report too: a box ticked on
    # the dashboard of one of them asked for the merge.
    summary = (
        "The set merged."
        if outcome.failure is None
        else "The merge stopped. Check the remaining pull requests and their gates."
    )
    for pull_request in [*pull_requests, *state.merged_pull_requests()]:
        report_action(gateway, state, pull_request, report, summary)
    write_merged_dashboards(
        gateway,
        [
            *(merged.pull_request for merged in outcome.merged),
            *state.merged_pull_requests(),
        ],
        dashboards,
        lambda pr: (
            f"{DASHBOARD_MARKER}\n### Set `{state.name}`\n\n{summary}\n"
            if state.summarize_for(pr)
            else render_merged_dashboard(state, outcome)
        ),
    )
    if restore_error and outcome.failure:
        return replace(
            outcome.failure, reason=f"{outcome.failure.reason} {restore_error}"
        )
    return outcome.failure


def rerun_out_of_date(
    gateway: GitHubGateway,
    state: SetState,
    reports: Mapping[str, PullRequestReport],
    request: Request,
    requesters: Sequence[str],
) -> bool:
    """Update each affected branch once, then retry only runs whose head
    still stands. Return whether any push changes the set under this sync."""
    asked_on = request.dashboard.pull_request
    out_of_date = [report for report in reports.values() if report.ci_out_of_date]
    if not out_of_date:
        report_action(
            gateway,
            state,
            asked_on,
            render_nothing_to_rerun(requesters, state.name),
            "No CI is out of date.",
        )
        return False

    updates = []
    unchanged = set()
    pushed = 0
    for report in out_of_date:
        pr = report.pull_request
        try:
            update = gateway.update_branch(pr)
        except UpdateRefused as error:
            updates.append(f"{pr.label} skipped. {error}")
            continue
        except (MergeSetError, OSError, UnicodeError):
            # Git diagnostics may include private file names and contents.
            updates.append(
                f"Could not update {pr.label}. Check the branch and merge manually."
            )
            continue
        if update is None:
            unchanged.add(pr.repository)
            continue
        pushed += 1
        resolution = " Claude resolved conflicts." if update.used_claude else ""
        updates.append(
            f"Merged `{pr.base_branch}` into {pr.label} at `{short(update.commit)}`."
            f"{resolution} The push starts fresh CI."
        )

    rerun, running = [], []
    for run in stale_runs(reports):
        if run.repository not in unchanged:
            continue
        if not run.completed:
            running.append(run)
            continue
        try:
            gateway.rerun(run)
            rerun.append(run)
        except ApiError:
            updates.append(
                f"Could not re-run {run_link(run)} of {run.repository.name}."
            )
    report_action(
        gateway,
        state,
        asked_on,
        render_rerun_report(requesters, state.name, rerun, running, updates),
        f"CI runs restarted: {len(rerun)}. Still running: {len(running)}. "
        f"Branches pushed for fresh CI: {pushed}. "
        f"Failed or skipped updates and reruns: {len(updates) - pushed}.",
    )
    return pushed > 0


def is_set_approver(gateway: GitHubGateway, login: str) -> bool:
    """Whether `login` is an active member of one of APPROVAL_TEAMS."""
    return any(gateway.is_team_member(team, login) for team in APPROVAL_TEAMS)


def approve_member(
    gateway: GitHubGateway,
    state: SetState,
    member: Member,
    reports: Mapping[str, PullRequestReport],
    requesters: Sequence[str],
) -> ApprovalEntry:
    count_text = pull_request_count_text(state.name, member)
    if count_text is not None:
        return ApprovalEntry(count_text)
    pull_request = member.pull_request
    report = reports[pull_request.label]
    approvers = approvers_for(pull_request, requesters)
    reviews = (
        gateway.reviews(pull_request)
        if report.review is ReviewDecision.REVIEW_REQUIRED
        else ()
    )
    skip = pre_approval_skip_text(
        pull_request, report, requesters, approvers, reviews, gateway.bot_login
    )
    if skip is not None:
        return ApprovalEntry(skip)
    try:
        gateway.approve(pull_request, approval_review_body(state.name, approvers))
    except ApiError as error:
        return ApprovalEntry(
            f"{pull_request.label} was not approved: {error.message}"
        )
    decision = gateway.review_decision(pull_request)
    approved_text = (
        f"{pull_request.label} approved at `{short(pull_request.head_commit)}`, "
        f"as {mention(approvers)} asked"
    )
    if decision is ReviewDecision.REVIEW_REQUIRED:
        return ApprovalEntry(
            f"{approved_text} (changes a file with a code owner, so it also needs "
            "the approval of that owner).",
            label=pull_request.label,
            decision=decision,
        )
    return ApprovalEntry(
        f"{approved_text}.", label=pull_request.label, decision=decision
    )


def approve_the_set(
    gateway: GitHubGateway,
    state: SetState,
    reports: Mapping[str, PullRequestReport],
    request: Request,
    requesters: Sequence[str],
) -> dict[str, ReviewDecision]:
    entries = [
        approve_member(gateway, state, member, reports, requesters)
        for member in state.members
    ]
    decisions = {
        entry.label: entry.decision
        for entry in entries
        if entry.label is not None and entry.decision is not None
    }
    report_action(
        gateway,
        state,
        request.dashboard.pull_request,
        render_approval_report(state.name, requesters, entries),
        f"The approval request added {len(decisions)} reviews. "
        "Check the dashboard for readiness.",
    )
    return decisions


def apply_approval_decisions(
    reports: Mapping[str, PullRequestReport],
    decisions: Mapping[str, ReviewDecision],
) -> dict[str, PullRequestReport]:
    """Update the review decision of each pull request that Approve approved,
    keeping the checks and staleness that Re-run saw before it ran."""
    updated = dict(reports)
    for label, decision in decisions.items():
        if label not in updated:
            continue
        report = updated[label]
        updated[label] = replace(
            report,
            review=decision,
            unbypassed_approval_rulesets=(
                report.unbypassed_approval_rulesets
                if decision is ReviewDecision.REVIEW_REQUIRED
                else ()
            ),
        )
    return updated


def handle_requests(
    gateway: GitHubGateway,
    state: SetState,
    dashboards: Mapping[str, Dashboard],
    requests: Sequence[Request],
    run_url: str,
) -> MergeFailure | None:
    """Act on each action once, for the first user who asked for it and whom
    the bot acts for: for Merge and Re-run, an admin of every repository of
    the set or the user who opened every pull request of the set and has write
    access to every repository of it; for Approve, an active member of
    `peppy-core-devs` or `peppy-super-admin`. Every other user who asked for
    it gets the reason the bot does not act for them, and the reports name the
    users it acts for alone. Re-run goes first, then Approve, then Merge.
    A push leaves the set for a new approval and merge request. Otherwise
    Merge sees the review decisions that Approve updated and the stale CI
    that Re-run found."""
    reports = read_reports(gateway, state)
    pushed = False
    for action in (Action.RERUN, Action.APPROVE, Action.MERGE):
        asked = [request for request in requests if request.action is action]
        if not asked:
            continue
        if pushed:
            report_action(
                gateway,
                state,
                asked[0].dashboard.pull_request,
                f"{mention(requesters_of(asked))}, the bot did not {action.value} "
                "the set because Re-run updated the branches. Review the new heads first.\n",
                f"The bot did not {action.value} the set. Review the new heads first.",
            )
            continue
        if action is Action.APPROVE:
            refused_logins = [
                login
                for login in requesters_of(asked)
                if not is_set_approver(gateway, login)
            ]
            if refused_logins:
                refused = next(
                    request for request in asked if request.requester in refused_logins
                )
                report_action(
                    gateway,
                    state,
                    refused.dashboard.pull_request,
                    render_approval_access_refusal(refused_logins),
                    "Access denied for the approval request.",
                )
            allowed = [
                request for request in asked if request.requester not in refused_logins
            ]
            if not allowed:
                continue
            decisions = approve_the_set(
                gateway, state, reports, allowed[0], requesters_of(allowed)
            )
            if decisions:
                reports = apply_approval_decisions(reports, decisions)
            continue
        refusals = access_refusals(gateway, state, requesters_of(asked))
        if refusals:
            refused = next(
                request for request in asked if request.requester in refusals
            )
            report_action(
                gateway,
                state,
                refused.dashboard.pull_request,
                render_access_refusal(action, refusals),
                f"Access denied for the requested action ({action.value}).",
            )
        allowed = [request for request in asked if request.requester not in refusals]
        if not allowed:
            continue
        requesters = requesters_of(allowed)
        match action:
            case Action.RERUN:
                pushed = rerun_out_of_date(
                    gateway, state, reports, allowed[0], requesters
                )
            case Action.MERGE:
                return merge_the_set(
                    gateway, state, reports, dashboards, allowed[0], requesters, run_url
                )


def write_merged_dashboards(
    gateway: GitHubGateway,
    pull_requests: Sequence[PullRequest],
    dashboards: Mapping[str, Dashboard],
    body_for: Callable[[PullRequest], str],
) -> None:
    """Refresh existing dashboards on merged pull requests."""
    for pull_request in pull_requests:
        dashboard = dashboards.get(pull_request.label)
        if dashboard is not None:
            write_dashboard(gateway, pull_request, dashboard, body_for(pull_request))


def dismiss_stale_approvals(
    gateway: GitHubGateway, pull_requests: Sequence[PullRequest]
) -> None:
    """Dismiss each approval of the reviewer of a commit that the head of its
    pull request moved away from by more than a clean merge of its base. The
    sync does it first, before it writes any gate: a new head has no
    `merge-set` status until then, so no pull request merges with a commit
    that the review did not read. The reviews of persons stay."""
    for pull_request in pull_requests:
        for approval in stale_reviewer_approvals(
            pull_request,
            gateway.reviews(pull_request),
            gateway.differs_by_clean_base_merge,
        ):
            gateway.dismiss_review(
                pull_request, approval, dismissal_message(pull_request)
            )


def read_pull_request_approval(
    gateway: GitHubGateway, pull_request: PullRequest
) -> PullRequestApproval:
    reviews = gateway.reviews(pull_request)
    approvals = reviewer_approvals(reviews)
    approved_at = approvals[-1].commit if approvals else None
    return PullRequestApproval(
        pull_request=pull_request,
        approved_at=approved_at,
        decision=(
            gateway.review_decision(pull_request) if approved_at is not None else None
        ),
        merge_set_approved=bool(standing_approvals_of(reviews, gateway.bot_login)),
    )


def read_set_approvals(gateway: GitHubGateway, state: SetState) -> SetApprovals:
    """The approvals of the reviewer on the open pull requests of the set.
    The approvals that stand are read after the dismissal of the stale ones,
    so each one is of the head or of a commit that the head differs from by
    a clean merge of its base alone."""
    return SetApprovals(
        tuple(
            read_pull_request_approval(gateway, pull_request)
            for pull_request in state.open_pull_requests()
        )
    )


def publish(
    gateway: GitHubGateway, state: SetState, dashboards: Mapping[str, Dashboard]
) -> None:
    """Keep the per-repository dashboards and the gates in sync."""
    if state.is_alone:
        publish_alone(gateway, state, dashboards)
        return
    reports = read_reports(gateway, state)
    approvals = read_set_approvals(gateway, state)

    def body_for(pr: PullRequest) -> str:
        return render_set_dashboard(
            state, reports, approvals, public_only=pr.repository.public
        )

    for pr in state.open_pull_requests():
        url = write_dashboard(gateway, pr, dashboards.get(pr.label), body_for(pr))
        set_gate(gateway, pr, member_gate(state.name, url))
    write_merged_dashboards(gateway, state.merged_pull_requests(), dashboards, body_for)


def publish_alone(
    gateway: GitHubGateway, state: SetState, dashboards: Mapping[str, Dashboard]
) -> None:
    """Keep the gate of a pull request that is alone in sync. It gets a new
    dashboard only while its CI is out of date, for the box that clears it."""
    out_of_date = {}
    for pr in state.open_pull_requests():
        changes = gateway.base_changes(pr)
        if changes is not None:
            out_of_date[pr.label] = changes

    def body_for(pr: PullRequest) -> str:
        if state.merged and state.summarize_for(pr):
            return render_alone_summary(state, out_of_date)
        return render_alone_dashboard(state, out_of_date)

    for pr in state.open_pull_requests():
        dashboard = dashboards.get(pr.label)
        changes = out_of_date.get(pr.label)
        if changes is not None:
            url = write_dashboard(gateway, pr, dashboard, body_for(pr))
            set_gate(gateway, pr, out_of_date_gate(pr, changes, url))
            continue
        set_gate(gateway, pr, alone_gate(state.name))
        if dashboard is not None:
            write_dashboard(gateway, pr, dashboard, body_for(pr))
    write_merged_dashboards(gateway, state.merged_pull_requests(), dashboards, body_for)


def sync_in_no_set(gateway: GitHubGateway, pull_request: PullRequest) -> None:
    """Keep the gate of an open pull request that no set is named after in
    sync: one from a fork, whose branch the bot cannot write, or from an
    integration branch. Its author merges the base into its branch."""
    dismiss_stale_approvals(gateway, [pull_request])
    changes = gateway.base_changes(pull_request)
    set_gate(
        gateway,
        pull_request,
        no_set_gate(pull_request)
        if changes is None
        else out_of_date_gate(pull_request, changes, None),
    )


def sync_each_open_pull_request(gateway: GitHubGateway, repository: Repository) -> None:
    """Start a sync for each open pull request into an integration branch that
    moved. Each one waits in the queue of its own set, so it changes nothing
    under a sync that merges that set. No later event repeats this refresh, so
    a sync that does not start keeps no other from its own, and then fails this
    run, which a user can re-run."""
    failures = 0
    for subject in gateway.open_pull_requests_into_the_base(repository):
        try:
            gateway.start_sync(repository, subject)
        except MERGE_ERRORS as error:
            warn(f"Could not start the sync of a pull request ({public_error(error)}).")
            failures += 1
    if failures:
        raise MergeSetError(f"{failures} syncs of open pull requests did not start")


def no_set_gate(pull_request: PullRequest) -> Gate:
    if pull_request.from_fork:
        return Gate("success", "From a fork, so not part of a set", None)
    return Gate(
        "success",
        status_description(f"From {pull_request.head_branch}, so not part of a set"),
        None,
    )


def sync(gateway: GitHubGateway, event: Event, run_url: str) -> None:
    set_name = event.set_name
    if set_name is None:
        if event.moves_the_base:
            sync_each_open_pull_request(gateway, event.repository)
        if event.pull_request is None:
            return
        pull_request = gateway.pull_request(event.repository, event.pull_request)
        if pull_request.is_open:
            sync_in_no_set(gateway, pull_request)
        return
    state = read_set(gateway, set_name)
    dismiss_stale_approvals(gateway, state.open_pull_requests())
    # The bodies as this run first read them: a dashboard someone edits
    # during the run is left for the sync that edit starts.
    dashboards = read_dashboards(gateway, state)
    requests = read_requests(gateway, dashboards)
    if state.is_alone:
        # Its pull request merges by its own merge button, so the one box of
        # its dashboard is Re-run.
        requests = [
            request for request in requests if request.action is Action.RERUN
        ]
    failure = None
    if requests:
        # Consume each merge request before opening the gates. If a comment
        # changed, leave all requests to the sync for that edit.
        merges = [
            request.dashboard for request in requests if request.action is Action.MERGE
        ]
        if any(gateway.comment_body(d) != d.body for d in merges):
            return
        consumed = []
        try:
            for dashboard in merges:
                body = TICKED_BOX.sub(
                    r"- [ ] <!-- merge-set:\g<action> -->", dashboard.body
                )
                # A write may succeed even if we lose its response.
                consumed.append(dashboard.pull_request)
                gateway.update_comment(dashboard, body)
                dashboards[dashboard.pull_request.label] = replace(dashboard, body=body)
            failure = handle_requests(gateway, state, dashboards, requests, run_url)
        except MERGE_ERRORS:
            for pr in consumed:
                try:
                    gateway.create_comment(
                        pr,
                        f"The [merge-set run]({run_url}) stopped with an error. "
                        "Check the status of every pull request and any other requested "
                        "actions before requesting another merge.\n",
                    )
                except MERGE_ERRORS as error:
                    warn(f"Could not post the notification ({type(error).__name__}).")
            raise
        previous = set(state.open_pull_requests())
        state = read_set(gateway, set_name)
        dismiss_stale_approvals(
            gateway, [pr for pr in state.open_pull_requests() if pr not in previous]
        )
    if failure is None:
        publish(gateway, state, dashboards)
        return
    message = f"The merge stopped at {failure.pull_request.label}. {failure.reason}"
    try:
        publish(gateway, state, dashboards)
    except MergeSetError as error:
        raise MergeSetError(f"{message} Dashboard refresh failed. {error}") from error
    raise MergeSetError(message)


# The relay -------------------------------------------------------------------

# The workflow of peppy that the relay starts, and the branch it runs from:
# that branch alone reaches the `merge-set` environment, which holds the key of
# the App for the sync.
SYNC_WORKFLOW = "merge-set.yml"
SYNC_WORKFLOW_REF = resolve.PEPPY_DEV_BRANCH


def dispatch_inputs(repository: Repository, subject: RelaySubject) -> dict[str, str]:
    """The inputs of the Merge set workflow for the subject of an event."""
    if subject.branch is None:
        raise MergeSetError("the subject of the event names no branch")
    return {
        "repository": repository.name,
        "branch": subject.branch,
        # A pull request from a fork deleted since it opened has no head
        # repository: it is from a fork all the same.
        "head-repository": subject.head_repository or "",
        "pull-request": ""
        if subject.pull_request is None
        else str(subject.pull_request),
    }


@dataclass(frozen=True)
class TickedBoxes:
    """The boxes that an edit of a merge-set comment ticked, and the user who
    made the edit."""

    requester: str
    actions: tuple[Action, ...]


def ticked_boxes_of_edit(payload: Mapping) -> TickedBoxes:
    """The boxes ticked in the comment after the edit and not before it. An
    edit that ticked no box (it unticked one, or changed other text) gives
    none."""
    try:
        body = payload["comment"]["body"]
        requester = payload["sender"]["login"]
        before = body_before_edit(payload)
    except (KeyError, TypeError) as error:
        raise MergeSetError(f"the `issue_comment` event lacks {error}") from error
    ticked_before = ticked_actions(before)
    return TickedBoxes(
        requester=requester,
        actions=tuple(
            action for action in ticked_actions(body) if action not in ticked_before
        ),
    )


def request_text(action: Action, set_name: str) -> str:
    match action:
        case Action.MERGE:
            return f"merge the set `{set_name}`"
        case Action.APPROVE:
            return f"approve the pull requests of the set `{set_name}`"
        case Action.RERUN:
            return f"re-run the out-of-date CI of the set `{set_name}`"


def render_request_received(ticked: TickedBoxes, set_name: str, run_url: str) -> str:
    requests = " and to ".join(
        request_text(action, set_name) for action in ticked.actions
    )
    return (
        f"@{ticked.requester}, the merge-set bot got your request to {requests}. "
        f"[This run]({run_url}) acts on it, and the bot reports the result here.\n"
    )


def dispatched_run_url(response: object) -> str:
    """The URL of the run that a dispatch with `return_run_details` started."""
    url = response.get("html_url") if isinstance(response, Mapping) else None
    if not isinstance(url, str):
        raise MergeSetError(
            f"the dispatch of {SYNC_WORKFLOW} names no run: {json.dumps(response)}"
        )
    return url


def start_sync(api: GitHubApi, inputs: Mapping[str, str]) -> str:
    """Start the Merge set workflow of peppy, and return the URL of its run."""
    response = api.request(
        "POST",
        f"/repos/{resolve.PEPPY_REPOSITORY}/actions/workflows/{SYNC_WORKFLOW}/dispatches",
        body={"ref": SYNC_WORKFLOW_REF, "inputs": inputs, "return_run_details": True},
    )
    return dispatched_run_url(response)


@dataclass(frozen=True)
class TokenScope:
    """The repositories and the permissions of an installation token of the
    merge-set App."""

    repositories: tuple[str, ...]
    permissions: tuple[tuple[str, str], ...]


# The token that starts the Merge set workflow: it can start the workflows of
# peppy and do nothing else.
SYNC_START_SCOPE = TokenScope((PEPPY.name,), (("actions", "write"),))


def pull_request_scope(repository: Repository) -> TokenScope:
    """The token that reads the pull request of an event that names it alone,
    and answers a ticked box on it: it can write the pull requests of the
    repository of the pull request and do nothing else."""
    return TokenScope((repository.name,), (("pull_requests", "write"),))


def relay(
    event_name: str,
    payload: Mapping,
    bot_login: str,
    api_for: Callable[[TokenScope], GitHubApi],
) -> str:
    """Start the Merge set workflow of peppy for a webhook event that can
    change a set, and answer the boxes that the event ticked. `api_for` gives
    the API of a token of the scope it is given. Returns what the relay did,
    for the log of the webhook."""
    subject = relay_subject(event_name, payload, bot_login)
    if subject is None:
        return f"The `{event_name}` event cannot change a set."
    full_name = (payload.get("repository") or {}).get("full_name", "")
    repository = subject.repository or repository_of_full_name(full_name)
    if repository is None:
        return f"No set spans the repository `{full_name}`."
    if subject.branch is None:
        subject = subject_of_pull_request(
            api_for(pull_request_scope(repository)).request(
                "GET", pull_request_path(repository, subject.pull_request)
            )
        )
    inputs = dispatch_inputs(repository, subject)
    run_url = start_sync(api_for(SYNC_START_SCOPE), inputs)
    started = f"Started {SYNC_WORKFLOW} of peppy for {json.dumps(inputs)}: {run_url}"
    if event_name != "issue_comment":
        return started
    ticked = ticked_boxes_of_edit(payload)
    if not ticked.actions:
        return started
    api_for(pull_request_scope(repository)).request(
        "POST",
        issue_comments_path(repository, subject.pull_request),
        body={"body": render_request_received(ticked, subject.branch, run_url)},
    )
    return (
        f"{started}. Answered the request of @{ticked.requester} "
        f"on #{subject.pull_request}."
    )


# The commands ----------------------------------------------------------------


def required(environment: Mapping[str, str], name: str) -> str:
    value = environment.get(name, "")
    if not value:
        raise MergeSetError(
            f"{name} is not set; this script runs in a GitHub Actions step"
        )
    return value


def run_sync(environment: Mapping[str, str]) -> None:
    # Step environment values appear in the public run log.
    event_path = Path(required(environment, "GITHUB_EVENT_PATH"))
    inputs = json.loads(event_path.read_text())["inputs"]
    event = parse_event(
        repository=inputs["repository"],
        branch=inputs["branch"],
        head_repository=inputs.get("head-repository", ""),
        pull_request=inputs.get("pull-request", ""),
    )
    bot_login = required(environment, "MERGE_SET_BOT_LOGIN")
    # The URL of this run of the Merge set workflow.
    run_url = (
        f"{required(environment, 'GITHUB_SERVER_URL')}/"
        f"{required(environment, 'GITHUB_REPOSITORY')}/actions/runs/"
        f"{required(environment, 'GITHUB_RUN_ID')}"
    )
    token = required(environment, "MERGE_SET_TOKEN")
    gateway = GitHubGateway(GitHubApi(token), bot_login, GitMerges(token))
    sync(gateway, event, run_url)


def run_repositories() -> None:
    resolve.append_to_runner_file(
        "GITHUB_OUTPUT", f"repositories={repository_list()}\n"
    )


def parse_arguments(argv: Sequence[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Merge the pull requests of a set together."
    )
    commands = parser.add_subparsers(
        dest="command", metavar="subcommand", required=True
    )
    commands.add_parser(
        "repositories",
        help="Name every repository of a set in the step's `repositories` output.",
    )
    commands.add_parser(
        "sync",
        help="Read the set of the event, act on its ticked boxes, and publish it.",
    )
    return parser.parse_args(argv)


def public_error(error: Exception) -> str:
    """API paths, exception messages and response bodies can name private changes."""
    details = [type(error).__name__]
    if isinstance(error, ApiError):
        if error.status is not None:
            details.append(f"HTTP {error.status}")
        if error.request_id:
            details.append(f"GitHub request ID {error.request_id}")
    elif error.__traceback__:
        frame = traceback.extract_tb(error.__traceback__)[-1]
        details.append(f"{Path(frame.filename).name}:{frame.lineno}")
    return f"Merge set failed ({', '.join(details)})."


def main(argv: Sequence[str]) -> int:
    arguments = parse_arguments(argv)
    try:
        match arguments.command:
            case "repositories":
                run_repositories()
            case "sync":
                run_sync(os.environ)
    except MERGE_ERRORS as error:
        print(f"::error::{resolve.escape_workflow_command(public_error(error))}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
