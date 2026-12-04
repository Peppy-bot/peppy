#!/usr/bin/env python3
"""The trigger and workflow check of OpenCodeReview for each reviewed
repository of Peppy-bot.

The workflow `OpenCodeReview` of each reviewed repository runs two actions
here, from peppy `dev`:

1. `open-code-review/author` (`author/action.yml`) runs `author`, which checks
   whether the event starts a review: the author of the pull request (for an
   event of the pull request) or of the comment (for a comment that starts
   with `/open-code-review`) has write access to the repository, and the event
   either reviews the pull request or reports its departure from a merge set.
2. `open-code-review/start` (`start/action.yml`) runs `dispatch`, which sends
   the event `repository_dispatch` DISPATCH_EVENT to SET_REVIEW_REPOSITORY
   (`peppy-superproject`), where the private workflow `OpenCodeReview set`
   runs the review and reports to the review service.

The action `open-code-review/check` (`check/action.yml`) runs `check-workflow`
in CI to verify that a repository's `.github/workflows/open-code-review.yml`
holds every required line and runs on the smallest runner for its visibility.

Standard library only: the run uses the python3 of its runner.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import time
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, replace
from enum import Enum
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "merge-set"))
import merge_set
from merge_set import (
    REPOSITORIES,
    WRITE_PERMISSIONS,
    ApiError,
    GitHubApi,
    MergeSetError,
    PullRequest,
    Repository,
    read_permission,
    resolve,
)

# The repository whose workflow `OpenCodeReview set` reviews each set, and the
# type of the event `repository_dispatch` that the job `start` sends to it.
SET_REVIEW_REPOSITORY = Repository(merge_set.REVIEW_REPOSITORY, "main", None)
DISPATCH_EVENT = "open-code-review"
# The command that starts a review in a comment on a pull request, and the
# reaction that `start` adds to that comment once the dispatch succeeds.
COMMENT_COMMAND = "/open-code-review"
COMMENT_REACTION = "eyes"
# The environment and secrets of the GitHub App `peppy-open-code-review`.
OCR_APP_ENVIRONMENT = "open-code-review"
OCR_APP_SECRETS = ("OPEN_CODE_REVIEW_CLIENT_ID", "OPEN_CODE_REVIEW_PRIVATE_KEY")

SET_REPOSITORIES_BY_FULL_NAME = {
    repository.full_name.casefold(): repository for repository in REPOSITORIES
}
REPOSITORY_NAME_PATTERN = re.compile(r"[A-Za-z0-9._-]+")


def required(environment: Mapping[str, str], name: str) -> str:
    value = environment.get(name, "")
    if not value:
        raise MergeSetError(
            f"{name} is not set; this script runs in a step of the review workflow"
        )
    return value


def error(text: str) -> int:
    print(f"::error::{resolve.escape_workflow_command(text)}")
    return 1


def warning(text: str) -> None:
    print(f"::warning::{resolve.escape_workflow_command(text)}", flush=True)


def step_problems(
    text: str, required_lines: Sequence[str], variables: Sequence[str]
) -> list[str]:
    """What the file of an action lacks of the lines that it must hold and of
    the variables of the step that runs its command; none when it holds all
    of them."""
    lines = [line.strip() for line in text.splitlines()]
    keys = {line.split(":", 1)[0] for line in lines if ":" in line}
    return [
        *(f"the line `{line}`" for line in required_lines if line not in lines),
        *(
            f"the variable `{name}` of the step of the command"
            for name in variables
            if name not in keys
        ),
    ]


def organisation_repository(full_name: str) -> Repository:
    """The repository of the run, inside the organization. A set repository
    comes from merge_set.REPOSITORIES; any other repository of the
    organization is a non-set repository whose integration branch is `main`."""
    known = SET_REPOSITORIES_BY_FULL_NAME.get(full_name.casefold())
    if known is not None:
        return known
    organisation, separator, name = full_name.partition("/")
    if (
        separator != "/"
        or organisation.casefold() != resolve.ORGANISATION.casefold()
        or not REPOSITORY_NAME_PATTERN.fullmatch(name)
        or name in (".", "..")
    ):
        raise MergeSetError(
            f"this script runs for repositories of {resolve.ORGANISATION} alone, "
            f"not of `{full_name}`"
        )
    return Repository(name, "main", None)


# The pull request ---------------------------------------------------------------


def pull_request_number(event_name: str, event: Mapping) -> int:
    """The number of the pull request that the event of the run is about."""
    if event_name == "pull_request_target":
        number = (event.get("pull_request") or {}).get("number")
    elif event_name == "issue_comment":
        issue = event.get("issue") or {}
        if not issue.get("pull_request"):
            raise MergeSetError("the comment of the event is not on a pull request")
        number = issue.get("number")
    else:
        raise MergeSetError(f"the event `{event_name}` starts no review")
    if not isinstance(number, int) or isinstance(number, bool) or number < 1:
        raise MergeSetError(f"the event `{event_name}` names no pull request")
    return number


def author_of(event_name: str, event: Mapping) -> str:
    """The user whose permission decides whether the event starts a review:
    the author of the pull request for each event of the pull request, a push
    of another user or of a bot too, and the author of the comment for a
    comment."""
    if event_name == "pull_request_target":
        user = (event.get("pull_request") or {}).get("user")
    elif event_name == "issue_comment":
        user = (event.get("comment") or {}).get("user")
    else:
        raise MergeSetError(f"the event `{event_name}` starts no review")
    login = user.get("login") if isinstance(user, Mapping) else None
    if not isinstance(login, str) or not login:
        raise MergeSetError(f"the event `{event_name}` names no author")
    return login


def comment_id_of(event_name: str, event: Mapping) -> int | None:
    """The id of the comment when the event is `issue_comment`, else None."""
    if event_name != "issue_comment":
        return None
    comment_id = (event.get("comment") or {}).get("id")
    if (
        not isinstance(comment_id, int)
        or isinstance(comment_id, bool)
        or comment_id < 1
    ):
        raise MergeSetError(f"the event `{event_name}` names no comment")
    return comment_id


# The actions by which a pull request leaves its set: a close (the condition
# of the job `author` takes one without a merge alone) and a change to a draft.
# A change of the base branch away from the integration branch leaves the set
# too (left_set_of). The pull request of such an action gets no review.
LEAVING_ACTIONS = frozenset({"closed", "converted_to_draft"})
# The actions of a pull request after which the set can keep its round: a
# push, and a departure.
KEEPING_ACTIONS = frozenset({"synchronize"}) | LEAVING_ACTIONS


def can_keep(event_name: str, event: Mapping) -> bool:
    """Whether the event can keep the round of the set: a push to the pull
    request, or its departure from the set."""
    return (
        event_name == "pull_request_target" and event.get("action") in KEEPING_ACTIONS
    )


def review_set_name(pull_request: PullRequest) -> str | None:
    """The set whose review reads the pull request: its branch, when it is a
    pull request of a repository of a set into the integration branch of that
    repository, from a branch of that repository that names a set
    (merge_set.set_name_of). None for each other pull request, which is a set
    of one."""
    repository = pull_request.repository
    if (
        repository not in REPOSITORIES
        or pull_request.base_branch != repository.integration_branch
    ):
        return None
    return merge_set.set_name_of(pull_request.head_branch, pull_request.from_fork)


def event_pull_request(
    repository: Repository, event_name: str, event: Mapping
) -> PullRequest:
    try:
        return merge_set.parse_pull_request(repository, event["pull_request"])
    except (KeyError, TypeError, ValueError) as exc:
        raise MergeSetError(
            f"the event `{event_name}` lacks the pull request: {exc}"
        ) from exc


def left_set_of(repository: Repository, event_name: str, event: Mapping) -> str | None:
    """The set that the pull request of the event leaves, whose rest gets a
    review: its set for a close or a change to a draft, and its set before
    the change for a change of its base branch that takes it out of that set.
    None for each other event."""
    if event_name != "pull_request_target":
        return None
    action = event.get("action")
    if action in LEAVING_ACTIONS:
        return review_set_name(event_pull_request(repository, event_name, event))
    if action != "edited":
        return None
    base = ((event.get("changes") or {}).get("base") or {}).get("ref") or {}
    old_base = base.get("from") if isinstance(base, Mapping) else None
    if not isinstance(old_base, str) or not old_base:
        return None
    pull_request = event_pull_request(repository, event_name, event)
    before = review_set_name(replace(pull_request, base_branch=old_base))
    return before if before != review_set_name(pull_request) else None


@dataclass(frozen=True)
class ReviewEvent:
    """The event of the run: the repository, the pull request, the user whose
    permission decides whether it starts a review, whether it can keep the
    round of the set, whether a user with write access asked for the review
    of the pull request with a comment, whether the pull request gets a review
    (it gets none when it leaves its set), and the set that it leaves."""

    repository: Repository
    number: int
    author: str
    keep: bool
    requested: bool = False
    reviews: bool = True
    # None when the pull request leaves no set.
    left_set: str | None = None
    # None when the event is not `issue_comment`.
    comment_id: int | None = None


def parse_review_event(environment: Mapping[str, str]) -> ReviewEvent:
    """The event of the run, from the variables that GitHub sets."""
    repository = organisation_repository(required(environment, "GITHUB_REPOSITORY"))
    event_name = required(environment, "GITHUB_EVENT_NAME")
    event = json.loads(Path(required(environment, "GITHUB_EVENT_PATH")).read_text())
    return ReviewEvent(
        repository,
        pull_request_number(event_name, event),
        author_of(event_name, event),
        can_keep(event_name, event),
        requested=event_name == "issue_comment",
        reviews=not (
            event_name == "pull_request_target"
            and event.get("action") in LEAVING_ACTIONS
        ),
        left_set=left_set_of(repository, event_name, event),
        comment_id=comment_id_of(event_name, event),
    )


def dispatch_payloads(event: ReviewEvent) -> list[dict]:
    """The `client_payload` of each event `repository_dispatch` that the job
    `start` sends for its event: one for the review of the set of the pull
    request when it gets a review, and one for the rest of the set that it
    leaves."""
    payloads = []
    if event.reviews:
        payloads.append(
            {
                "repository": event.repository.name,
                "number": event.number,
                "keep": event.keep,
                "requested": event.requested,
                "departed_set": None,
            }
        )
    if event.left_set is not None:
        payloads.append(
            {
                "repository": event.repository.name,
                "number": event.number,
                "keep": True,
                "requested": False,
                "departed_set": event.left_set,
            }
        )
    return payloads


# The workflow contract ----------------------------------------------------------


PARENT_SCRIPT = '"$GITHUB_ACTION_PATH/../open_code_review.py"'
AUTHOR_COMMAND = f"python3 {PARENT_SCRIPT} author"
DISPATCH_COMMAND = f"python3 {PARENT_SCRIPT} dispatch"
WORKFLOW_PATH = ".github/workflows/open-code-review.yml"
CHECK_VISIBILITY_LINE = "VISIBILITY: ${{ github.event.repository.visibility }}"
CHECK_COMMAND = (
    f"python3 {PARENT_SCRIPT} check-workflow"
    f' --visibility "$VISIBILITY" "$GITHUB_WORKSPACE/{WORKFLOW_PATH}"'
)
APP_TOKEN_LINES = (
    "client-id: ${{ inputs.client-id }}",
    "private-key: ${{ inputs.private-key }}",
    "owner: ${{ github.repository_owner }}",
)
AUTHOR_ACTION_LINES = (
    AUTHOR_COMMAND,
    "id: author",
    "REVIEW_TOKEN: ${{ github.token }}",
    "value: ${{ steps.author.outputs.review }}",
)
START_ACTION_LINES = (
    DISPATCH_COMMAND,
    *APP_TOKEN_LINES,
    "id: token",
    f"repositories: {SET_REVIEW_REPOSITORY.name}",
    "permission-contents: write",
    "id: reaction-token",
    "if: github.event_name == 'issue_comment'",
    "continue-on-error: true",
    "repositories: ${{ github.event.repository.name }}",
    "permission-pull-requests: write",
    "REVIEW_TOKEN: ${{ steps.token.outputs.token }}",
    "REACTION_TOKEN: ${{ steps.reaction-token.outputs.token }}",
)


@dataclass(frozen=True)
class WorkflowForm:
    """What a workflow that runs the actions of peppy holds, which
    workflow_problems checks: the lines of the workflow, its events and the
    permissions of its token as one block that it holds as it is, so that it
    has no other event, and its jobs, each with the action of peppy that it
    runs, the lines that it holds and the words that it does not hold."""

    lines: tuple[str, ...]
    events: str
    jobs: Mapping[str, tuple[str, tuple[str, ...]]]
    exclusions: Mapping[str, tuple[str, ...]]


class Visibility(Enum):
    """The visibility of a repository, as each event of its workflows gives
    it (`github.event.repository.visibility`)."""

    PUBLIC = "public"
    PRIVATE = "private"


def parse_visibility(text: str) -> Visibility:
    try:
        return Visibility(text)
    except ValueError:
        names = " or ".join(visibility.value for visibility in Visibility)
        raise argparse.ArgumentTypeError(
            f"`{text}` is not the visibility of a repository: {names}"
        ) from None


# The runner of the jobs `author` and `start`: the smallest runner. A
# GitHub-hosted runner costs nothing in a public repository, and in a private
# one each of its minutes counts against the minutes that the plan of the
# organization includes, so a job of a private repository runs on the smallest
# runner class of RunsOn, on spot in attempts 1 and 2 of its run.
SMALL_RUNNER_LINES = {
    Visibility.PUBLIC: "runs-on: ubuntu-slim",
    Visibility.PRIVATE: (
        "runs-on: runs-on=${{ github.run_id }}/runner=ci-small"
        "${{ fromJSON(github.run_attempt) >= 3 && '/spot=false' || '' }}"
    ),
}
AUTHOR_JOB_MINUTES = 5
START_JOB_MINUTES = 8
ENVIRONMENT_LINES = (
    "environment:",
    f"name: {OCR_APP_ENVIRONMENT}",
    "deployment: false",
)
APP_JOB_LINES = (
    *ENVIRONMENT_LINES,
    f"client-id: ${{{{ secrets.{OCR_APP_SECRETS[0]} }}}}",
    f"private-key: ${{{{ secrets.{OCR_APP_SECRETS[1]} }}}}",
)


def workflow_form(visibility: Visibility) -> WorkflowForm:
    """The form of the workflow `OpenCodeReview` of a reviewed repository of
    this visibility, which check-workflow checks: test_open_code_review.py for
    the workflow of peppy, and the action open-code-review/check in the CI of
    each other repository, whose workflow runs the actions of peppy at `dev`."""
    return WorkflowForm(
        lines=(
            "name: OpenCodeReview",
            (
                'run-name: "OpenCodeReview of #${{ github.event.pull_request.number '
                '|| github.event.issue.number }}"'
            ),
        ),
        events="""on:
  pull_request_target:
    types: [opened, synchronize, reopened, ready_for_review, edited, closed, converted_to_draft]
  issue_comment:
    types: [created]

permissions: {}
""",
        jobs={
            "author": (
                "open-code-review/author",
                (
                    "github.event_name == 'pull_request_target'",
                    "&& (github.event.action != 'edited' || github.event.changes.base)",
                    "&& github.event.pull_request.user.type != 'Bot'",
                    "github.event.action == 'converted_to_draft'",
                    "|| (github.event.action == 'closed' && !github.event.pull_request.merged)",
                    "|| (github.event.action != 'closed' && !github.event.pull_request.draft)",
                    "github.event_name == 'issue_comment'",
                    "&& github.event.issue.pull_request",
                    "&& github.event.issue.state == 'open'",
                    "&& github.event.comment.user.type != 'Bot'",
                    f"&& startsWith(github.event.comment.body, '{COMMENT_COMMAND}')",
                    SMALL_RUNNER_LINES[visibility],
                    f"timeout-minutes: {AUTHOR_JOB_MINUTES}",
                    "permissions:",
                    "contents: read",
                    "review: ${{ steps.author.outputs.review }}",
                    "- id: author",
                ),
            ),
            "start": (
                "open-code-review/start",
                (
                    "needs: author",
                    "if: needs.author.outputs.review == 'true'",
                    SMALL_RUNNER_LINES[visibility],
                    f"timeout-minutes: {START_JOB_MINUTES}",
                    *APP_JOB_LINES,
                    "permissions: {}",
                ),
            ),
        },
        exclusions={
            "author": ("CLAUDE_CODE_OAUTH_TOKEN", *OCR_APP_SECRETS, "environment:"),
            "start": ("CLAUDE_CODE_OAUTH_TOKEN",),
        },
    )


WRITE_PERMISSION = re.compile(
    r"""(?m)^[ \t]*(permissions:[ \t]*["']?write-all["']?|[a-z-]+:[ \t]*["']?write["']?)"""
    r"[ \t]*(?:#.*)?$"
)
WORKFLOW_JOB_NAME = re.compile(r"""(?m)^  ["']?([A-Za-z0-9_-]+)["']?:[ \t]*(?:#.*)?$""")


def workflow_job_text(text: str, job: str) -> str | None:
    """The lines of a job of a workflow, up to the next job; None when the
    workflow has no such job."""
    _, _, jobs = text.partition("\njobs:\n")
    found = re.search(rf"(?ms)^  {re.escape(job)}:\n(.*?)(?=^  \S+:\n|\Z)", jobs)
    return None if found is None else found[1]


def uses_action(job: str, action: str) -> bool:
    """Whether a job runs the action of peppy: at the commit of the workflow
    (`$/`) in peppy, or at `dev` in each other repository."""
    path = f".github/actions/{action}"
    lines = {line.strip().removeprefix("- ") for line in job.splitlines()}
    return f"uses: $/{path}" in lines or f"uses: Peppy-bot/peppy/{path}@dev" in lines


def workflow_problems(text: str, form: WorkflowForm) -> list[str]:
    """What a workflow that runs the actions lacks or holds against its form
    and WRITE_PERMISSION; none when it agrees with each of them."""
    lines = {line.strip() for line in text.splitlines()}
    problems = [
        f"it lacks the line `{line}`" for line in form.lines if line not in lines
    ]
    if form.events not in text:
        problems.append(
            "its events and its permissions are not these alone:\n" + form.events
        )
    _, _, jobs = text.partition("\njobs:\n")
    names = WORKFLOW_JOB_NAME.findall(jobs)
    problems.extend(
        f"it has the job `{name}`, which is not one of the jobs of the review"
        for name in names
        if name not in form.jobs
    )
    for name, (action, required_lines) in form.jobs.items():
        job = workflow_job_text(text, name)
        if job is None:
            problems.append(f"it lacks the job `{name}`")
            continue
        job_lines = {line.strip() for line in job.splitlines()}
        if not uses_action(job, action):
            problems.append(
                f"the job `{name}` does not run the action {action} of peppy"
            )
        problems.extend(
            f"the job `{name}` lacks the line `{line}`"
            for line in required_lines
            if line not in job_lines
        )
        problems.extend(
            f"the job `{name}` holds `{word}`"
            for word in form.exclusions.get(name, ())
            if word in job
        )
    problems.extend(
        f"it gives a token the permission `{found[1].strip()}`"
        for found in WRITE_PERMISSION.finditer(text)
    )
    return problems


def check_workflow(workflow: Path, form: WorkflowForm) -> int:
    problems = workflow_problems(workflow.read_text(), form)
    for problem in problems:
        error(f"{workflow}: {problem}")
    return 1 if problems else 0


# The jobs `author` and `start` ---------------------------------------------------


API_ATTEMPTS = 3
API_RETRY_SECONDS = 10


class RetryingApi:
    """The calls of a GitHubApi, each one made again when GitHub fails it (a
    5xx) or it gets no answer, up to API_ATTEMPTS calls. Each other refusal
    fails at once."""

    PAGE_SIZE = GitHubApi.PAGE_SIZE
    pages = GitHubApi.pages

    def __init__(self, api: GitHubApi, wait: Callable[[float], None]):
        self.api = api
        self.wait = wait

    def request(
        self,
        method: str,
        path: str,
        query: Mapping[str, object] | None = None,
        body: object = None,
    ) -> object:
        for attempt in range(1, API_ATTEMPTS + 1):
            try:
                return self.api.request(method, path, query, body)
            except ApiError as exc:
                transient = exc.status is None or exc.status >= 500
                if not transient or attempt == API_ATTEMPTS:
                    raise
                print(f"The call failed ({exc}): attempt {attempt + 1}.", flush=True)
                self.wait(API_RETRY_SECONDS * attempt)
        raise AssertionError("unreachable")


def retrying_api(token: str) -> RetryingApi:
    """The calls to GitHub with `token` of the jobs `author` and `start`."""
    return RetryingApi(GitHubApi(token), time.sleep)


def print_no_review(event: ReviewEvent) -> None:
    """Tell that the event sends no event of a review (dispatch_payloads)."""
    print(
        f"{event.repository.name}#{event.number} leaves no set, so the event "
        "starts no review.",
        flush=True,
    )


def author_command() -> int:
    """Write `review=true` to the output of the step when the author of the
    event (author_of) has write access to the repository and the event sends
    an event of a review (dispatch_payloads), else `review=false`: the job
    `start`, which holds the key of the App, runs only for `true`. A pull
    request that leaves no set and gets no review sends none, and its event
    reads no permission."""
    environment = os.environ
    try:
        event = parse_review_event(environment)
        if not dispatch_payloads(event):
            print_no_review(event)
            resolve.append_to_runner_file("GITHUB_OUTPUT", "review=false\n")
            return 0
        permission = read_permission(
            retrying_api(required(environment, "REVIEW_TOKEN")),
            event.repository,
            event.author,
        )
    except ApiError as failure:
        return error(f"A call to GitHub failed: {failure}")
    except MergeSetError as failure:
        return error(str(failure))
    review = permission in WRITE_PERMISSIONS
    verdict = "starts a review" if review else "starts no review"
    print(
        f"`{event.author}` has the permission `{permission}` on "
        f"{event.repository.full_name}: the event {verdict}.",
        flush=True,
    )
    resolve.append_to_runner_file(
        "GITHUB_OUTPUT", f"review={'true' if review else 'false'}\n"
    )
    return 0


def add_comment_reaction(
    event: ReviewEvent, environment: Mapping[str, str]
) -> None:
    """Add COMMENT_REACTION to the `/open-code-review` comment after the
    dispatch succeeds. A reaction failure warns rather than failing the job,
    because the review is already dispatched."""
    if event.comment_id is None:
        return
    token = environment.get("REACTION_TOKEN", "")
    if not token:
        warning(
            f"REACTION_TOKEN is not set; skipped adding the `{COMMENT_REACTION}` "
            f"reaction to comment {event.comment_id}."
        )
        return
    try:
        # One attempt: the reaction is best effort, and retries would share
        # the 2-minute timeout of the step with the dispatch before it.
        GitHubApi(token).request(
            "POST",
            f"/repos/{event.repository.full_name}/issues/comments/"
            f"{event.comment_id}/reactions",
            body={"content": COMMENT_REACTION},
        )
    except ApiError as failure:
        warning(
            f"Could not add the `{COMMENT_REACTION}` reaction to comment "
            f"{event.comment_id}: {failure}"
        )
        return
    print(
        f"Added the reaction `{COMMENT_REACTION}` to comment {event.comment_id} "
        f"on {event.repository.name}#{event.number}.",
        flush=True,
    )


def dispatch_command() -> int:
    """Send each event `repository_dispatch` DISPATCH_EVENT of the event of
    the run (dispatch_payloads) to SET_REVIEW_REPOSITORY, with the token of
    the App (REVIEW_TOKEN), and add an eyes reaction when a comment asked for
    the review. A pull request that leaves no set, and gets no review of its
    own, sends none: no other pull request read it."""
    environment = os.environ
    try:
        event = parse_review_event(environment)
        payloads = dispatch_payloads(event)
        if not payloads:
            print_no_review(event)
            return 0
        api = retrying_api(required(environment, "REVIEW_TOKEN"))
        for payload in payloads:
            api.request(
                "POST",
                f"/repos/{SET_REVIEW_REPOSITORY.full_name}/dispatches",
                body={"event_type": DISPATCH_EVENT, "client_payload": payload},
            )
            subject = (
                "its set"
                if payload["departed_set"] is None
                else f"the rest of the set `{payload['departed_set']}`"
            )
            print(
                f"Sent the event `{DISPATCH_EVENT}` of {event.repository.name}#"
                f"{event.number} for {subject} to "
                f"{SET_REVIEW_REPOSITORY.full_name}.",
                flush=True,
            )
    except ApiError as failure:
        return error(f"A call to GitHub failed: {failure}")
    except MergeSetError as failure:
        return error(str(failure))
    add_comment_reaction(event, environment)
    return 0


def parse_arguments(argv: Sequence[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="The OpenCodeReview trigger and workflow check for "
        "reviewed repositories."
    )
    commands = parser.add_subparsers(
        dest="command", metavar="subcommand", required=True
    )
    commands.add_parser(
        "author",
        help="Tell in the output `review` of the step whether the author of the "
        "event may start a review.",
    )
    commands.add_parser(
        "dispatch",
        help=f"Send the event of the review to {SET_REVIEW_REPOSITORY.full_name}.",
    )
    check = commands.add_parser(
        "check-workflow", help="Check the workflow `OpenCodeReview` of a repository."
    )
    check.add_argument(
        "--visibility",
        type=parse_visibility,
        required=True,
        help="The visibility of the repository: public or private.",
    )
    check.add_argument("workflow", type=Path)
    return parser.parse_args(argv)


def main(argv: Sequence[str]) -> int:
    arguments = parse_arguments(argv)
    match arguments.command:
        case "author":
            return author_command()
        case "dispatch":
            return dispatch_command()
        case "check-workflow":
            return check_workflow(
                arguments.workflow, workflow_form(arguments.visibility)
            )


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
