#!/usr/bin/env python3
"""The open suggestions of the OpenCodeReview review of a pull request,
applied in one commit from a box of the summary comment.

The poster posts each finding that has a suggestion as an inline comment of
the App `peppy-open-code-review` that ends with a `suggestion` block. GitHub
applies such a block to the branch of the pull request one at a time, or in a
batch that the author makes by hand. This script applies all of them in one
commit:

- `offer` runs in the post job of a pull request in the workflow
  `OpenCodeReview set` of peppy-superproject, as the last step of the action
  open-code-review/post, after the poster and the status. It writes the box
  "Apply the N open suggestions of OpenCodeReview in one commit" at the end
  of the newest summary comment of the App, with the open
  suggestions that the commit leaves out and the reason (offer_block), and
  removes the box from each older summary comment. The posts of a pull
  request run one at a time, so no other post writes the summary comment
  while the step runs. A pull request with no suggestion to apply, or on
  whose branch the App makes no commit (refusal_of), gets no box.
- `apply` runs in the job `apply` of the workflow `OpenCodeReview` of the
  repository of the pull request (the action open-code-review/apply) when a
  user ticks the box: GitHub sends the edit of
  the comment as an `issue_comment` event. It acts on an edit that ticked the
  box (parse_tick) of a summary comment of the App that still holds the
  ticked box, from a user with write access to the repository. It reads the
  suggestions again at the head of that time, makes one commit of them on the
  head, moves the branch of the pull request to it with no force when the
  branch is still at that head, resolves the thread of each suggestion that
  it applied, and writes the result in place of the box (result_block). The
  push starts a new review of the new head and the CI of the pull request.
  When it applies nothing, it writes the reason, with the box unticked when a
  suggestion can still go into a commit.

The script writes its block at the end of the summary comment, after a marker
that holds the SHA-256 digest of the comment before the block
(split_summary). The text of the review can quote a marker, but not one that
holds the digest of the text before it, so the script reads and writes its
own block alone, and finds a tick in that block alone. When the poster of a
newer review rewrote the comment while `apply` ran, the comment before the
block is not the one that `apply` read, and `apply` leaves the comment as it
is.

An open suggestion (parse_thread) is the first comment of a review thread that
is not resolved, by the App, with a `suggestion` block. The plan
(plan_suggestions) applies each one whose lines at the head are the lines that
the review read: the lines of the comment in the file at its original commit.
GitHub moves a comment to the lines of a later commit when they did not change
in the diff, and it can move it to more or fewer lines than the review read.
The plan leaves out, with a reason, a suggestion that GitHub marks outdated,
one on the whole file, one on the lines of the base, one whose comment a user
edited, one whose lines changed since the review, one that changes nothing,
one on a workflow (the App has no permission to change one), one whose lines
overlap the lines of an earlier suggestion of its file, and one on a file that
is not UTF-8 text. The commit holds each suggestion as it is written: the CI
and the new review of the commit check it.

The jobs read the pull request and its files as data, through the API, and
run none of its code and no Claude run. The token of each step is one of the
App, for the repository of the pull request alone: the one of `offer` reads
the contents and writes the pull requests, and the one of `apply` writes
both.
The App makes no commit on a pull request from a fork, on one that is not
open, or on the integration branch of the repository. The commit goes through
the Git Data API, so GitHub signs it as the App, with a `Co-authored-by` line
for the user who ticked the box. The decisions are pure functions of their
inputs, tested in test_suggestions.py. Standard library only.
"""

from __future__ import annotations

import base64
import hashlib
import json
import os
import re
import sys
import urllib.parse
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path

import open_code_review
from open_code_review import (
    APPLY_MARKER,
    OCR_APP,
    Lines,
    fetch_pull_request,
    is_poster_summary,
    location,
    reviewed_repository,
)

# The import of open_code_review puts the directory of the merge-set bot on the
# path, so these imports come after it.
import claude_review
from merge_set import (
    WRITE_PERMISSIONS,
    ApiError,
    GitHubApi,
    MergeSetError,
    PullRequest,
    Repository,
    read_permission,
)

# The open suggestions -----------------------------------------------------------


# A fence that starts a line: three backticks or more, or three tildes or
# more, and the info string.
FENCE = re.compile(r"(?P<fence>`{3,}|~{3,})(?P<info>.*)")
SUGGESTION_INFO = "suggestion"


@dataclass(frozen=True)
class SuggestionBlocks:
    """The `suggestion` blocks of a comment, each as its lines, and whether a
    fenced block of the comment has no closing fence."""

    blocks: tuple[tuple[str, ...], ...]
    unclosed: bool


def suggestion_blocks(body: str) -> SuggestionBlocks:
    """The fenced blocks of a comment whose info string is `suggestion`. A
    fenced block of another language holds no suggestion, whatever it quotes,
    as GitHub reads it. A block of backticks has no backtick in its info
    string."""
    lines = [line.removesuffix("\r") for line in body.split("\n")]
    blocks: list[tuple[str, ...]] = []
    index = 0
    while index < len(lines):
        opener = FENCE.fullmatch(lines[index])
        if opener is None or (
            opener["fence"].startswith("`") and "`" in opener["info"]
        ):
            index += 1
            continue
        fence = opener["fence"]
        closer = re.compile(rf"{re.escape(fence[0])}{{{len(fence)},}}[ \t]*")
        end = next(
            (
                position
                for position in range(index + 1, len(lines))
                if closer.fullmatch(lines[position])
            ),
            None,
        )
        if end is None:
            return SuggestionBlocks(tuple(blocks), unclosed=True)
        if opener["info"].strip() == SUGGESTION_INFO:
            blocks.append(tuple(lines[index + 1 : end]))
        index = end + 1
    return SuggestionBlocks(tuple(blocks), unclosed=False)


@dataclass(frozen=True)
class Place:
    """Where a suggestion is: its file, its lines at the head (the lines that
    the review read, for a suggestion that GitHub marks outdated; None for a
    comment on the whole file), and its comment. The place of an
    OpenSuggestion always has lines."""

    path: str
    lines: Lines | None
    url: str

    def link(self) -> str:
        label = claude_review.without_mentions(location(self.path, self.lines))
        return f"[`{label}`]({self.url})"


@dataclass(frozen=True)
class OpenSuggestion:
    """A suggestion that a commit can apply when its lines at the head are the
    lines that the review read (plan_suggestions)."""

    place: Place
    # The node of its review thread, which the apply resolves, and the id of
    # its comment, which orders the suggestions of the same lines.
    thread: str
    comment: int
    # The commit and the lines that the review read.
    original_commit: str
    original_lines: Lines
    # The lines that take the place of `place.lines`, with no line end.
    replacement: tuple[str, ...]


@dataclass(frozen=True)
class LeftOut:
    """A suggestion that the commit leaves out, and the reason."""

    place: Place
    reason: str


OUTDATED_REASON = "GitHub marks it outdated: a later commit changed its lines."
FILE_COMMENT_REASON = "it is on the whole file, not on lines."
EDITED_REASON = "a user edited its comment after the review."
BASE_SIDE_REASON = "it is on the lines of the base branch, not of the head."
SEVERAL_BLOCKS_REASON = "its comment holds more than one suggestion block."
UNCLOSED_REASON = "a fenced block of its comment has no end."
NOT_ON_HEAD_REASON = "GitHub places it on a commit that is not the head."
LINES_CHANGED_REASON = "its lines at the head are not the lines that the review read."
NO_CHANGE_REASON = "the head already holds its lines."
WORKFLOW_REASON = "it changes a workflow, and the App has no permission to change one."
OVERLAP_REASON = "its lines overlap the lines of another suggestion of the file."
MISSING_LINES_REASON = "the file at the head has fewer lines."
MISSING_FILE_REASON = "the file is not in the head."
NOT_REGULAR_FILE_REASON = "the file is a symbolic link or a submodule."
NOT_TEXT_REASON = "the file is not UTF-8 text."
# GitHub refuses a change of a file under this directory to a token that has
# no permission `workflows`, which the App does not get.
WORKFLOWS_DIRECTORY = ".github/workflows/"


def text_field(item: Mapping, key: str, where: str) -> str:
    value = item.get(key)
    if not isinstance(value, str) or not value:
        raise MergeSetError(f"{where} has no `{key}`")
    return value


def line_field(item: Mapping, key: str, where: str) -> int | None:
    value = item.get(key)
    if value is None:
        return None
    if type(value) is not int or value < 1:
        raise MergeSetError(f"{where} has the line `{key}` {value!r}")
    return value


def span(item: Mapping, start_key: str, end_key: str, where: str) -> Lines | None:
    """The lines of a comment from the fields of its last line and of its
    first line, which GitHub leaves empty for a comment on one line."""
    end = line_field(item, end_key, where)
    if end is None:
        return None
    start = line_field(item, start_key, where) or end
    if start > end:
        raise MergeSetError(f"{where} starts after its end")
    return Lines(start, end)


def commit_of(item: Mapping, key: str, where: str) -> str:
    oid = (item.get(key) or {}).get("oid")
    if not isinstance(oid, str) or not open_code_review.COMMIT.fullmatch(oid):
        raise MergeSetError(f"{where} names no `{key}`")
    return oid


def edited_by_another_actor(comment: Mapping) -> bool:
    """Whether an actor other than the App edited the comment: the commit,
    signed as the App, would hold the text of that actor."""
    editor = comment.get("editor")
    if editor is None:
        return False
    return editor.get("__typename") != "Bot" or editor.get("login") != OCR_APP


def parse_thread(node: Mapping, head: str) -> OpenSuggestion | LeftOut | None:
    """The suggestion of a review thread, as THREADS_QUERY gives it; None for
    a thread that is resolved, that the App did not open, or whose first
    comment holds no suggestion. A comment that does not agree with the form
    of GitHub raises MergeSetError."""
    comments = (node.get("comments") or {}).get("nodes") or []
    if node.get("isResolved") is not False or not comments:
        return None
    comment = comments[0]
    author = comment.get("author") or {}
    if author.get("__typename") != "Bot" or author.get("login") != OCR_APP:
        return None
    blocks = suggestion_blocks(str(comment.get("body") or ""))
    if not blocks.blocks and not blocks.unclosed:
        return None
    where = "a review comment of the App"
    url = text_field(comment, "url", where)
    where = f"the review comment {url}"
    path = text_field(comment, "path", where)
    original_lines = span(comment, "originalStartLine", "originalLine", where)
    if original_lines is None:
        return LeftOut(Place(path, None, url), FILE_COMMENT_REASON)
    lines = span(comment, "startLine", "line", where)
    if node.get("isOutdated") is not False or lines is None:
        return LeftOut(Place(path, original_lines, url), OUTDATED_REASON)
    place = Place(path, lines, url)
    if edited_by_another_actor(comment):
        return LeftOut(place, EDITED_REASON)
    if node.get("diffSide") != "RIGHT" or node.get("startDiffSide") not in (
        None,
        "RIGHT",
    ):
        return LeftOut(place, BASE_SIDE_REASON)
    if blocks.unclosed:
        return LeftOut(place, UNCLOSED_REASON)
    if len(blocks.blocks) != 1:
        return LeftOut(place, SEVERAL_BLOCKS_REASON)
    if commit_of(comment, "commit", where) != head:
        return LeftOut(place, NOT_ON_HEAD_REASON)
    comment_id = comment.get("databaseId")
    if type(comment_id) is not int:
        raise MergeSetError(f"{where} has no `databaseId`")
    return OpenSuggestion(
        place=place,
        thread=text_field(node, "id", where),
        comment=comment_id,
        original_commit=commit_of(comment, "originalCommit", where),
        original_lines=original_lines,
        replacement=blocks.blocks[0],
    )


def parse_threads(
    nodes: Sequence[Mapping], head: str
) -> list[OpenSuggestion | LeftOut]:
    """The suggestions of the review threads. A thread whose comment does not
    agree with the form of GitHub is left out of the box with a line in the
    log, so that it stops no other suggestion."""
    found: list[OpenSuggestion | LeftOut] = []
    for node in nodes:
        try:
            item = parse_thread(node, head)
        except MergeSetError as failure:
            print(f"A review thread is left out: {failure}", flush=True)
            continue
        if item is not None:
            found.append(item)
    return found


# The plan of the commit ------------------------------------------------------


@dataclass(frozen=True)
class FileText:
    """A regular file of a commit, as text, and its mode (`100644` or
    `100755`)."""

    text: str
    mode: str

    @property
    def lines(self) -> list[str]:
        return file_lines(self.text)


@dataclass(frozen=True)
class Unreadable:
    """A file of a commit that a commit of the App cannot change, and why."""

    reason: str


# The file at a path of a commit.
FileReader = Callable[[str, str], FileText | Unreadable]


def file_lines(text: str) -> list[str]:
    """The lines of a file as git counts them, each with its end: the last
    line has none when the file does not end with one."""
    lines = text.split("\n")
    with_ends = [f"{line}\n" for line in lines[:-1]]
    if lines[-1]:
        with_ends.append(lines[-1])
    return with_ends


def line_texts(lines: Sequence[str], span_of: Lines) -> tuple[str, ...]:
    """The text of the lines of a span, with no line end; fewer lines when the
    file ends before the span."""
    return tuple(
        line.removesuffix("\n").removesuffix("\r")
        for line in lines[span_of.start - 1 : span_of.end]
    )


def line_end_before(lines: Sequence[str], end: int) -> str:
    """The line end of a file at a line: the end of that line, or of the
    nearest line before it that has one (the last line of a file can have
    none); LF for a file with no line end."""
    for line in reversed(lines[:end]):
        if line.endswith("\r\n"):
            return "\r\n"
        if line.endswith("\n"):
            return "\n"
    return "\n"


def replaced_lines(
    lines: Sequence[str], span_of: Lines, replacement: Sequence[str]
) -> list[str]:
    """The lines of a file with the lines of the span replaced. Each new line
    takes the line end of the file at the span (line_end_before), and the last
    one takes the end of the last line of the span: none at the end of a file
    with no final line end."""
    last = lines[span_of.end - 1]
    newline = line_end_before(lines, span_of.end)
    new = [f"{text}{newline}" for text in replacement]
    if new and not last.endswith("\n"):
        new[-1] = replacement[-1]
    return [*lines[: span_of.start - 1], *new, *lines[span_of.end :]]


def overlaps(first: Lines, second: Lines) -> bool:
    return first.start <= second.end and second.start <= first.end


@dataclass(frozen=True)
class FileChange:
    """A file of the commit: its path at the head, its mode and its text."""

    path: str
    mode: str
    text: str


@dataclass(frozen=True)
class Plan:
    """The suggestions that the commit applies, the ones that it leaves out,
    and the files that it changes."""

    applied: tuple[OpenSuggestion, ...]
    left_out: tuple[LeftOut, ...]
    changes: tuple[FileChange, ...]


EMPTY_PLAN = Plan((), (), ())


def reason_to_leave_out(
    suggestion: OpenSuggestion,
    earlier: Sequence[OpenSuggestion],
    head: str,
    read: FileReader,
) -> str | None:
    """Why the commit leaves out a suggestion, after the suggestions of its
    file that it applies before it; None when it applies it."""
    place = suggestion.place
    if place.path.startswith(WORKFLOWS_DIRECTORY):
        return WORKFLOW_REASON
    if any(overlaps(place.lines, other.place.lines) for other in earlier):
        return OVERLAP_REASON
    head_file = read(head, place.path)
    if isinstance(head_file, Unreadable):
        return head_file.reason
    head_lines = head_file.lines
    if place.lines.end > len(head_lines):
        return MISSING_LINES_REASON
    original = read(suggestion.original_commit, place.path)
    if isinstance(original, Unreadable):
        return LINES_CHANGED_REASON
    read_lines = line_texts(original.lines, suggestion.original_lines)
    if read_lines != line_texts(head_lines, place.lines):
        return LINES_CHANGED_REASON
    if read_lines == suggestion.replacement:
        return NO_CHANGE_REASON
    return None


def applied_text(file: FileText, suggestions: Sequence[OpenSuggestion]) -> str:
    """The text of a file with each suggestion of it applied: from the last
    lines to the first, so that each span keeps its numbers."""
    lines = file.lines
    for suggestion in sorted(
        suggestions, key=lambda item: item.place.lines.start, reverse=True
    ):
        lines = replaced_lines(lines, suggestion.place.lines, suggestion.replacement)
    return "".join(lines)


def plan_suggestions(
    found: Sequence[OpenSuggestion | LeftOut], head: str, read: FileReader
) -> Plan:
    """The plan of one commit on the head: the suggestions in the order of
    their files and of their lines, each one applied unless
    reason_to_leave_out gives a reason."""
    left_out = [item for item in found if isinstance(item, LeftOut)]
    kept: dict[str, list[OpenSuggestion]] = {}
    candidates = sorted(
        (item for item in found if isinstance(item, OpenSuggestion)),
        key=lambda item: (
            item.place.path,
            item.place.lines.start,
            item.place.lines.end,
            item.comment,
        ),
    )
    for suggestion in candidates:
        path = suggestion.place.path
        reason = reason_to_leave_out(suggestion, kept.get(path, ()), head, read)
        if reason is not None:
            left_out.append(LeftOut(suggestion.place, reason))
            continue
        kept.setdefault(path, []).append(suggestion)
    changes = []
    for path, suggestions in kept.items():
        head_file = read(head, path)
        if not isinstance(head_file, FileText):
            raise AssertionError(f"the plan applies a suggestion to {path}")
        changes.append(
            FileChange(path, head_file.mode, applied_text(head_file, suggestions))
        )
    return Plan(
        applied=tuple(item for suggestions in kept.values() for item in suggestions),
        left_out=tuple(left_out),
        changes=tuple(changes),
    )


# The box of the summary comment ---------------------------------------------------


# The block that the script writes at the end of a summary comment of the App:
# a blank line, the marker with the SHA-256 digest of the comment before the
# block, a blank line, and the lines of the block.
BLOCK_MARKER = re.compile(r"\n\n<!-- ocr-suggestions ([0-9a-f]{64}) -->\n\n")
BOX = f"- [ ] {APPLY_MARKER}"
TICKED_BOX = re.compile(rf"(?m)^[ \t]*[-*] \[[xX]\] {re.escape(APPLY_MARKER)}")
# The most suggestions that the block lists as left out, so that the comment
# stays below the 65536 characters of GitHub; the block counts the others.
LEFT_OUT_LIMIT = 20


def digest_of(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()


@dataclass(frozen=True)
class SummaryText:
    """A summary comment of the App: the text before the block of the script,
    and the block; None for a comment with no block."""

    base: str
    block: str | None


def split_summary(body: str) -> SummaryText:
    """The block of the script at the end of a comment: after the last marker
    that holds the digest of the text before it. GitHub gives the body of a
    comment that a user edited on the web with CRLF line ends, so the script
    reads it with LF."""
    text = body.replace("\r\n", "\n")
    for marker in reversed(list(BLOCK_MARKER.finditer(text))):
        base = text[: marker.start()]
        if marker[1] == digest_of(base):
            return SummaryText(base, text[marker.end() :])
    return SummaryText(text, None)


def is_ticked(body: str) -> bool:
    """Whether the block of the script in the comment holds a ticked box."""
    block = split_summary(body).block
    return block is not None and TICKED_BOX.search(block) is not None


def with_block(body: str, block: str | None) -> str:
    """The comment with `block` in place of its block, or with no block for
    None. The comment before the block stays as it is."""
    base = split_summary(body).base
    if block is None:
        return base
    return f"{base}\n\n<!-- ocr-suggestions {digest_of(base)} -->\n\n{block}"


def count_text(count: int, noun: str) -> str:
    return f"{count} {noun}" if count == 1 else f"{count} {noun}s"


def left_out_lines(left_out: Sequence[LeftOut]) -> list[str]:
    """The suggestions that the commit leaves out, up to LEFT_OUT_LIMIT, and
    the count of the others."""
    if not left_out:
        return []
    listed = [
        f"- {item.place.link()}: {item.reason}" for item in left_out[:LEFT_OUT_LIMIT]
    ]
    others = len(left_out) - LEFT_OUT_LIMIT
    if others > 0:
        listed.append(f"- and {count_text(others, 'other suggestion')}.")
    return ["", "Left out:", *listed]


def block_lines(lines: Sequence[str]) -> str:
    return "\n".join(["---", "", *lines]) + "\n"


def offer_block(plan: Plan, note: str | None = None) -> str | None:
    """The block of the box: the note of the last request first, then the
    box when the plan applies a suggestion, and the suggestions that it
    leaves out. None when there is no note and nothing to apply."""
    if not plan.applied and note is None:
        return None
    lines = [] if note is None else [f"> {note}", ""]
    if plan.applied:
        suggestions = count_text(len(plan.applied), "open suggestion")
        lines += [
            f"{BOX} **Apply the {suggestions} of OpenCodeReview in one commit.**",
            "",
            (
                "The commit holds each suggestion as it is written, so read them "
                "first. It starts a new review and the CI of the pull request."
            ),
        ]
    return block_lines([*lines, *left_out_lines(plan.left_out)])


def result_block(
    requester: Requester,
    commit_url: str,
    commit: str,
    plan: Plan,
    unresolved: Sequence[OpenSuggestion],
) -> str:
    """The block after the commit: who asked for it, the commit, and each
    suggestion that it applied and left out."""
    suggestions = count_text(len(plan.applied), "suggestion")
    lines = [
        (
            f"`{requester.login}` applied {suggestions} of OpenCodeReview in "
            f"[{commit[:12]}]({commit_url}). The commit starts a new review and "
            "the CI of the pull request."
        ),
        "",
        "Applied:",
        *(f"- {item.place.link()}" for item in plan.applied),
    ]
    if unresolved:
        lines += [
            "",
            "GitHub did not resolve the thread of:",
            *(f"- {item.place.link()}" for item in unresolved),
        ]
    return block_lines([*lines, *left_out_lines(plan.left_out)])


# The notes of a request that applies nothing, and of a pull request on whose
# branch the App makes no commit.
FORK_NOTE = (
    "The pull request comes from a fork, and the App cannot push to a fork: it "
    "applied nothing."
)
CLOSED_NOTE = "The pull request is not open: the App applied nothing."
NOTHING_NOTE = "No open suggestion can go into a commit: the App applied nothing."


def integration_branch_note(branch: str) -> str:
    return (
        f"The branch of the pull request is `{branch}`, the integration branch of "
        "the repository, which only a merge changes: the App applied nothing."
    )


def refusal_of(repository: Repository, pull: PullRequest) -> str | None:
    """Why the App makes no commit on the branch of the pull request; None
    when it can make one. It cannot push to a fork, and a merge alone changes
    the integration branch."""
    if pull.from_fork:
        return FORK_NOTE
    if not pull.is_open:
        return CLOSED_NOTE
    if pull.head_branch == repository.integration_branch:
        return integration_branch_note(pull.head_branch)
    return None


def permission_note(login: str) -> str:
    return (
        f"`{login}` has no write access to the repository, so the App applied "
        "nothing for this tick."
    )


def moved_note(branch: str) -> str:
    return (
        f"A push came to `{branch}` while the App made the commit, so it applied "
        "nothing. Read the suggestions again, then tick the box again."
    )


def failed_note(failure: ApiError) -> str:
    return (
        f"The commit failed, so the App applied nothing: {failure}. The log of "
        "the run gives the detail."
    )


# GitHub ---------------------------------------------------------------------------


THREADS_QUERY = """
query($owner: String!, $name: String!, $number: Int!, $cursor: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviewThreads(first: 100, after: $cursor) {
        pageInfo { hasNextPage endCursor }
        nodes {
          id
          isResolved
          isOutdated
          diffSide
          startDiffSide
          comments(first: 1) {
            nodes {
              databaseId
              url
              body
              path
              line
              startLine
              originalLine
              originalStartLine
              author { __typename login }
              editor { __typename login }
              commit { oid }
              originalCommit { oid }
            }
          }
        }
      }
    }
  }
}
"""
TREE_QUERY = """
query($owner: String!, $name: String!, $expression: String!) {
  repository(owner: $owner, name: $name) {
    object(expression: $expression) {
      ... on Tree { entries { name mode oid } }
    }
  }
}
"""
RESOLVE_MUTATION = """
mutation($thread: ID!) {
  resolveReviewThread(input: {threadId: $thread}) { thread { id } }
}
"""
# The modes of a regular file in a tree, as GraphQL gives them.
REGULAR_FILE_MODES = {0o100644: "100644", 0o100755: "100755"}


def owner_and_name(repository: Repository) -> dict[str, str]:
    owner, _, name = repository.full_name.partition("/")
    return {"owner": owner, "name": name}


def fetch_threads(api: GitHubApi, repository: Repository, number: int) -> list:
    """Each review thread of the pull request, as THREADS_QUERY gives it."""
    nodes: list = []
    cursor = None
    while True:
        data = api.graphql(
            THREADS_QUERY,
            {**owner_and_name(repository), "number": number, "cursor": cursor},
        )
        pull = (data.get("repository") or {}).get("pullRequest")
        if pull is None:
            raise MergeSetError(f"GitHub gives no pull request #{number}")
        threads = pull["reviewThreads"]
        nodes.extend(threads["nodes"])
        if not threads["pageInfo"]["hasNextPage"]:
            return nodes
        cursor = threads["pageInfo"]["endCursor"]


class GitHubFiles:
    """The files of the commits of a repository, read through the API once
    each: the mode from the tree of their directory, the text from the
    blob."""

    def __init__(self, api: GitHubApi, repository: Repository):
        self.api = api
        self.repository = repository
        self.files: dict[tuple[str, str], FileText | Unreadable] = {}

    def __call__(self, commit: str, path: str) -> FileText | Unreadable:
        key = (commit, path)
        if key not in self.files:
            self.files[key] = self.read(commit, path)
        return self.files[key]

    def read(self, commit: str, path: str) -> FileText | Unreadable:
        directory, _, name = path.rpartition("/")
        data = self.api.graphql(
            TREE_QUERY,
            {**owner_and_name(self.repository), "expression": f"{commit}:{directory}"},
        )
        tree = (data.get("repository") or {}).get("object") or {}
        entry = next(
            (item for item in tree.get("entries") or [] if item.get("name") == name),
            None,
        )
        if entry is None:
            return Unreadable(MISSING_FILE_REASON)
        mode = REGULAR_FILE_MODES.get(entry.get("mode"))
        if mode is None:
            return Unreadable(NOT_REGULAR_FILE_REASON)
        blob = self.api.request(
            "GET", f"/repos/{self.repository.full_name}/git/blobs/{entry['oid']}"
        )
        try:
            text = base64.b64decode(blob["content"]).decode("utf-8")
        except UnicodeDecodeError:
            return Unreadable(NOT_TEXT_REASON)
        return FileText(text, mode)


def plan_for(api: GitHubApi, repository: Repository, pull: PullRequest) -> Plan:
    """The plan of a commit of the open suggestions at the head of the pull
    request; none for a pull request on whose branch the App makes no commit
    (refusal_of)."""
    if refusal_of(repository, pull) is not None:
        return EMPTY_PLAN
    found = parse_threads(fetch_threads(api, repository, pull.number), pull.head_commit)
    return plan_suggestions(found, pull.head_commit, GitHubFiles(api, repository))


@dataclass(frozen=True)
class Requester:
    """The user who ticked the box."""

    login: str
    id: int

    @property
    def co_author(self) -> str:
        return (
            f"Co-authored-by: {self.login} "
            f"<{self.id}+{self.login}@users.noreply.github.com>"
        )


def commit_message(pull: PullRequest, plan: Plan, requester: Requester) -> str:
    places = "\n".join(
        f"- {location(item.place.path, item.place.lines)}" for item in plan.applied
    )
    return (
        "Apply the suggestions of the OpenCodeReview review\n\n"
        f"The App {OCR_APP} applies "
        f"{count_text(len(plan.applied), 'suggestion')} of the review of "
        f"#{pull.number}, for {requester.login}:\n\n"
        f"{places}\n\n"
        f"{requester.co_author}\n"
    )


def make_commit(
    api: GitHubApi,
    repository: Repository,
    pull: PullRequest,
    plan: Plan,
    requester: Requester,
) -> str:
    """The commit of the plan on the head, through the Git Data API: GitHub
    signs it as the App."""
    full_name = repository.full_name
    head = api.request("GET", f"/repos/{full_name}/git/commits/{pull.head_commit}")
    entries = []
    for change in plan.changes:
        blob = api.request(
            "POST",
            f"/repos/{full_name}/git/blobs",
            body={"content": change.text, "encoding": "utf-8"},
        )
        entries.append(
            {
                "path": change.path,
                "mode": change.mode,
                "type": "blob",
                "sha": blob["sha"],
            }
        )
    tree = api.request(
        "POST",
        f"/repos/{full_name}/git/trees",
        body={"base_tree": head["tree"]["sha"], "tree": entries},
    )
    commit = api.request(
        "POST",
        f"/repos/{full_name}/git/commits",
        body={
            "message": commit_message(pull, plan, requester),
            "tree": tree["sha"],
            "parents": [pull.head_commit],
        },
    )
    return commit["sha"]


class BranchMoved(MergeSetError):
    """The branch of the pull request is not at the head that the commit is
    on."""


def is_not_fast_forward(failure: ApiError) -> bool:
    """Whether GitHub refused the move of a branch because a push came to it
    after the head that the commit is on (`Update is not a fast forward`)."""
    return failure.status == 422 and "fast forward" in failure.message.casefold()


def move_branch(
    api: GitHubApi, repository: Repository, branch: str, head: str, commit: str
) -> None:
    """Move the branch from the head to the commit. The move has no force, so
    GitHub refuses it when a push came to the branch after the head. A force
    push that took the branch back to a commit before the head is a fast
    forward to the commit, so the script reads the branch first and moves it
    only when it is still at the head."""
    path = (
        f"/repos/{repository.full_name}/git/refs/heads/"
        f"{urllib.parse.quote(branch, safe='/')}"
    )
    found = api.request("GET", path.replace("/git/refs/", "/git/ref/", 1))
    if found["object"]["sha"] != head:
        raise BranchMoved(f"`{branch}` is at {found['object']['sha']}, not at {head}")
    api.request("PATCH", path, body={"sha": commit, "force": False})


def resolve_threads(
    api: GitHubApi, suggestions: Sequence[OpenSuggestion]
) -> list[OpenSuggestion]:
    """Resolve the thread of each suggestion; the ones that GitHub did not
    resolve."""
    unresolved = []
    for suggestion in suggestions:
        try:
            api.graphql(RESOLVE_MUTATION, {"thread": suggestion.thread})
        except ApiError as failure:
            print(
                f"The thread of {suggestion.place.url} is not resolved: {failure}",
                flush=True,
            )
            unresolved.append(suggestion)
    return unresolved


def comment_path(repository: Repository, comment: int) -> str:
    return f"/repos/{repository.full_name}/issues/comments/{comment}"


# The commands -------------------------------------------------------------------


def read_event(environment: Mapping[str, str]) -> tuple[str, Mapping]:
    required = claude_review.required
    event_name = required(environment, "GITHUB_EVENT_NAME")
    event = json.loads(Path(required(environment, "GITHUB_EVENT_PATH")).read_text())
    if not isinstance(event, Mapping):
        raise MergeSetError("the event of the run is not a JSON object")
    return event_name, event


def offer_suggestions(api: GitHubApi, repository: Repository, number: int) -> Plan:
    """Write the box of the plan of the pull request at the end of the newest
    summary comment of the App, and remove it from the older ones."""
    pull = fetch_pull_request(api, repository, number).pull_request
    plan = plan_for(api, repository, pull)
    block = offer_block(plan)
    summaries = [
        item
        for item in api.pages(f"/repos/{repository.full_name}/issues/{number}/comments")
        if is_poster_summary(item)
    ]
    for item in summaries:
        body = item["body"]
        wanted = with_block(body, block if item is summaries[-1] else None)
        if wanted != body:
            api.request(
                "PATCH", comment_path(repository, item["id"]), body={"body": wanted}
            )
    return plan


def offer_command() -> int:
    """Write the box of the open suggestions of the pull request of the post
    job (offer_suggestions), which the matrix of the job gives
    (REVIEW_REPOSITORY, REVIEW_NUMBER), with the token of the App
    (REVIEW_TOKEN)."""
    environment = os.environ
    try:
        ref = open_code_review.post_ref(environment)
        api = GitHubApi(claude_review.required(environment, "REVIEW_TOKEN"))
        plan = offer_suggestions(api, ref.repository, ref.number)
    except ApiError as failure:
        return claude_review.error(f"A call to GitHub failed: {failure}")
    except MergeSetError as failure:
        return claude_review.error(str(failure))
    print(
        f"The box offers {count_text(len(plan.applied), 'suggestion')} and leaves "
        f"out {len(plan.left_out)}.",
        flush=True,
    )
    return 0


@dataclass(frozen=True)
class Tick:
    """An edit of a comment on a pull request: the comment, the user who made
    the edit, and whether the edit ticked the box."""

    repository: Repository
    number: int
    comment: int
    requester: Requester
    ticked: bool


def parse_tick(environment: Mapping[str, str]) -> Tick:
    """The edit of the event of the run. An edit ticked the box when the box
    is ticked after the edit and was not before it; an event with no text
    from before the edit did not change the text."""
    repository = reviewed_repository(
        claude_review.required(environment, "GITHUB_REPOSITORY")
    )
    event_name, event = read_event(environment)
    if event_name != "issue_comment" or event.get("action") != "edited":
        raise MergeSetError(
            f"the event `{event_name}` `{event.get('action')}` is not the edit of "
            "a comment"
        )
    number = open_code_review.pull_request_number(event_name, event)
    comment = event.get("comment") or {}
    sender = event.get("sender") or {}
    comment_id = comment.get("id")
    body = comment.get("body")
    sender_id = sender.get("id")
    if type(comment_id) is not int or not isinstance(body, str):
        raise MergeSetError("the event names no comment")
    if type(sender_id) is not int:
        raise MergeSetError("the event names no user")
    before = ((event.get("changes") or {}).get("body") or {}).get("from", body)
    return Tick(
        repository=repository,
        number=number,
        comment=comment_id,
        requester=Requester(
            text_field(sender, "login", "the user of the event"), sender_id
        ),
        ticked=is_ticked(body) and not is_ticked(str(before)),
    )


def apply_suggestions(api: GitHubApi, tick: Tick) -> int:
    """Act on a tick of the box (the docstring of the module tells how), and
    write the result in place of the box."""
    repository = tick.repository
    path = comment_path(repository, tick.comment)
    comment = api.request("GET", path)
    if not is_poster_summary(comment) or not is_ticked(comment["body"]):
        print(
            "The comment holds no ticked box of the script now: a run acted on "
            "the tick, or a newer review wrote the comment.",
            flush=True,
        )
        return 0
    read_base = split_summary(comment["body"]).base

    def write(block: str) -> None:
        """Write the block in the comment, unless a newer review rewrote the
        comment after the job read it."""
        body = api.request("GET", path)["body"]
        if split_summary(body).base != read_base:
            print(
                "A newer review wrote the summary comment: the job leaves it as it is.",
                flush=True,
            )
            return
        api.request("PATCH", path, body={"body": with_block(body, block)})

    def refuse(plan: Plan, note: str) -> int:
        write(offer_block(plan, note))
        print(note, flush=True)
        return 0

    pull = fetch_pull_request(api, repository, tick.number).pull_request
    permission = read_permission(api, repository, tick.requester.login)
    if permission not in WRITE_PERMISSIONS:
        return refuse(
            plan_for(api, repository, pull), permission_note(tick.requester.login)
        )
    refusal = refusal_of(repository, pull)
    if refusal is not None:
        return refuse(EMPTY_PLAN, refusal)
    plan = plan_for(api, repository, pull)
    if not plan.applied:
        return refuse(plan, NOTHING_NOTE)
    try:
        commit = make_commit(api, repository, pull, plan, tick.requester)
        move_branch(api, repository, pull.head_branch, pull.head_commit, commit)
    except BranchMoved as moved:
        print(moved, flush=True)
        return refuse(plan, moved_note(pull.head_branch))
    except ApiError as failure:
        if is_not_fast_forward(failure):
            print(failure, flush=True)
            return refuse(plan, moved_note(pull.head_branch))
        write(offer_block(plan, failed_note(failure)))
        raise
    unresolved = resolve_threads(api, plan.applied)
    commit_url = f"{pull.url}/commits/{commit}"
    write(result_block(tick.requester, commit_url, commit, plan, unresolved))
    print(
        f"{commit} applies {count_text(len(plan.applied), 'suggestion')} on "
        f"{pull.head_branch}.",
        flush=True,
    )
    return 1 if unresolved else 0


def apply_command() -> int:
    """Apply the open suggestions for an edit that ticked the box
    (apply_suggestions), with the token of the App (REVIEW_TOKEN)."""
    environment = os.environ
    try:
        tick = parse_tick(environment)
        if not tick.ticked:
            print("The edit ticked no box, so the App applies nothing.", flush=True)
            return 0
        return apply_suggestions(
            GitHubApi(claude_review.required(environment, "REVIEW_TOKEN")), tick
        )
    except ApiError as failure:
        return claude_review.error(f"A call to GitHub failed: {failure}")
    except MergeSetError as failure:
        return claude_review.error(str(failure))


def main(argv: Sequence[str]) -> int:
    commands = {"offer": offer_command, "apply": apply_command}
    if len(argv) != 1 or argv[0] not in commands:
        return claude_review.error(
            f"usage: suggestions.py {{{','.join(commands)}}}: offer writes the box "
            "of the open suggestions, apply applies them for a tick of the box"
        )
    return commands[argv[0]]()


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
