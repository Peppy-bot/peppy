#!/usr/bin/env python3
"""Choose the honez commit a run of the peppy CI builds with, and build with it.

peppy takes honez, its transport, from the branch `main` of the git repository
Peppy-bot/honez, and its two lockfiles (LOCKFILES) hold one commit of it: the
libraries are built from that commit, and so is the honezd that peppy bundles
(the build script of peppy-messaging-interface reads the commit from the
lockfiles). A release of peppy tags that commit in honez
(scripts/functions/release_honez.py), so `choose` refuses lockfiles whose
commit `main` of honez does not hold.

A change of honez and of its callers in peppy lands as two pull requests that
share one head branch name, the set name (.github/merge-set/merge_set.py). The
CI of the peppy pull request of such a set builds with honez's branch of the
set, so the two changes are tested together before either merges. Every other
run builds with the commit of the lockfiles. The branch is chosen here, in CI:
no manifest and no lockfile of peppy names it.

`choose` (the action honez-source/choose, in the first job of a run) decides
the honez of the run:

- the head of honez's branch of the set, when that branch is a change of the
  set: honez has an open pull request from it, or no merged pull request left
  it behind;
- the head that merged, when a pull request of honez from the branch merged
  while the peppy pull request was open, as the merge of a set merges honez
  first, unless the commit of the lockfiles already holds that head;
- the commit of the lockfiles in every other case: a push, a pull request
  from a fork or from an integration branch, a set that honez has no part in,
  and a branch of honez that an earlier set of the same name left behind.

It writes the choice to the outputs of its step, which every job of the run
reads, so that the whole run builds with one honez, and to the honez record
that the action uploads (resolve.py of the hub-ci-peppy action). The
merge-set bot reads the record to tell whether the run built with the head of
honez's branch of the set, and the hubs' CI reads it to tell the honez of the
dev build it installs.

`apply` (the action honez-source/apply, in each job that runs cargo) makes
the lockfiles of its checkout hold the commit of the run. For another commit
than the one they hold, it first proves that the lockfile is the one cargo
resolves, so that the build still fails on a lockfile that the pull request
left behind its manifests; then it writes the commit, lets cargo add what the
manifests of honez at that commit ask for, and commits the result in the
checkout of the job, which no step pushes. The checkout then has no
uncommitted change, as the build of the release archive asks
(scripts/functions/build_release.py), and the lockfile proof of the
cargo-suite action compares with that commit. A run that builds with the
commit of the lockfiles changes nothing.

The decisions are functions of their inputs, tested in test_honez_source.py.
Standard library only: it runs on the runner's python3.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path

# merge_set.py holds the one model of a set: its pull requests, the branch a
# merged pull request left behind, and the reads of GitHub. resolve.py, which
# it loads, holds the honez record.
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "merge-set"))
import merge_set
from merge_set import HONEZ, PEPPY, PullRequest, resolve
from resolve import HonezRecord, HonezSource


class HonezSourceError(Exception):
    """A reason this step cannot go on, worded for the job's log."""


# The lockfiles ---------------------------------------------------------------

# The lockfiles of peppy, relative to the root of a checkout: the one of the
# `peppy` workspace and the one of the sealed `peppy-shared` workspace. A
# build of the first reads both.
LOCKFILES = ("Cargo.lock", "peppy-shared/Cargo.lock")

# The line of a lockfile that gives the source of a package of the honez
# repository: `source = "git+<url>?<reference>#<commit>"`, where the reference
# is what the manifests name, a branch, a tag or a commit.
HONEZ_SOURCE_LINE = re.compile(
    r'^(?P<before>source = "git\+https://github\.com/'
    + re.escape(HONEZ.full_name)
    + r'(?:\.git)?(?:\?(?P<reference>[^#"]*))?#)'
    r'(?P<commit>[0-9a-f]{40})(?P<after>")$',
    re.MULTILINE,
)

# The reference of honez that the manifests of peppy name, as a lockfile
# writes it: the branch that holds each merged commit of honez.
HONEZ_REFERENCE = f"branch={HONEZ.integration_branch}"


def locked_honez_commit(path: str, text: str) -> str:
    """The commit of honez that the lockfile `text` holds: the one commit of
    its packages of the honez repository, each taken from the branch `main`."""
    sources = {
        (match["reference"], match["commit"])
        for match in HONEZ_SOURCE_LINE.finditer(text)
    }
    commits = sorted({commit for _, commit in sources})
    if len(commits) != 1:
        found = ", ".join(commits) or "none"
        raise HonezSourceError(
            f"{path} must hold one commit of {HONEZ.full_name}, and holds {found}"
        )
    others = sorted(
        {reference or "no reference" for reference, _ in sources} - {HONEZ_REFERENCE}
    )
    if others:
        raise HonezSourceError(
            f"{path} must take {HONEZ.full_name} from `{HONEZ_REFERENCE}`, as "
            f"the manifests of peppy name it, and takes it from {', '.join(others)}"
        )
    return commits[0]


def agreed_honez_commit(lockfiles: Mapping[str, str]) -> str:
    """The commit of honez that every lockfile of `lockfiles`, path to text,
    holds. peppy builds one honez, so they hold the same."""
    commits = {
        path: locked_honez_commit(path, text) for path, text in lockfiles.items()
    }
    if len(set(commits.values())) != 1:
        held = ", ".join(f"{path} holds {commit}" for path, commit in commits.items())
        raise HonezSourceError(
            f"the lockfiles must hold one commit of {HONEZ.full_name}: {held}"
        )
    return next(iter(commits.values()))


def with_honez_commit(text: str, commit: str) -> str:
    """The lockfile `text` with each package of the honez repository at
    `commit`."""
    return HONEZ_SOURCE_LINE.sub(
        lambda match: f"{match['before']}{commit}{match['after']}", text
    )


# The choice ------------------------------------------------------------------

# Whether a commit of honez holds another one: (commit, ancestor).
Holds = Callable[[str, str], bool]


@dataclass(frozen=True)
class HonezOfTheSet:
    """What GitHub says of honez for the set of a peppy pull request."""

    # The head of honez's branch of the set; None when honez has none.
    branch_head: str | None
    # The pull requests of honez from that branch, open, closed and merged.
    pull_requests: tuple[PullRequest, ...]


def parse_peppy_pull_request(event_name: str, payload: Mapping) -> PullRequest | None:
    """The peppy pull request of the event of the run; None for an event that
    is not of a pull request."""
    if event_name != "pull_request":
        return None
    try:
        return merge_set.parse_pull_request(PEPPY, payload["pull_request"])
    except (KeyError, TypeError, ValueError) as error:
        raise HonezSourceError(f"the pull_request event lacks {error}") from error


def set_name_of(pull_request: PullRequest | None) -> str | None:
    """The set of the run: the head branch of its pull request, unless the
    pull request comes from a fork or from an integration branch. A push has
    none."""
    if pull_request is None:
        return None
    return merge_set.set_name_of(pull_request.head_branch, pull_request.from_fork)


def choose_honez(
    pull_request: PullRequest,
    set_name: str,
    honez: HonezOfTheSet,
    locked: str,
    holds: Holds,
) -> HonezRecord:
    """The honez of the run of `pull_request`, the peppy pull request of the
    set `set_name`, whose lockfiles hold the commit `locked` of honez."""
    own = [
        candidate
        for candidate in honez.pull_requests
        if not candidate.from_fork and candidate.head_branch == set_name
    ]
    head = honez.branch_head
    if head is not None and (
        any(candidate.is_open for candidate in own)
        or not merge_set.is_left_behind(head, own)
    ):
        return HonezRecord(HonezSource(set_name, head), head)
    merged = merge_set.merged_while_the_set_was_open(
        [pull_request],
        [
            candidate
            for candidate in own
            if candidate.merged and candidate.base_branch == HONEZ.integration_branch
        ],
    )
    if merged and not holds(locked, merged[-1].head_commit):
        return HonezRecord(HonezSource(set_name, merged[-1].head_commit), head)
    return HonezRecord(locked_honez(locked), head)


def locked_honez(locked: str) -> HonezSource:
    return HonezSource(resolve.LOCKED_HONEZ_REF, locked)


def require_merged(locked: str, main_head: str | None, holds: Holds) -> None:
    """Refuse the commit `locked` of the lockfiles unless `main` of honez,
    at `main_head`, holds it: a release of peppy tags that commit in honez,
    and honez keeps no commit of a branch that does not merge."""
    if main_head is not None and holds(main_head, locked):
        return
    branch = HONEZ.integration_branch
    raise HonezSourceError(
        f"the lockfiles hold the commit {locked} of {HONEZ.full_name}, which "
        f"its branch `{branch}` does not hold. peppy builds with a merged "
        "commit of honez: the CI takes a change of honez that is not merged "
        "from honez's branch of the set, which no lockfile names. Run `cargo "
        "update -p honez` in each of the two workspaces to take the head of "
        f"`{branch}`."
    )


def rewritten_lockfiles(record: HonezRecord, locked: str) -> tuple[str, ...]:
    """The lockfiles that `apply` rewrites for the honez of the run: each one,
    when the run builds with another commit than the one they hold."""
    return LOCKFILES if record.source.commit != locked else ()


def summary_markdown(record: HonezRecord, locked: str, set_name: str | None) -> str:
    """The job summary: the honez of the run, and why."""
    source = record.source
    if source.ref != resolve.LOCKED_HONEZ_REF:
        why = (
            f"honez's branch `{source.ref}` of the set, in place of the commit "
            f"`{locked}` that the lockfiles hold"
        )
    elif set_name is None:
        why = "the commit that the lockfiles hold: this run has no set"
    elif record.set_branch_head is not None:
        why = (
            "the commit that the lockfiles hold: honez's branch "
            f"`{set_name}` is the branch of a pull request that merged before "
            "this pull request opened, so it is no change of the set"
        )
    else:
        why = (
            "the commit that the lockfiles hold: honez has no change of the "
            f"set `{set_name}` that they do not hold"
        )
    return (
        f"### The honez this run builds with\n\n**honez**: `{source.commit}`, {why}.\n"
    )


# The I/O of the choice -------------------------------------------------------


def read_lockfiles(root: Path) -> dict[str, str]:
    """Each lockfile of the checkout at `root`, path to text. A sparse
    checkout of the sealed tree holds its own alone."""
    found = {
        path: (root / path).read_text() for path in LOCKFILES if (root / path).is_file()
    }
    if not found:
        raise HonezSourceError(
            f"{root} holds no lockfile of peppy ({', '.join(LOCKFILES)})"
        )
    return found


def github_reads(token: str) -> merge_set.GitHubGateway:
    """The reads of GitHub of the merge-set bot, with the token of the job.
    The run reads honez, which is public, and writes nothing, so it names no
    bot."""
    return merge_set.GitHubGateway(
        merge_set.GitHubApi(token), bot_login="", git=merge_set.GitMerges(token)
    )


def read_honez_of_the_set(
    gateway: merge_set.GitHubGateway, set_name: str
) -> HonezOfTheSet:
    return HonezOfTheSet(
        branch_head=gateway.branch_head(HONEZ, set_name),
        pull_requests=tuple(gateway.pull_requests_from(HONEZ, set_name)),
    )


# The choice gates every job of the run, so a read of GitHub that fails for a
# cause that can pass (a server error, a rate limit, a failure of the network)
# is made again, READ_RETRY_SECONDS later, READ_ATTEMPTS times in all.
READ_ATTEMPTS = 3
READ_RETRY_SECONDS = 10
RATE_LIMITED = 429
SERVER_ERROR = 500


def can_pass(error: merge_set.ApiError) -> bool:
    """Whether a later call can get the answer that this one did not."""
    return (
        error.status is None
        or error.status == RATE_LIMITED
        or error.status >= SERVER_ERROR
    )


def honez_of_the_run(
    gateway: merge_set.GitHubGateway,
    pull_request: PullRequest | None,
    set_name: str | None,
    locked: str,
) -> HonezRecord:
    """The honez of a run whose lockfiles hold the commit `locked`, a merged
    one: the choice of a pull request of a set, and the commit of the
    lockfiles for every other run."""

    def holds(commit: str, ancestor: str) -> bool:
        return gateway.holds(HONEZ, commit, ancestor)

    require_merged(locked, gateway.branch_head(HONEZ, HONEZ.integration_branch), holds)
    if pull_request is None or set_name is None:
        return HonezRecord(locked_honez(locked), None)
    return choose_honez(
        pull_request,
        set_name,
        read_honez_of_the_set(gateway, set_name),
        locked,
        holds,
    )


def read_honez_record(
    gateway: merge_set.GitHubGateway,
    pull_request: PullRequest | None,
    set_name: str | None,
    locked: str,
    sleep: Callable[[float], None],
) -> HonezRecord:
    """The honez of the run, read from GitHub."""
    attempts_left = READ_ATTEMPTS
    while True:
        attempts_left -= 1
        try:
            return honez_of_the_run(gateway, pull_request, set_name, locked)
        except merge_set.ApiError as error:
            if attempts_left == 0 or not can_pass(error):
                raise
            print(
                f"A read of GitHub failed ({error}); reading again in "
                f"{READ_RETRY_SECONDS} s.",
                flush=True,
            )
            sleep(READ_RETRY_SECONDS)


def required_environment(name: str) -> str:
    value = os.environ.get(name, "")
    if not value:
        raise HonezSourceError(
            f"{name} is not set; this script runs in a GitHub Actions step"
        )
    return value


def read_event_payload(path: str) -> dict:
    try:
        return json.loads(Path(path).read_text())
    except (OSError, json.JSONDecodeError) as error:
        raise HonezSourceError(
            f"the event payload {path!r} is unreadable: {error}"
        ) from error


def write_honez_record(runner_temp: Path, record: HonezRecord) -> Path:
    """Write the honez record the action uploads, and return its path."""
    path = runner_temp / "peppy-ci-honez" / resolve.HONEZ_RECORD_FILE
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(resolve.compact_json(resolve.honez_record_document(record)) + "\n")
    return path


def run_choose(root: Path, sleep: Callable[[float], None]) -> None:
    locked = agreed_honez_commit(read_lockfiles(root))
    pull_request = parse_peppy_pull_request(
        required_environment("GITHUB_EVENT_NAME"),
        read_event_payload(required_environment("GITHUB_EVENT_PATH")),
    )
    set_name = set_name_of(pull_request)
    gateway = github_reads(required_environment("INPUT_GITHUB_TOKEN"))
    record = read_honez_record(gateway, pull_request, set_name, locked, sleep)
    path = write_honez_record(Path(required_environment("RUNNER_TEMP")), record)
    print(f"honez: {resolve.compact_json(resolve.honez_record_document(record))}")
    resolve.append_to_runner_file(
        "GITHUB_OUTPUT",
        f"commit={record.source.commit}\nref={record.source.ref}\n"
        f"lockfiles={' '.join(rewritten_lockfiles(record, locked))}\n"
        f"record={path}\n",
    )
    resolve.append_to_runner_file(
        "GITHUB_STEP_SUMMARY", summary_markdown(record, locked, set_name)
    )


# The build with the choice ---------------------------------------------------

# Runs a command in a directory, and stops on its failure.
Run = Callable[[Sequence[str], Path], None]


def parse_commit(text: str) -> str:
    if not resolve.is_commit(text):
        raise HonezSourceError(
            f"the `commit` input is `{text}`, not a 40-character lowercase hex "
            "commit: give the `commit` output of the honez-source/choose action"
        )
    return text


def cargo_metadata(locked: bool) -> list[str]:
    """The cargo command that resolves the workspace of its directory: with
    `locked`, it fails when the lockfile is not the one cargo resolves, and
    without, it writes to the lockfile what the manifests ask for on top."""
    command = ["cargo", "metadata", "--format-version", "1"]
    return [*command, "--locked"] if locked else command


def apply_to_lockfile(lockfile: Path, commit: str, run: Run) -> bool:
    """Make `lockfile` hold `commit` of honez; whether it held another one."""
    text = lockfile.read_text()
    if locked_honez_commit(str(lockfile), text) == commit:
        return False
    workspace = lockfile.parent
    try:
        run(cargo_metadata(locked=True), workspace)
    except HonezSourceError as error:
        raise HonezSourceError(
            f"{lockfile} is not the lockfile that cargo resolves from the "
            f"manifests of this checkout, before any change of its honez: {error}"
        ) from error
    lockfile.write_text(with_honez_commit(text, commit))
    run(cargo_metadata(locked=False), workspace)
    held = locked_honez_commit(str(lockfile), lockfile.read_text())
    if held != commit:
        raise HonezSourceError(
            f"cargo resolved {lockfile} to the commit {held} of honez, not to {commit}"
        )
    return True


# The author of the commit that holds the rewritten lockfiles in the checkout
# of a job: the bot user of GitHub Actions. The checkout of a runner names no
# author.
COMMIT_AUTHOR = (
    "-c",
    "user.name=github-actions[bot]",
    "-c",
    "user.email=41898282+github-actions[bot]@users.noreply.github.com",
)


def commit_lockfiles(paths: Sequence[str], commit: str) -> list[str]:
    """The git command that commits the lockfiles `paths`, and nothing else,
    in the checkout of the job."""
    return [
        "git",
        *COMMIT_AUTHOR,
        "commit",
        "--quiet",
        "--message",
        f"Build with honez at {commit}",
        "--",
        *paths,
    ]


def apply(root: Path, commit: str, run: Run) -> list[str]:
    """Make each lockfile of the checkout at `root` hold `commit` of honez,
    commit the ones it rewrote, and return them. The checkout then has no
    uncommitted change, and a committed lockfile is the one the build must
    consume as it is: `git diff` then tells whether cargo changed it."""
    rewritten = [
        path
        for path in read_lockfiles(root)
        if apply_to_lockfile(root / path, commit, run)
    ]
    if rewritten:
        run(commit_lockfiles(rewritten, commit), root)
    return rewritten


def run_command(command: Sequence[str], directory: Path) -> None:
    """Run `command` in `directory`. cargo and git write their progress and
    their errors to the log of the step."""
    result = subprocess.run(
        command, cwd=directory, stdout=subprocess.DEVNULL, check=False
    )
    if result.returncode != 0:
        raise HonezSourceError(
            f"`{' '.join(command)}` failed in {directory} (exit {result.returncode})"
        )


def run_apply(root: Path) -> None:
    commit = parse_commit(os.environ.get("INPUT_COMMIT", "").strip())
    rewritten = apply(root, commit, run_command)
    if not rewritten:
        print(f"The lockfiles hold the honez of this run, `{commit}`.")
        return
    print(f"This run builds with honez at `{commit}`: rewrote {', '.join(rewritten)}.")


# The command line ------------------------------------------------------------


def parse_arguments(argv: Sequence[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="The honez commit a run of the peppy CI builds with."
    )
    commands = parser.add_subparsers(
        dest="command", metavar="subcommand", required=True
    )
    for name, text in (
        ("choose", "Choose the honez of the run, and record it."),
        ("apply", "Make the lockfiles of a checkout hold the honez of the run."),
    ):
        command = commands.add_parser(name, help=text)
        command.add_argument(
            "--root",
            type=Path,
            default=Path(),
            help="The checkout of peppy, the current directory by default.",
        )
    return parser.parse_args(argv)


def main(argv: Sequence[str]) -> int:
    arguments = parse_arguments(argv)
    try:
        match arguments.command:
            case "choose":
                run_choose(arguments.root, time.sleep)
            case "apply":
                run_apply(arguments.root)
    except (HonezSourceError, merge_set.MergeSetError, resolve.ResolveError) as error:
        print(f"::error::{resolve.escape_workflow_command(str(error))}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
