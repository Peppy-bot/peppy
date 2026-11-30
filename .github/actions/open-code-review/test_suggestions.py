"""Tests for the box of the summary comment that applies the open suggestions
of the OpenCodeReview review in one commit.

The decisions run on fixed input data. The commands run against FakeGitHub,
which holds a pull request, its comments, its review threads and the files of
its commits, and records each call: no test touches the network.
"""

import base64
import hashlib
import io
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import open_code_review
import suggestions
from open_code_review import Lines
from suggestions import (
    FileText,
    LeftOut,
    OpenSuggestion,
    Place,
    Plan,
    Requester,
    Unreadable,
)

# The import of open_code_review puts the directory of the merge-set bot on the
# path, so these imports come after it.
import claude_review
from merge_set import PEPPY, ApiError, MergeSetError

HEAD = "a" * 40
ORIGINAL = "b" * 40
NEW_COMMIT = "c" * 40
REPOSITORY = "/repos/Peppy-bot/peppy"
PULL_URL = "https://github.com/Peppy-bot/peppy/pull/42"
APP_LOGIN = "peppy-open-code-review[bot]"
REQUESTER = Requester("alice", 7)
TEXT = "one\ntwo\nthree\nfour\n"
HERE = Path(__file__).resolve().parent
APPLY_ACTION = HERE / "apply" / "action.yml"
WORKFLOW = HERE.parents[1] / "workflows" / "open-code-review.yml"


def suggestion_body(*lines: str, fence: str = "```") -> str:
    """A review comment as the poster writes it."""
    code = "\n".join(lines)
    return (
        "<!-- ocr-46269026120-1-f5195f45ba10aca0 -->\n"
        "![bug · medium](https://img.shields.io/badge/bug-medium-orange)\n"
        "The lines lose a message.\n\n**Suggestion:**\n"
        f"{fence}suggestion\n{code}\n{fence}"
    )


def thread_node(
    *,
    path="src/lib.rs",
    lines=(2, 3),
    original_lines=None,
    commit=HEAD,
    original_commit=None,
    body=None,
    resolved=False,
    outdated=False,
    side="RIGHT",
    start_side="RIGHT",
    author=("Bot", "peppy-open-code-review"),
    comment=1,
    thread="T1",
):
    """A review thread as THREADS_QUERY gives it."""
    start, end = lines if lines is not None else (None, None)
    original_start, original_end = original_lines or lines or (2, 3)
    return {
        "id": thread,
        "isResolved": resolved,
        "isOutdated": outdated,
        "diffSide": side,
        "startDiffSide": start_side,
        "comments": {
            "nodes": [
                {
                    "databaseId": comment,
                    "url": f"{PULL_URL}#discussion_r{comment}",
                    "body": suggestion_body("TWO", "THREE") if body is None else body,
                    "path": path,
                    "line": end,
                    "startLine": None if start == end else start,
                    "originalLine": original_end,
                    "originalStartLine": (
                        None if original_start == original_end else original_start
                    ),
                    "author": {"__typename": author[0], "login": author[1]},
                    "commit": {"oid": commit},
                    "originalCommit": {"oid": original_commit or commit},
                }
            ]
        },
    }


def open_suggestion(
    path="src/lib.rs",
    lines=(2, 3),
    replacement=("TWO", "THREE"),
    original_lines=None,
    original_commit=HEAD,
    comment=1,
):
    return OpenSuggestion(
        place=Place(path, Lines(*lines), f"{PULL_URL}#discussion_r{comment}"),
        thread=f"T{comment}",
        comment=comment,
        original_commit=original_commit,
        original_lines=Lines(*(original_lines or lines)),
        replacement=tuple(replacement),
    )


def reader(files):
    """A FileReader over {(commit, path): FileText or Unreadable}."""
    return lambda commit, path: files.get(
        (commit, path), Unreadable(suggestions.MISSING_FILE_REASON)
    )


# The suggestion blocks of a comment -----------------------------------------------


class SuggestionBlocks(unittest.TestCase):
    def blocks(self, body):
        return suggestions.suggestion_blocks(body)

    def test_the_block_of_the_poster_is_read(self):
        self.assertEqual(
            self.blocks(suggestion_body("a", "  b")),
            suggestions.SuggestionBlocks((("a", "  b"),), unclosed=False),
        )

    def test_a_comment_with_no_suggestion_has_no_block(self):
        body = "Text.\n\n```rust\nlet a = 1;\n```\n"
        self.assertEqual(self.blocks(body).blocks, ())
        self.assertFalse(self.blocks(body).unclosed)

    def test_a_longer_fence_holds_a_shorter_one(self):
        """The poster takes a fence longer than each run of backticks of the
        code."""
        body = suggestion_body("/// ```", "/// let a = 1;", "/// ```", fence="````")
        self.assertEqual(
            self.blocks(body).blocks, (("/// ```", "/// let a = 1;", "/// ```"),)
        )

    def test_a_fence_of_tildes_is_read(self):
        self.assertEqual(self.blocks("~~~suggestion\nx\n~~~\n").blocks, (("x",),))

    def test_a_suggestion_quoted_in_another_block_is_no_suggestion(self):
        body = "````markdown\n```suggestion\nx\n```\n````\n"
        self.assertEqual(self.blocks(body), suggestions.SuggestionBlocks((), False))

    def test_a_backtick_in_the_info_string_makes_no_fence(self):
        body = "```suggestion`\nx\n```suggestion\ny\n```\n"
        self.assertEqual(self.blocks(body).blocks, (("y",),))

    def test_a_block_with_no_end_is_reported(self):
        body = "```suggestion\nx\n"
        self.assertEqual(self.blocks(body), suggestions.SuggestionBlocks((), True))

    def test_each_block_is_read(self):
        body = "```suggestion\nx\n```\n\n```suggestion\ny\n```\n"
        self.assertEqual(self.blocks(body).blocks, (("x",), ("y",)))

    def test_the_line_ends_of_windows_are_no_part_of_the_lines(self):
        body = "```suggestion\r\nx\r\ny\r\n```\r\n"
        self.assertEqual(self.blocks(body).blocks, (("x", "y"),))

    def test_an_empty_block_removes_the_lines(self):
        self.assertEqual(self.blocks("```suggestion\n```\n").blocks, ((),))


# The review threads ---------------------------------------------------------------


class Threads(unittest.TestCase):
    def test_an_open_suggestion_of_the_app_is_read(self):
        found = suggestions.parse_thread(
            thread_node(original_commit=ORIGINAL, original_lines=(5, 6)), HEAD
        )
        self.assertEqual(
            found,
            OpenSuggestion(
                place=Place("src/lib.rs", Lines(2, 3), f"{PULL_URL}#discussion_r1"),
                thread="T1",
                comment=1,
                original_commit=ORIGINAL,
                original_lines=Lines(5, 6),
                replacement=("TWO", "THREE"),
            ),
        )

    def test_a_suggestion_on_one_line_has_one_line(self):
        found = suggestions.parse_thread(thread_node(lines=(4, 4)), HEAD)
        self.assertEqual(found.place.lines, Lines(4, 4))
        self.assertEqual(found.original_lines, Lines(4, 4))

    def test_a_thread_that_is_no_open_suggestion_of_the_app_is_none(self):
        for name, node in (
            ("resolved", thread_node(resolved=True)),
            ("of a user", thread_node(author=("User", "peppy-open-code-review"))),
            ("of another app", thread_node(author=("Bot", "github-actions"))),
            ("no suggestion", thread_node(body="Only text.")),
            ("no comment", {**thread_node(), "comments": {"nodes": []}}),
        ):
            with self.subTest(thread=name):
                self.assertIsNone(suggestions.parse_thread(node, HEAD))

    def test_a_suggestion_that_no_commit_can_take_is_left_out(self):
        for name, node, reason in (
            (
                "outdated",
                thread_node(outdated=True),
                suggestions.OUTDATED_REASON,
            ),
            (
                "on the base",
                thread_node(side="LEFT", start_side="LEFT"),
                suggestions.BASE_SIDE_REASON,
            ),
            (
                "from the base to the head",
                thread_node(start_side="LEFT"),
                suggestions.BASE_SIDE_REASON,
            ),
            (
                "two blocks",
                thread_node(body="```suggestion\nx\n```\n```suggestion\ny\n```"),
                suggestions.SEVERAL_BLOCKS_REASON,
            ),
            (
                "no end",
                thread_node(body="```suggestion\nx\n"),
                suggestions.UNCLOSED_REASON,
            ),
            (
                "on another commit",
                thread_node(commit=ORIGINAL),
                suggestions.NOT_ON_HEAD_REASON,
            ),
        ):
            with self.subTest(thread=name):
                found = suggestions.parse_thread(node, HEAD)
                self.assertIsInstance(found, LeftOut)
                self.assertEqual(found.reason, reason)
                self.assertEqual(found.place.path, "src/lib.rs")

    def test_an_outdated_suggestion_is_placed_on_the_lines_that_the_review_read(self):
        found = suggestions.parse_thread(
            thread_node(lines=None, original_lines=(8, 9)), HEAD
        )
        self.assertEqual(
            found,
            LeftOut(
                Place("src/lib.rs", Lines(8, 9), f"{PULL_URL}#discussion_r1"),
                suggestions.OUTDATED_REASON,
            ),
        )

    def test_a_comment_that_a_user_edited_is_left_out(self):
        node = thread_node()
        node["comments"]["nodes"][0]["editor"] = {"__typename": "User", "login": "eve"}
        found = suggestions.parse_thread(node, HEAD)
        self.assertEqual(found.reason, suggestions.EDITED_REASON)

    def test_a_comment_that_the_app_edited_is_open(self):
        node = thread_node()
        node["comments"]["nodes"][0]["editor"] = {
            "__typename": "Bot",
            "login": "peppy-open-code-review",
        }
        self.assertIsInstance(suggestions.parse_thread(node, HEAD), OpenSuggestion)

    def test_a_comment_on_the_whole_file_is_left_out(self):
        node = thread_node(lines=None)
        comment = node["comments"]["nodes"][0]
        comment["originalLine"] = comment["originalStartLine"] = None
        self.assertEqual(
            suggestions.parse_thread(node, HEAD),
            LeftOut(
                Place("src/lib.rs", None, f"{PULL_URL}#discussion_r1"),
                suggestions.FILE_COMMENT_REASON,
            ),
        )

    def test_a_thread_that_github_gives_in_another_form_stops_no_other_one(self):
        broken = thread_node(comment=2, thread="T2")
        broken["comments"]["nodes"][0]["path"] = None
        with patch("sys.stdout", io.StringIO()) as output:
            found = suggestions.parse_threads([broken, thread_node()], HEAD)
        self.assertEqual([item.thread for item in found], ["T1"])
        self.assertIn("A review thread is left out", output.getvalue())

    def test_a_comment_with_no_path_is_an_error(self):
        node = thread_node()
        node["comments"]["nodes"][0]["path"] = None
        with self.assertRaises(MergeSetError):
            suggestions.parse_thread(node, HEAD)

    def test_a_comment_that_starts_after_its_end_is_an_error(self):
        node = thread_node()
        node["comments"]["nodes"][0]["startLine"] = 9
        with self.assertRaises(MergeSetError):
            suggestions.parse_thread(node, HEAD)


# The lines of a file --------------------------------------------------------------


class FileLines(unittest.TestCase):
    def test_each_line_keeps_its_end(self):
        self.assertEqual(suggestions.file_lines("a\nb\n"), ["a\n", "b\n"])
        self.assertEqual(suggestions.file_lines("a\nb"), ["a\n", "b"])
        self.assertEqual(suggestions.file_lines("a\r\nb\r\n"), ["a\r\n", "b\r\n"])
        self.assertEqual(suggestions.file_lines(""), [])

    def test_the_lines_of_the_span_are_replaced(self):
        lines = suggestions.file_lines(TEXT)
        self.assertEqual(
            "".join(suggestions.replaced_lines(lines, Lines(2, 3), ("TWO",))),
            "one\nTWO\nfour\n",
        )
        self.assertEqual(
            "".join(suggestions.replaced_lines(lines, Lines(1, 1), ("A", "B", "C"))),
            "A\nB\nC\ntwo\nthree\nfour\n",
        )

    def test_an_empty_replacement_removes_the_lines(self):
        lines = suggestions.file_lines(TEXT)
        self.assertEqual(
            "".join(suggestions.replaced_lines(lines, Lines(2, 3), ())), "one\nfour\n"
        )

    def test_the_new_lines_take_the_line_end_of_the_file(self):
        lines = suggestions.file_lines("one\r\ntwo\r\n")
        self.assertEqual(
            "".join(suggestions.replaced_lines(lines, Lines(2, 2), ("A", "B"))),
            "one\r\nA\r\nB\r\n",
        )

    def test_a_file_of_windows_with_no_final_line_end_keeps_its_line_ends(self):
        lines = suggestions.file_lines("one\r\ntwo")
        self.assertEqual(
            "".join(suggestions.replaced_lines(lines, Lines(2, 2), ("A", "B"))),
            "one\r\nA\r\nB",
        )

    def test_a_file_with_no_final_line_end_keeps_none(self):
        lines = suggestions.file_lines("one\ntwo")
        self.assertEqual(
            "".join(suggestions.replaced_lines(lines, Lines(2, 2), ("A", "B"))),
            "one\nA\nB",
        )


# The plan --------------------------------------------------------------------------


class Plans(unittest.TestCase):
    def plan(self, found, files=None):
        files = (
            {(HEAD, "src/lib.rs"): FileText(TEXT, "100644")} if files is None else files
        )
        return suggestions.plan_suggestions(found, HEAD, reader(files))

    def test_a_suggestion_on_the_lines_that_the_review_read_is_applied(self):
        suggestion = open_suggestion()
        self.assertEqual(
            self.plan([suggestion]),
            Plan(
                applied=(suggestion,),
                left_out=(),
                changes=(
                    suggestions.FileChange(
                        "src/lib.rs", "100644", "one\nTWO\nTHREE\nfour\n"
                    ),
                ),
            ),
        )

    def test_the_suggestions_of_a_file_are_applied_together_with_its_mode(self):
        first = open_suggestion(lines=(1, 1), replacement=("ONE",), comment=1)
        last = open_suggestion(lines=(3, 4), replacement=("END",), comment=2)
        plan = self.plan(
            [last, first], {(HEAD, "src/lib.rs"): FileText(TEXT, "100755")}
        )
        self.assertEqual(plan.applied, (first, last))
        self.assertEqual(
            plan.changes,
            (suggestions.FileChange("src/lib.rs", "100755", "ONE\ntwo\nEND\n"),),
        )

    def test_a_suggestion_moved_to_other_lines_is_applied_when_they_are_the_same(self):
        """GitHub moves a comment down when a commit adds lines above it."""
        moved = open_suggestion(
            lines=(3, 4), original_lines=(2, 3), original_commit=ORIGINAL
        )
        files = {
            (HEAD, "src/lib.rs"): FileText("new\none\ntwo\nthree\n", "100644"),
            (ORIGINAL, "src/lib.rs"): FileText("one\ntwo\nthree\n", "100644"),
        }
        plan = self.plan([moved], files)
        self.assertEqual(plan.applied, (moved,))
        self.assertEqual(plan.changes[0].text, "new\none\nTWO\nTHREE\n")

    def test_a_suggestion_that_the_commit_cannot_take_is_left_out(self):
        workflow = open_suggestion(path=".github/workflows/tests.yml")
        changed = open_suggestion(
            lines=(2, 4), original_lines=(2, 3), original_commit=ORIGINAL
        )
        for name, found, files, reason in (
            ("workflow", workflow, {}, suggestions.WORKFLOW_REASON),
            (
                "lines that changed",
                changed,
                {
                    (HEAD, "src/lib.rs"): FileText(TEXT, "100644"),
                    (ORIGINAL, "src/lib.rs"): FileText(TEXT, "100644"),
                },
                suggestions.LINES_CHANGED_REASON,
            ),
            (
                "no file at the original commit",
                open_suggestion(original_commit=ORIGINAL),
                None,
                suggestions.LINES_CHANGED_REASON,
            ),
            (
                "fewer lines",
                open_suggestion(lines=(4, 5)),
                None,
                suggestions.MISSING_LINES_REASON,
            ),
            (
                "no change",
                open_suggestion(replacement=("two", "three")),
                None,
                suggestions.NO_CHANGE_REASON,
            ),
            ("no file", open_suggestion(), {}, suggestions.MISSING_FILE_REASON),
            (
                "not text",
                open_suggestion(),
                {(HEAD, "src/lib.rs"): Unreadable(suggestions.NOT_TEXT_REASON)},
                suggestions.NOT_TEXT_REASON,
            ),
        ):
            with self.subTest(suggestion=name):
                plan = self.plan([found], files)
                self.assertEqual(plan.applied, ())
                self.assertEqual(plan.changes, ())
                self.assertEqual(plan.left_out, (LeftOut(found.place, reason),))

    def test_a_suggestion_that_overlaps_an_earlier_one_is_left_out(self):
        first = open_suggestion(lines=(2, 3), comment=1)
        second = open_suggestion(lines=(3, 4), replacement=("X",), comment=2)
        plan = self.plan([second, first])
        self.assertEqual(plan.applied, (first,))
        self.assertEqual(
            plan.left_out, (LeftOut(second.place, suggestions.OVERLAP_REASON),)
        )

    def test_the_suggestions_that_the_threads_left_out_stay_first(self):
        outdated = LeftOut(
            Place("src/old.rs", Lines(1, 1), "u"), suggestions.OUTDATED_REASON
        )
        plan = self.plan([open_suggestion(lines=(9, 9)), outdated])
        self.assertEqual(plan.left_out[0], outdated)
        self.assertEqual(plan.left_out[1].reason, suggestions.MISSING_LINES_REASON)


# The box ---------------------------------------------------------------------------


SUMMARY = "<!-- ocr-summary -->\n🔍 **OpenCodeReview** found **2** issue(s).\n"


class SummaryBlocks(unittest.TestCase):
    def test_a_marker_that_the_review_quotes_is_no_block(self):
        """The text of a review can quote the marker and a ticked box."""
        quoted = (
            f"{SUMMARY}- `suggestions.py` (`behavior change`): writes\n\n"
            f"<!-- ocr-suggestions {'0' * 64} -->\n\n"
            "- [x] <!-- ocr-apply --> at the end.\n"
            "<!-- ocr-checkpoint:v1 eyJ2IjoxfQ== -->\n"
        )
        self.assertEqual(suggestions.split_summary(quoted).block, None)
        self.assertFalse(suggestions.is_ticked(quoted))
        boxed = suggestions.with_block(quoted, "Block.\n")
        self.assertTrue(boxed.startswith(quoted))
        self.assertEqual(suggestions.with_block(boxed, None), quoted)

    def test_the_block_of_the_script_follows_a_quoted_marker(self):
        quoted = f"{SUMMARY}Text with <!-- ocr-suggestions {'0' * 64} --> in it.\n"
        boxed = suggestions.with_block(quoted, "- [x] <!-- ocr-apply --> Apply.\n")
        self.assertEqual(
            suggestions.split_summary(boxed),
            suggestions.SummaryText(quoted, "- [x] <!-- ocr-apply --> Apply.\n"),
        )
        self.assertTrue(suggestions.is_ticked(boxed))

    def test_a_tick_in_the_text_of_the_review_is_no_tick(self):
        self.assertFalse(suggestions.is_ticked(f"{SUMMARY}- [x] <!-- ocr-apply -->\n"))

    def test_a_comment_that_a_user_edited_on_the_web_keeps_its_block(self):
        boxed = suggestions.with_block(SUMMARY, "- [x] <!-- ocr-apply --> Apply.\n")
        windows = boxed.replace("\n", "\r\n")
        self.assertTrue(suggestions.is_ticked(windows))
        self.assertEqual(suggestions.with_block(windows, None), SUMMARY)

    def test_the_block_lists_twenty_suggestions_that_it_leaves_out(self):
        left_out = tuple(
            LeftOut(Place("a", Lines(line, line), "u"), suggestions.OUTDATED_REASON)
            for line in range(1, 26)
        )
        block = suggestions.offer_block(Plan((open_suggestion(),), left_out, ()))
        self.assertEqual(block.count(suggestions.OUTDATED_REASON), 20)
        self.assertIn("[`a:20`](u)", block)
        self.assertNotIn("[`a:21`](u)", block)
        self.assertTrue(block.endswith("- and 5 other suggestions.\n"))


class Box(unittest.TestCase):
    def test_a_block_goes_at_the_end_and_comes_out_again(self):
        block = suggestions.offer_block(Plan((open_suggestion(),), (), ()))
        with_box = suggestions.with_block(SUMMARY, block)
        self.assertTrue(with_box.startswith(SUMMARY))
        self.assertTrue(with_box.endswith(block))
        self.assertEqual(suggestions.with_block(with_box, None), SUMMARY)
        self.assertEqual(suggestions.with_block(with_box, block), with_box)
        self.assertEqual(suggestions.with_block(SUMMARY, None), SUMMARY)

    def test_the_box_names_the_number_of_suggestions(self):
        one = suggestions.offer_block(Plan((open_suggestion(),), (), ()))
        self.assertIn(
            "- [ ] <!-- ocr-apply --> **Apply the 1 open suggestion of "
            "OpenCodeReview in one commit.**",
            one,
        )
        two = suggestions.offer_block(
            Plan((open_suggestion(), open_suggestion(comment=2)), (), ())
        )
        self.assertIn("**Apply the 2 open suggestions of", two)
        self.assertFalse(suggestions.is_ticked(two))

    def test_the_box_lists_the_suggestions_that_it_leaves_out(self):
        left_out = LeftOut(
            Place("src/@team.rs", Lines(4, 6), "https://x/1"),
            suggestions.OVERLAP_REASON,
        )
        block = suggestions.offer_block(Plan((open_suggestion(),), (left_out,), ()))
        self.assertIn(
            f"Left out:\n- [`src/@\u200bteam.rs:4-6`](https://x/1): "
            f"{suggestions.OVERLAP_REASON}\n",
            block,
        )

    def test_a_plan_with_nothing_to_apply_has_no_box(self):
        self.assertIsNone(suggestions.offer_block(suggestions.EMPTY_PLAN))
        left_out = LeftOut(Place("a", Lines(1, 1), "u"), suggestions.OUTDATED_REASON)
        self.assertIsNone(suggestions.offer_block(Plan((), (left_out,), ())))

    def test_a_note_comes_first_with_or_without_a_box(self):
        block = suggestions.offer_block(suggestions.EMPTY_PLAN, "No luck.")
        self.assertIn("> No luck.\n", block)
        self.assertNotIn(open_code_review.APPLY_MARKER, block)
        block = suggestions.offer_block(Plan((open_suggestion(),), (), ()), "Again.")
        self.assertLess(block.index("> Again."), block.index("- [ ]"))

    def test_the_tick_of_github_is_the_one_that_the_workflow_looks_for(self):
        block = suggestions.offer_block(Plan((open_suggestion(),), (), ()))
        boxed = suggestions.with_block(SUMMARY, block)
        self.assertFalse(suggestions.is_ticked(boxed))
        ticked = boxed.replace("- [ ]", "- [x]")
        self.assertTrue(suggestions.is_ticked(ticked))
        self.assertIn(open_code_review.TICKED_APPLY_BOX, ticked)
        self.assertTrue(suggestions.is_ticked(boxed.replace("- [ ]", "* [X]")))

    def test_the_result_names_the_commit_and_each_suggestion(self):
        applied = open_suggestion()
        left_out = LeftOut(Place("b", Lines(1, 1), "u"), suggestions.OUTDATED_REASON)
        block = suggestions.result_block(
            REQUESTER,
            f"{PULL_URL}/commits/{NEW_COMMIT}",
            NEW_COMMIT,
            Plan((applied,), (left_out,), ()),
            [applied],
        )
        self.assertIn(
            f"`alice` applied 1 suggestion of OpenCodeReview in "
            f"[{NEW_COMMIT[:12]}]({PULL_URL}/commits/{NEW_COMMIT}).",
            block,
        )
        self.assertIn(f"Applied:\n- {applied.place.link()}\n", block)
        self.assertIn(
            f"GitHub did not resolve the thread of:\n- {applied.place.link()}\n",
            block,
        )
        self.assertIn("Left out:\n- [`b:1`](u)", block)
        self.assertNotIn(open_code_review.APPLY_MARKER, block)


# GitHub ----------------------------------------------------------------------------


def pull_item(fork=False, state="open", branch="feat/change"):
    """A pull request as the REST API gives it."""
    return {
        "number": 42,
        "html_url": PULL_URL,
        "title": "[FRAMEWORK-1] A change",
        "user": {"login": "alice"},
        "state": state,
        "created_at": "2026-11-29T08:00:00Z",
        "merged_at": None,
        "draft": False,
        "body": "",
        "head": {
            "sha": HEAD,
            "ref": branch,
            "repo": {"full_name": "someone/peppy" if fork else "Peppy-bot/peppy"},
        },
        "base": {"ref": "dev", "repo": {"full_name": "Peppy-bot/peppy"}},
    }


def summary_comment(comment_id, body=SUMMARY, login=APP_LOGIN):
    return {
        "id": comment_id,
        "body": body,
        "user": {"login": login, "type": "Bot"},
        "performed_via_github_app": {"slug": login.removesuffix("[bot]")},
    }


def blob_id(data: bytes) -> str:
    return hashlib.sha1(data).hexdigest()


class FakeGitHub:
    """GitHub for one pull request (#42 of peppy): its REST and GraphQL
    calls, with the files of each commit by {(commit, path): (mode, bytes)}.
    `fail` gives the ApiError of a call by (method, path prefix)."""

    def __init__(
        self,
        *,
        pull=None,
        comments=(),
        threads=(),
        files=None,
        permission="write",
        fail=None,
        unresolved=(),
        page_size=100,
        branch_head=HEAD,
    ):
        self.pull = pull or pull_item()
        self.branch_head = branch_head
        self.comments = {item["id"]: dict(item) for item in comments}
        self.threads = list(threads)
        self.files = (
            {(HEAD, "src/lib.rs"): (0o100644, TEXT.encode())}
            if files is None
            else files
        )
        self.blobs = {blob_id(data): data for _, data in self.files.values()}
        self.permission = permission
        self.fail = fail or {}
        self.unresolved = set(unresolved)
        self.page_size = page_size
        self.calls = []
        self.posted = []
        self.resolved = []

    def failure(self, method, path):
        for (failing_method, prefix), error in self.fail.items():
            if method == failing_method and path.startswith(prefix):
                raise error

    def request(self, method, path, query=None, body=None):
        self.calls.append((method, path))
        self.failure(method, path)
        if body is not None:
            self.posted.append((method, path, body))
        if path == f"{REPOSITORY}/pulls/42":
            return self.pull
        if found := re.fullmatch(rf"{REPOSITORY}/issues/comments/(\d+)", path):
            comment = self.comments[int(found[1])]
            if method == "PATCH":
                comment["body"] = body["body"]
            return dict(comment)
        if re.fullmatch(rf"{REPOSITORY}/collaborators/[^/]+/permission", path):
            return {"permission": self.permission}
        if found := re.fullmatch(rf"{REPOSITORY}/git/blobs/([0-9a-f]+)", path):
            content = base64.encodebytes(self.blobs[found[1]]).decode()
            return {"content": content, "encoding": "base64"}
        if path == f"{REPOSITORY}/git/commits/{HEAD}":
            return {"sha": HEAD, "tree": {"sha": "tree-of-head"}}
        if path == f"{REPOSITORY}/git/blobs":
            return {"sha": f"blob-{len(self.posted)}"}
        if path == f"{REPOSITORY}/git/trees":
            return {"sha": "new-tree"}
        if path == f"{REPOSITORY}/git/commits":
            return {"sha": NEW_COMMIT}
        if path.startswith(f"{REPOSITORY}/git/ref/heads/"):
            return {"object": {"sha": self.branch_head}}
        if path.startswith(f"{REPOSITORY}/git/refs/heads/"):
            return {"object": {"sha": body["sha"]}}
        raise AssertionError(f"no fake for {method} {path}")

    def pages(self, path, query=None, key=None):
        self.calls.append(("GET", path))
        if path == f"{REPOSITORY}/issues/42/comments":
            return [dict(item) for item in self.comments.values()]
        raise AssertionError(f"no fake for the pages of {path}")

    def graphql(self, query, variables):
        if query == suggestions.THREADS_QUERY:
            self.calls.append(("GRAPHQL", "threads"))
            start = int(variables["cursor"] or 0)
            page = self.threads[start : start + self.page_size]
            more = start + self.page_size < len(self.threads)
            return {
                "repository": {
                    "pullRequest": {
                        "reviewThreads": {
                            "pageInfo": {
                                "hasNextPage": more,
                                "endCursor": str(start + self.page_size),
                            },
                            "nodes": page,
                        }
                    }
                }
            }
        if query == suggestions.TREE_QUERY:
            self.calls.append(("GRAPHQL", variables["expression"]))
            commit, _, directory = variables["expression"].partition(":")
            entries = [
                {"name": path.rpartition("/")[2], "mode": mode, "oid": blob_id(data)}
                for (file_commit, path), (mode, data) in self.files.items()
                if file_commit == commit and path.rpartition("/")[0] == directory
            ]
            return {"repository": {"object": {"entries": entries}}}
        if query == suggestions.RESOLVE_MUTATION:
            self.calls.append(("GRAPHQL", f"resolve {variables['thread']}"))
            if variables["thread"] in self.unresolved:
                raise ApiError("GraphQL query", None, "FORBIDDEN")
            self.resolved.append(variables["thread"])
            return {"resolveReviewThread": {"thread": {"id": variables["thread"]}}}
        raise AssertionError("no fake for the query")

    def body_of(self, comment_id):
        return self.comments[comment_id]["body"]

    def writes(self, prefix):
        return [call for call in self.posted if call[1].startswith(prefix)]


class Files(unittest.TestCase):
    def test_a_file_is_read_with_its_mode_and_once(self):
        api = FakeGitHub(files={(HEAD, "run.sh"): (0o100755, b"echo\n")})
        files = suggestions.GitHubFiles(api, PEPPY)
        self.assertEqual(files(HEAD, "run.sh"), FileText("echo\n", "100755"))
        self.assertEqual(files(HEAD, "run.sh"), FileText("echo\n", "100755"))
        self.assertEqual(api.calls.count(("GRAPHQL", f"{HEAD}:")), 1)

    def test_a_file_that_no_commit_can_change_as_text_is_unreadable(self):
        api = FakeGitHub(
            files={
                (HEAD, "a/link"): (0o120000, b"target"),
                (HEAD, "a/module"): (0o160000, b""),
                (HEAD, "a/image.png"): (0o100644, b"\x89PNG\xff\xfe"),
            }
        )
        files = suggestions.GitHubFiles(api, PEPPY)
        for path, reason in (
            ("a/link", suggestions.NOT_REGULAR_FILE_REASON),
            ("a/module", suggestions.NOT_REGULAR_FILE_REASON),
            ("a/image.png", suggestions.NOT_TEXT_REASON),
            ("a/missing", suggestions.MISSING_FILE_REASON),
        ):
            with self.subTest(path=path):
                self.assertEqual(files(HEAD, path), Unreadable(reason))

    def test_each_page_of_threads_is_read(self):
        api = FakeGitHub(
            threads=[thread_node(comment=1), thread_node(comment=2)], page_size=1
        )
        threads = suggestions.fetch_threads(api, PEPPY, 42)
        self.assertEqual(len(threads), 2)
        self.assertEqual(api.calls.count(("GRAPHQL", "threads")), 2)


class Offer(unittest.TestCase):
    def offer(self, api):
        return suggestions.offer_suggestions(api, PEPPY, 42)

    def test_the_newest_summary_gets_the_box_and_the_older_ones_lose_it(self):
        older = summary_comment(10, suggestions.with_block(SUMMARY, "An old block.\n"))
        newer = summary_comment(11)
        user = {
            "id": 12,
            "body": SUMMARY,
            "user": {"login": "alice", "type": "User"},
        }
        api = FakeGitHub(comments=[older, newer, user], threads=[thread_node()])
        plan = self.offer(api)
        self.assertEqual(len(plan.applied), 1)
        self.assertEqual(api.body_of(10), SUMMARY)
        self.assertEqual(
            api.body_of(11),
            suggestions.with_block(SUMMARY, suggestions.offer_block(plan)),
        )
        self.assertEqual(api.body_of(12), SUMMARY)

    def test_a_comment_that_holds_the_right_box_is_not_written(self):
        api = FakeGitHub(comments=[summary_comment(11)], threads=[thread_node()])
        self.offer(api)
        self.offer(api)
        self.assertEqual(len(api.writes(f"{REPOSITORY}/issues/comments/")), 1)

    def test_a_pull_request_from_a_fork_gets_no_box(self):
        boxed = suggestions.with_block(SUMMARY, "An old block.\n")
        api = FakeGitHub(
            pull=pull_item(fork=True),
            comments=[summary_comment(11, boxed)],
            threads=[thread_node()],
        )
        self.assertEqual(self.offer(api), suggestions.EMPTY_PLAN)
        self.assertEqual(api.body_of(11), SUMMARY)
        self.assertNotIn(("GRAPHQL", "threads"), api.calls)

    def test_a_pull_request_with_no_summary_gets_no_box(self):
        api = FakeGitHub(threads=[thread_node()])
        self.offer(api)
        self.assertEqual(api.writes(f"{REPOSITORY}/issues/comments/"), [])


def ticked_summary(comment_id=11, threads=None):
    """A summary comment of the App whose box a user ticked, for the
    suggestions of `threads` (one suggestion of thread_node by default)."""
    threads = (thread_node(),) if threads is None else threads
    plan = Plan(tuple(suggestions.parse_thread(node, HEAD) for node in threads), (), ())
    block = suggestions.offer_block(plan).replace("- [ ]", "- [x]")
    return summary_comment(comment_id, suggestions.with_block(SUMMARY, block))


def tick(comment_id=11):
    return suggestions.Tick(PEPPY, 42, comment_id, REQUESTER, True)


class Apply(unittest.TestCase):
    def apply(self, api):
        with patch("sys.stdout", io.StringIO()):
            return suggestions.apply_suggestions(api, tick())

    def test_the_open_suggestions_go_into_one_commit_on_the_head(self):
        other = thread_node(
            path="docs/a.md",
            lines=(1, 1),
            comment=2,
            thread="T2",
            body=suggestion_body("Uno"),
        )
        api = FakeGitHub(
            comments=[ticked_summary(threads=(thread_node(), other))],
            threads=[thread_node(), other],
            files={
                (HEAD, "src/lib.rs"): (0o100644, TEXT.encode()),
                (HEAD, "docs/a.md"): (0o100755, b"one\n"),
            },
        )
        self.assertEqual(self.apply(api), 0)
        self.assertEqual(
            api.writes(f"{REPOSITORY}/git/blobs"),
            [
                (
                    "POST",
                    f"{REPOSITORY}/git/blobs",
                    {"content": "Uno\n", "encoding": "utf-8"},
                ),
                (
                    "POST",
                    f"{REPOSITORY}/git/blobs",
                    {"content": "one\nTWO\nTHREE\nfour\n", "encoding": "utf-8"},
                ),
            ],
        )
        (tree,) = api.writes(f"{REPOSITORY}/git/trees")
        self.assertEqual(tree[2]["base_tree"], "tree-of-head")
        self.assertEqual(
            [(entry["path"], entry["mode"]) for entry in tree[2]["tree"]],
            [("docs/a.md", "100755"), ("src/lib.rs", "100644")],
        )
        (commit,) = api.writes(f"{REPOSITORY}/git/commits")
        self.assertEqual(commit[2]["parents"], [HEAD])
        self.assertEqual(commit[2]["tree"], "new-tree")
        self.assertTrue(
            commit[2]["message"].endswith(
                "Co-authored-by: alice <7+alice@users.noreply.github.com>\n"
            )
        )
        self.assertEqual(
            api.writes(f"{REPOSITORY}/git/refs/"),
            [
                (
                    "PATCH",
                    f"{REPOSITORY}/git/refs/heads/feat/change",
                    {"sha": NEW_COMMIT, "force": False},
                )
            ],
        )
        self.assertEqual(api.resolved, ["T2", "T1"])
        body = api.body_of(11)
        self.assertTrue(body.startswith(SUMMARY))
        self.assertIn("`alice` applied 2 suggestions of OpenCodeReview in", body)
        self.assertIn(f"{PULL_URL}/commits/{NEW_COMMIT}", body)
        self.assertFalse(suggestions.is_ticked(body))

    def test_a_tick_that_an_earlier_run_acted_on_does_nothing(self):
        api = FakeGitHub(comments=[summary_comment(11)], threads=[thread_node()])
        self.assertEqual(self.apply(api), 0)
        self.assertEqual(api.posted, [])

    def test_a_comment_of_another_writer_does_nothing(self):
        comment = ticked_summary()
        comment["user"] = {"login": "alice", "type": "User"}
        comment.pop("performed_via_github_app")
        api = FakeGitHub(comments=[comment], threads=[thread_node()])
        self.assertEqual(self.apply(api), 0)
        self.assertEqual(api.posted, [])

    def assert_refused(self, api, note, box, committed=False):
        """The box comes back unticked after the note, and no branch moved
        unless `committed`."""
        self.assertEqual(self.apply(api), 0)
        self.assertEqual(api.writes(f"{REPOSITORY}/git/commits") != [], committed)
        self.assertEqual(api.resolved, [])
        body = api.body_of(11)
        self.assertIn(f"> {note}\n", body)
        self.assertFalse(suggestions.is_ticked(body))
        self.assertEqual(open_code_review.APPLY_MARKER in body, box)

    def test_a_user_with_no_write_access_gets_no_commit(self):
        api = FakeGitHub(
            comments=[ticked_summary()], threads=[thread_node()], permission="read"
        )
        self.assert_refused(api, suggestions.permission_note("alice"), box=True)

    def test_a_pull_request_from_a_fork_gets_no_commit(self):
        api = FakeGitHub(
            pull=pull_item(fork=True),
            comments=[ticked_summary()],
            threads=[thread_node()],
        )
        self.assert_refused(api, suggestions.FORK_NOTE, box=False)

    def test_a_closed_pull_request_gets_no_commit(self):
        api = FakeGitHub(
            pull=pull_item(state="closed"),
            comments=[ticked_summary()],
            threads=[thread_node()],
        )
        self.assert_refused(api, suggestions.CLOSED_NOTE, box=False)

    def test_a_pull_request_with_nothing_to_apply_gets_no_commit(self):
        api = FakeGitHub(
            comments=[ticked_summary()], threads=[thread_node(resolved=True)]
        )
        self.assert_refused(api, suggestions.NOTHING_NOTE, box=False)

    def test_a_push_during_the_commit_moves_no_branch(self):
        moved = ApiError("PATCH", 422, "Update is not a fast forward")
        api = FakeGitHub(
            comments=[ticked_summary()],
            threads=[thread_node()],
            fail={("PATCH", f"{REPOSITORY}/git/refs/"): moved},
        )
        self.assert_refused(
            api, suggestions.moved_note("feat/change"), box=True, committed=True
        )

    def test_a_commit_that_fails_brings_the_box_back_and_fails(self):
        refused = ApiError("POST", 403, "Resource not accessible by integration")
        api = FakeGitHub(
            comments=[ticked_summary()],
            threads=[thread_node()],
            fail={("POST", f"{REPOSITORY}/git/blobs"): refused},
        )
        with patch("sys.stdout", io.StringIO()), self.assertRaises(ApiError):
            suggestions.apply_suggestions(api, tick())
        body = api.body_of(11)
        self.assertIn(f"> {suggestions.failed_note(refused)}\n", body)
        self.assertIn(open_code_review.APPLY_MARKER, body)
        self.assertFalse(suggestions.is_ticked(body))

    def test_another_refusal_of_the_move_is_a_failure(self):
        refused = ApiError("PATCH", 422, "Reference does not exist")
        api = FakeGitHub(
            comments=[ticked_summary()],
            threads=[thread_node()],
            fail={("PATCH", f"{REPOSITORY}/git/refs/"): refused},
        )
        with patch("sys.stdout", io.StringIO()), self.assertRaises(ApiError):
            suggestions.apply_suggestions(api, tick())
        self.assertIn(suggestions.failed_note(refused), api.body_of(11))

    def test_a_thread_that_github_does_not_resolve_fails_the_run(self):
        api = FakeGitHub(
            comments=[ticked_summary()], threads=[thread_node()], unresolved={"T1"}
        )
        self.assertEqual(self.apply(api), 1)
        self.assertEqual(len(api.writes(f"{REPOSITORY}/git/refs/")), 1)
        self.assertIn("GitHub did not resolve the thread of:", api.body_of(11))

    def test_a_summary_that_a_newer_review_wrote_is_left_as_it_is(self):
        """A post job of a newer review can write the summary comment while
        the job runs: the result of the job does not take its place."""
        api = FakeGitHub(comments=[ticked_summary()], threads=[thread_node()])
        newer = "<!-- ocr-summary -->\nA newer review.\n"
        original = api.request

        def request(method, path, query=None, body=None):
            if method == "PATCH" and path.startswith(f"{REPOSITORY}/git/refs/"):
                api.comments[11]["body"] = newer
            return original(method, path, query, body)

        api.request = request
        self.assertEqual(self.apply(api), 0)
        self.assertEqual(api.body_of(11), newer)
        self.assertEqual(api.resolved, ["T1"])

    def test_the_integration_branch_gets_no_commit(self):
        api = FakeGitHub(
            pull=pull_item(branch="dev"),
            comments=[ticked_summary()],
            threads=[thread_node()],
        )
        self.assert_refused(api, suggestions.integration_branch_note("dev"), box=False)
        self.assertNotIn(("GRAPHQL", "threads"), api.calls)

    def test_a_branch_that_a_force_push_took_back_moves_not(self):
        """The commit is a fast forward from a commit before the head, so the
        job reads the branch before it moves it."""
        api = FakeGitHub(
            comments=[ticked_summary()], threads=[thread_node()], branch_head=ORIGINAL
        )
        self.assert_refused(
            api, suggestions.moved_note("feat/change"), box=True, committed=True
        )
        self.assertEqual(api.writes(f"{REPOSITORY}/git/refs/"), [])


class CommitMessage(unittest.TestCase):
    def test_the_message_names_each_suggestion_and_the_user(self):
        pull = open_code_review.fetch_pull_request(FakeGitHub(), PEPPY, 42).pull_request
        message = suggestions.commit_message(
            pull,
            Plan((open_suggestion(), open_suggestion(lines=(9, 9))), (), ()),
            REQUESTER,
        )
        self.assertEqual(
            message,
            "Apply the suggestions of the OpenCodeReview review\n\n"
            "The App peppy-open-code-review applies 2 suggestions of the review "
            "of #42, for alice:\n\n"
            "- src/lib.rs:2-3\n- src/lib.rs:9\n\n"
            "Co-authored-by: alice <7+alice@users.noreply.github.com>\n",
        )


# The commands ---------------------------------------------------------------------


class Commands(unittest.TestCase):
    def environment(self, root, event_name, event):
        path = Path(root) / "event.json"
        path.write_text(json.dumps(event))
        return {
            "GITHUB_REPOSITORY": "Peppy-bot/peppy",
            "GITHUB_EVENT_NAME": event_name,
            "GITHUB_EVENT_PATH": str(path),
            "REVIEW_TOKEN": "ghs_token",
        }

    def edit(self, body, before):
        event = {
            "action": "edited",
            "issue": {"number": 42, "pull_request": {"url": PULL_URL}},
            "comment": {"id": 11, "body": body},
            "sender": {"login": "alice", "id": 7},
        }
        if before is not None:
            event["changes"] = {"body": {"from": before}}
        return event

    def tick_of(self, event, event_name="issue_comment"):
        with tempfile.TemporaryDirectory() as root:
            return suggestions.parse_tick(self.environment(root, event_name, event))

    def test_an_edit_that_ticked_the_box_is_a_tick(self):
        ticked = ticked_summary()["body"]
        unticked = ticked.replace("- [x]", "- [ ]")
        self.assertEqual(
            self.tick_of(self.edit(ticked, unticked)),
            suggestions.Tick(PEPPY, 42, 11, REQUESTER, True),
        )

    def test_an_edit_that_did_not_tick_the_box_is_no_tick(self):
        ticked = ticked_summary()["body"]
        unticked = ticked.replace("- [x]", "- [ ]")
        for name, body, before in (
            ("untick", unticked, ticked),
            ("other text", f"{ticked}\nmore", ticked),
            ("no text before", ticked, None),
        ):
            with self.subTest(edit=name):
                self.assertFalse(self.tick_of(self.edit(body, before)).ticked)

    def test_an_event_that_is_no_edit_of_a_comment_is_an_error(self):
        for event_name, event in (
            ("issue_comment", {**self.edit("x", "y"), "action": "created"}),
            (
                "pull_request_target",
                {"action": "edited", "pull_request": {"number": 42}},
            ),
        ):
            with self.subTest(event=event_name), self.assertRaises(MergeSetError):
                self.tick_of(event, event_name)

    def test_the_apply_command_acts_on_a_tick_alone(self):
        ticked = ticked_summary()["body"]
        api = FakeGitHub(comments=[ticked_summary()], threads=[thread_node()])
        output = io.StringIO()
        with tempfile.TemporaryDirectory() as root:
            environment = self.environment(
                root, "issue_comment", self.edit(ticked, ticked)
            )
            with (
                patch.dict("os.environ", environment, clear=True),
                patch("suggestions.GitHubApi", lambda token: api),
                patch("sys.stdout", output),
            ):
                self.assertEqual(suggestions.main(["apply"]), 0)
        self.assertEqual(api.calls, [])
        self.assertIn("The edit ticked no box", output.getvalue())

    def post_environment(self, repository="peppy", number="42"):
        """The variables of the last step of the post job of a pull request,
        in a run of the workflow `OpenCodeReview set` of peppy-superproject:
        the matrix of the job gives the pull request, not the event."""
        return {
            "GITHUB_REPOSITORY": "Peppy-bot/peppy-superproject",
            "GITHUB_EVENT_NAME": "repository_dispatch",
            "REVIEW_REPOSITORY": repository,
            "REVIEW_NUMBER": number,
            "REVIEW_TOKEN": "ghs_token",
        }

    def test_the_offer_command_writes_the_box(self):
        api = FakeGitHub(comments=[summary_comment(11)], threads=[thread_node()])
        with (
            patch.dict("os.environ", self.post_environment(), clear=True),
            patch("suggestions.GitHubApi", lambda token: api),
            patch("sys.stdout", io.StringIO()),
        ):
            self.assertEqual(suggestions.main(["offer"]), 0)
        self.assertIn(open_code_review.APPLY_MARKER, api.body_of(11))

    def test_the_offer_command_needs_a_pull_request_of_a_reviewed_repository(self):
        for repository, number, message in (
            ("mujoco", "42", "not of `mujoco`"),
            ("peppy", "x", "REVIEW_NUMBER is a number, not `x`"),
            ("peppy", "0", "names no pull request"),
        ):
            with self.subTest(repository=repository, number=number):
                api = FakeGitHub(comments=[summary_comment(11)])
                output = io.StringIO()
                with (
                    patch.dict(
                        "os.environ",
                        self.post_environment(repository, number),
                        clear=True,
                    ),
                    patch("suggestions.GitHubApi", lambda token, api=api: api),
                    patch("sys.stdout", output),
                ):
                    self.assertEqual(suggestions.main(["offer"]), 1)
                self.assertEqual(api.calls, [])
                self.assertIn(message, output.getvalue())

    def test_a_call_that_fails_fails_the_command(self):
        api = FakeGitHub(
            comments=[summary_comment(11)],
            fail={("GET", f"{REPOSITORY}/pulls/42"): ApiError("GET", 502, "Bad")},
        )
        output = io.StringIO()
        with (
            patch.dict("os.environ", self.post_environment(), clear=True),
            patch("suggestions.GitHubApi", lambda token: api),
            patch("sys.stdout", output),
        ):
            self.assertEqual(suggestions.main(["offer"]), 1)
        self.assertIn("::error::A call to GitHub failed", output.getvalue())

    def test_another_command_is_an_error(self):
        with patch("sys.stdout", io.StringIO()):
            self.assertEqual(suggestions.main(["merge"]), 1)
            self.assertEqual(suggestions.main([]), 1)

    def test_the_script_runs_as_the_actions_run_it(self):
        """The actions run the file as a script, with no module of the tests
        imported before it. The post job gives `offer` its pull request, and
        the event gives the one of `apply`."""
        for command, variable in (
            ("offer", "REVIEW_NUMBER"),
            ("apply", "GITHUB_REPOSITORY"),
        ):
            with self.subTest(command=command):
                run = subprocess.run(
                    [sys.executable, str(HERE / "suggestions.py"), command],
                    capture_output=True,
                    text=True,
                    env={"PATH": os.environ.get("PATH", "")},
                    check=False,
                )
                self.assertEqual(run.returncode, 1, run.stderr)
                self.assertEqual(run.stderr, "")
                self.assertIn(f"{variable} is not set", run.stdout)


# The actions and the jobs -----------------------------------------------------------


KILL_AFTER_MINUTES = 1
STEP_LIMIT = re.compile(rf"timeout --kill-after={KILL_AFTER_MINUTES}m (\d+)m \\")
# The time of the one call of the token step of an action.
TOKEN_STEP_MINUTES = 1


def job_limit(job: str) -> int:
    text = open_code_review.workflow_job_text(WORKFLOW.read_text(), job)
    (minutes,) = re.findall(r"(?m)^    timeout-minutes: (\d+)$", text)
    return int(minutes)


class ApplyActionContract(unittest.TestCase):
    def test_the_action_gives_what_the_script_reads(self):
        self.assertEqual(
            claude_review.workflow_problems(
                APPLY_ACTION.read_text(),
                open_code_review.APPLY_ACTION_LINES,
                open_code_review.SUGGESTIONS_VARIABLES,
            ),
            [],
        )

    def test_the_token_writes_the_files_and_the_pull_requests_alone(self):
        """It changes no workflow and sets no status, and the job checks out
        nothing of the pull request."""
        text = APPLY_ACTION.read_text()
        self.assertEqual(
            re.findall(r"(?m)^        (permission-[a-z-]+: \w+)$", text),
            ["permission-contents: write", "permission-pull-requests: write"],
        )
        self.assertEqual(text.count("steps.token.outputs.token"), 1)
        self.assertNotIn("github.token", text)
        self.assertNotIn("actions/checkout", text)

    def test_the_job_outlasts_the_steps_of_the_action(self):
        (minutes,) = STEP_LIMIT.findall(APPLY_ACTION.read_text())
        self.assertGreater(
            job_limit("apply"), int(minutes) + KILL_AFTER_MINUTES + TOKEN_STEP_MINUTES
        )


if __name__ == "__main__":
    unittest.main()
