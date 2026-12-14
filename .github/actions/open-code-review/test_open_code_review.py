"""Tests for the OpenCodeReview trigger and workflow check actions of peppy
(author, start, check).

All decisions run on fixed input data and fakes of GitHub: no test touches
the network.
"""

from __future__ import annotations

import io
import json
import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import open_code_review
from open_code_review import ReviewEvent, Visibility, merge_set
from merge_set import (
    PEPPY,
    PLATFORM,
    SUPERPROJECT,
    ApiError,
    MergeSetError,
    Repository,
)

CHECK_ACTION = Path(__file__).resolve().parent / "check" / "action.yml"
AUTHOR_ACTION = Path(__file__).resolve().parent / "author" / "action.yml"
START_ACTION = Path(__file__).resolve().parent / "start" / "action.yml"
WORKFLOWS = Path(__file__).resolve().parents[2] / "workflows"
WORKFLOW = WORKFLOWS / "open-code-review.yml"
HEAD = "b" * 40
BRANCH = "feat/parser"
OTHER_REPO = Repository("other-repo", "main", None)


def pull_request_item(
    number=42,
    head=HEAD,
    base="dev",
    body="The body.",
    repository=PEPPY,
    branch=BRANCH,
    fork=True,
    draft=False,
    login="alice",
    state="open",
):
    """A pull request as the REST API returns it: by default, one from a
    fork."""
    owner = "someone" if fork else "Peppy-bot"
    return {
        "number": number,
        "html_url": f"https://github.com/{repository.full_name}/pull/{number}",
        "title": "Change the parser",
        "body": body,
        "user": None if login is None else {"login": login},
        "state": state,
        "created_at": "2026-11-20T10:00:00Z",
        "merged_at": None,
        "draft": draft,
        "head": {
            "sha": head,
            "ref": branch,
            "repo": {"full_name": f"{owner}/{repository.name}"},
        },
        "base": {"ref": base, "sha": "a" * 40, "repo": {"full_name": repository.full_name}},
    }


def payload_of(
    repository="peppy", number=42, keep=True, requested=False, left_set=None
):
    return {
        "repository": repository,
        "number": number,
        "keep": keep,
        "requested": requested,
        "departed_set": left_set,
    }


class FakeApi:
    """GitHub: each request gives `item`. `calls` holds each request, and
    `bodies` the body of each request that has one, by its path."""

    def __init__(self, item=None):
        self.item = item
        self.calls = []
        self.bodies = []

    def request(self, method, path, query=None, body=None):
        self.calls.append((method, path))
        if body is not None:
            self.bodies.append((path, body))
        return self.item


class OrganisationRepositories(unittest.TestCase):
    def test_a_set_repository_returns_the_merge_set_repository(self):
        for repository in merge_set.REPOSITORIES:
            with self.subTest(repository=repository.name):
                self.assertIs(
                    open_code_review.organisation_repository(repository.full_name),
                    repository,
                )
        self.assertIs(
            open_code_review.organisation_repository("peppy-bot/Platform"), PLATFORM
        )

    def test_the_repository_of_the_review_is_a_set_repository(self):
        self.assertIs(open_code_review.SET_REVIEW_REPOSITORY, SUPERPROJECT)
        self.assertIs(
            open_code_review.organisation_repository("Peppy-bot/peppy-superproject"),
            SUPERPROJECT,
        )
        self.assertIn(SUPERPROJECT, merge_set.REPOSITORIES)

    def test_another_repository_of_the_organization_merges_into_main(self):
        repo = open_code_review.organisation_repository("Peppy-bot/other-repo")
        self.assertEqual(repo, Repository("other-repo", "main", None))
        self.assertNotIn(repo, merge_set.REPOSITORIES)

    def test_a_repository_outside_the_organization_fails(self):
        for full_name in (
            "someone/peppy",
            "Peppy-bot/",
            "Peppy-bot/..",
            "Peppy-bot/a/b",
            "peppy",
        ):
            with (
                self.subTest(repository=full_name),
                self.assertRaisesRegex(
                    MergeSetError,
                    f"repositories of Peppy-bot alone, not of `{re.escape(full_name)}`",
                ),
            ):
                open_code_review.organisation_repository(full_name)


class Helpers(unittest.TestCase):
    ACTION = (
        "    - name: Run the command\n"
        "      env:\n"
        "        REVIEW_TOKEN: ${{ steps.token.outputs.token }}\n"
        "      run: |\n"
        "        timeout --kill-after=1m 2m \\\n"
        "          python3 script.py run\n"
    )

    def test_step_problems_checks_lines_and_variables(self):
        self.assertEqual(
            open_code_review.step_problems(
                self.ACTION, ("python3 script.py run",), ("REVIEW_TOKEN",)
            ),
            [],
        )
        self.assertEqual(
            open_code_review.step_problems(
                self.ACTION,
                ("python3 script.py run", "python3 script.py check"),
                ("REVIEW_TOKEN", "OTHER"),
            ),
            [
                "the line `python3 script.py check`",
                "the variable `OTHER` of the step of the command",
            ],
        )

    def test_required_needs_a_non_empty_value(self):
        self.assertEqual(open_code_review.required({"X": "v"}, "X"), "v")
        for environment in ({}, {"X": ""}):
            with (
                self.subTest(environment=environment),
                self.assertRaisesRegex(MergeSetError, "X is not set"),
            ):
                open_code_review.required(environment, "X")

    def test_error_prints_an_escaped_workflow_command(self):
        with patch("sys.stdout", io.StringIO()) as log:
            self.assertEqual(open_code_review.error("50% done\nand more"), 1)
        self.assertEqual(log.getvalue(), "::error::50%25 done%0Aand more\n")


class Events(unittest.TestCase):
    def parse(self, event_name, event, repository="Peppy-bot/peppy"):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "event.json"
            path.write_text(json.dumps(event))
            return open_code_review.parse_review_event(
                {
                    "GITHUB_REPOSITORY": repository,
                    "GITHUB_EVENT_NAME": event_name,
                    "GITHUB_EVENT_PATH": str(path),
                }
            )

    def test_a_push_names_its_pull_request(self):
        event = {"pull_request": {"number": 42}}
        self.assertEqual(
            open_code_review.pull_request_number("pull_request_target", event), 42
        )

    def test_a_comment_on_a_pull_request_names_it(self):
        event = {"issue": {"number": 7, "pull_request": {"url": "https://x"}}}
        self.assertEqual(
            open_code_review.pull_request_number("issue_comment", event), 7
        )

    def test_a_comment_on_an_issue_starts_no_review(self):
        with self.assertRaisesRegex(MergeSetError, "not on a pull request"):
            open_code_review.pull_request_number(
                "issue_comment", {"issue": {"number": 7}}
            )

    def test_another_event_starts_no_review(self):
        with self.assertRaisesRegex(MergeSetError, "starts no review"):
            open_code_review.pull_request_number("push", {})

    def test_an_event_with_no_number_fails(self):
        for number in (None, 0, -1, "42", True):
            with self.subTest(number=number), self.assertRaises(MergeSetError):
                open_code_review.pull_request_number(
                    "pull_request_target", {"pull_request": {"number": number}}
                )

    def test_a_push_or_a_departure_from_the_set_can_keep_the_round(self):
        for action, keep in (
            ("synchronize", True),
            ("closed", True),
            ("converted_to_draft", True),
            ("opened", False),
            ("reopened", False),
            ("ready_for_review", False),
            ("edited", False),
        ):
            with self.subTest(action=action):
                self.assertIs(
                    open_code_review.can_keep(
                        "pull_request_target", {"action": action}
                    ),
                    keep,
                )
        self.assertFalse(
            open_code_review.can_keep("issue_comment", {"action": "created"})
        )

    def test_a_push_reviews_its_set(self):
        event = self.parse(
            "pull_request_target",
            {"action": "synchronize", "pull_request": pull_request_item(number=42)},
        )
        self.assertEqual(
            event, ReviewEvent(PEPPY, 42, "alice", keep=True, requested=False)
        )

    def test_a_comment_asks_for_the_review_of_its_pull_request(self):
        event = self.parse(
            "issue_comment",
            {
                "action": "created",
                "issue": {"number": 7, "pull_request": {"url": "https://x"}},
                "comment": {"id": 99, "user": {"login": "bob"}},
            },
            repository="Peppy-bot/platform",
        )
        self.assertEqual(
            event,
            ReviewEvent(PLATFORM, 7, "bob", keep=False, requested=True, comment_id=99),
        )

    def test_a_comment_without_a_valid_id_is_refused(self):
        for comment in ({}, {"id": True}, {"id": 0}, {"id": "99"}):
            with (
                self.subTest(comment=comment),
                self.assertRaisesRegex(MergeSetError, "names no comment"),
            ):
                open_code_review.comment_id_of("issue_comment", {"comment": comment})
        self.assertIsNone(
            open_code_review.comment_id_of("pull_request_target", {"comment": {}})
        )

    def test_a_pull_request_that_leaves_its_set_gets_no_review_of_its_own(self):
        for action in ("closed", "converted_to_draft"):
            with self.subTest(action=action):
                event = self.parse(
                    "pull_request_target",
                    {
                        "action": action,
                        "pull_request": pull_request_item(number=42, fork=False),
                    },
                )
                self.assertEqual(
                    event,
                    ReviewEvent(
                        PEPPY,
                        42,
                        "alice",
                        keep=True,
                        reviews=False,
                        left_set=BRANCH,
                    ),
                )

    def test_a_pull_request_of_the_repository_of_the_review_leaves_its_set(self):
        # The review of each set runs in peppy-superproject, whose own pull
        # requests are in the set of their branch as those of each other
        # repository of a set.
        event = self.parse(
            "pull_request_target",
            {
                "action": "closed",
                "pull_request": pull_request_item(
                    number=42, fork=False, base="main", repository=SUPERPROJECT
                ),
            },
            repository="Peppy-bot/peppy-superproject",
        )
        self.assertEqual(
            event,
            ReviewEvent(
                SUPERPROJECT, 42, "alice", keep=True, reviews=False, left_set=BRANCH
            ),
        )

    def test_a_pull_request_of_no_set_leaves_no_set(self):
        for case, repository, item in (
            ("from a fork", "Peppy-bot/peppy", pull_request_item(number=42)),
            (
                "into another branch",
                "Peppy-bot/peppy",
                pull_request_item(number=42, fork=False, base="feat/stack"),
            ),
            (
                "of a non-set repo",
                "Peppy-bot/other-repo",
                pull_request_item(
                    number=42, fork=False, base="main", repository=OTHER_REPO
                ),
            ),
        ):
            with self.subTest(case=case):
                event = self.parse(
                    "pull_request_target",
                    {"action": "closed", "pull_request": item},
                    repository=repository,
                )
                self.assertFalse(event.reviews)
                self.assertIsNone(event.left_set)

    def test_a_base_away_from_the_integration_branch_leaves_the_set(self):
        event = self.parse(
            "pull_request_target",
            {
                "action": "edited",
                "changes": {"base": {"ref": {"from": "dev"}}},
                "pull_request": pull_request_item(
                    number=42, fork=False, base="feat/stack"
                ),
            },
        )
        self.assertEqual(
            event, ReviewEvent(PEPPY, 42, "alice", keep=False, left_set=BRANCH)
        )

    def test_another_change_of_the_base_leaves_no_set(self):
        for old_base, new_base in (("feat/stack", "dev"), ("feat/stack", "feat/other")):
            with self.subTest(old=old_base, new=new_base):
                event = self.parse(
                    "pull_request_target",
                    {
                        "action": "edited",
                        "changes": {"base": {"ref": {"from": old_base}}},
                        "pull_request": pull_request_item(
                            number=42, fork=False, base=new_base
                        ),
                    },
                )
                self.assertIsNone(event.left_set)

    def test_a_departure_with_no_pull_request_fails(self):
        with self.assertRaisesRegex(MergeSetError, "lacks the pull request"):
            self.parse(
                "pull_request_target",
                {
                    "action": "closed",
                    "pull_request": {"number": 42, "user": {"login": "alice"}},
                },
            )


class Dispatches(unittest.TestCase):
    def test_a_review_of_the_set_of_the_pull_request_is_one_event(self):
        for keep, requested in ((True, False), (False, False), (False, True)):
            with self.subTest(keep=keep, requested=requested):
                event = ReviewEvent(PLATFORM, 7, "alice", keep, requested=requested)
                self.assertEqual(
                    open_code_review.dispatch_payloads(event),
                    [payload_of("platform", 7, keep, requested)],
                )

    def test_a_departure_is_the_review_of_the_rest_of_the_set_alone(self):
        event = ReviewEvent(PEPPY, 42, "alice", True, reviews=False, left_set=BRANCH)
        self.assertEqual(
            open_code_review.dispatch_payloads(event), [payload_of(left_set=BRANCH)]
        )

    def test_a_base_away_from_the_set_is_two_events(self):
        event = ReviewEvent(PEPPY, 42, "alice", False, left_set=BRANCH)
        self.assertEqual(
            open_code_review.dispatch_payloads(event),
            [payload_of(keep=False), payload_of(keep=True, left_set=BRANCH)],
        )

    def test_a_pull_request_that_leaves_no_set_is_no_event(self):
        event = ReviewEvent(PEPPY, 42, "alice", True, reviews=False)
        self.assertEqual(open_code_review.dispatch_payloads(event), [])


class Authors(unittest.TestCase):
    def test_the_author_of_a_pull_request_or_of_a_comment_decides(self):
        self.assertEqual(
            open_code_review.author_of(
                "pull_request_target",
                {
                    "pull_request": {"user": {"login": "alice"}},
                    "sender": {"login": "bob"},
                },
            ),
            "alice",
        )
        self.assertEqual(
            open_code_review.author_of(
                "issue_comment",
                {
                    "issue": {"user": {"login": "alice"}},
                    "comment": {"user": {"login": "bob"}},
                },
            ),
            "bob",
        )

    def test_an_event_with_no_author_fails(self):
        cases = (
            (
                "push",
                {"pull_request": {"user": {"login": "alice"}}},
                "starts no review",
            ),
            ("pull_request_target", {}, "names no author"),
            ("issue_comment", {"comment": {"user": {"login": ""}}}, "names no author"),
            ("issue_comment", {"comment": {"user": None}}, "names no author"),
        )
        for event_name, event, message in cases:
            with self.subTest(event=event_name, payload=event):
                with self.assertRaisesRegex(MergeSetError, message):
                    open_code_review.author_of(event_name, event)


class RetriedCalls(unittest.TestCase):
    def read(self, outcomes):
        calls = []
        waits = []

        class Api:
            def request(self, method, path, query=None, body=None):
                calls.append(path)
                outcome = outcomes[len(calls) - 1]
                if isinstance(outcome, Exception):
                    raise outcome
                return {"permission": outcome}

        api = open_code_review.RetryingApi(Api(), waits.append)
        try:
            permission = open_code_review.read_permission(api, PLATFORM, "alice")
        except ApiError as exc:
            permission = exc
        return permission, len(calls), waits

    def test_a_short_fault_of_github_is_read_again(self):
        for fault in (
            ApiError("GET", 502, "Bad Gateway"),
            ApiError("GET", None, "reset"),
        ):
            with self.subTest(status=fault.status):
                self.assertEqual(self.read([fault, "write"]), ("write", 2, [10]))

    def test_the_attempts_end_after_their_number(self):
        fault = ApiError("GET", 503, "Unavailable")
        permission, calls, waits = self.read([fault, fault, fault, "write"])
        self.assertIs(permission, fault)
        self.assertEqual((calls, waits), (3, [10, 20]))

    def test_a_refusal_of_github_fails_at_once(self):
        refusal = ApiError("GET", 403, "Resource not accessible by integration")
        permission, calls, waits = self.read([refusal, "write"])
        self.assertIs(permission, refusal)
        self.assertEqual((calls, waits), (1, []))


def start_environment(root, event, event_name="pull_request_target"):
    path = root / "event.json"
    path.write_text(json.dumps(event))
    return {
        "GITHUB_REPOSITORY": "Peppy-bot/peppy",
        "GITHUB_EVENT_NAME": event_name,
        "GITHUB_EVENT_PATH": str(path),
        "REVIEW_TOKEN": "ghs_token",
    }


class AuthorCommand(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.output = self.root / "output"
        self.output.touch()
        self.environment = start_environment(
            self.root,
            {
                "action": "opened",
                "pull_request": {"number": 42, "user": {"login": "alice"}},
            },
        )
        self.environment["GITHUB_OUTPUT"] = str(self.output)

    def run_command(self, api):
        output = io.StringIO()
        self.waits = []
        with (
            patch.dict(os.environ, self.environment, clear=True),
            patch.object(open_code_review, "GitHubApi", lambda token: api),
            patch.object(open_code_review.time, "sleep", self.waits.append),
            patch("sys.stdout", output),
        ):
            code = open_code_review.author_command()
        return code, output.getvalue()

    def test_a_user_with_write_access_starts_a_review(self):
        for permission in ("admin", "maintain", "write"):
            with self.subTest(permission=permission):
                self.output.write_text("")
                api = FakeApi({"permission": permission})
                code, output = self.run_command(api)
                self.assertEqual(code, 0)
                self.assertEqual(self.output.read_text(), "review=true\n")
                self.assertEqual(
                    api.calls,
                    [("GET", "/repos/Peppy-bot/peppy/collaborators/alice/permission")],
                )
                self.assertIn(f"`alice` has the permission `{permission}`", output)

    def test_a_user_with_no_write_access_starts_no_review(self):
        for permission in ("triage", "read", "none"):
            with self.subTest(permission=permission):
                self.output.write_text("")
                code, _ = self.run_command(FakeApi({"permission": permission}))
                self.assertEqual(code, 0)
                self.assertEqual(self.output.read_text(), "review=false\n")

    def test_a_user_that_github_does_not_know_starts_no_review(self):
        class UnknownUserApi(FakeApi):
            def request(self, method, path, query=None, body=None):
                raise ApiError(f"{method} {path}", 404, "Not Found")

        code, _ = self.run_command(UnknownUserApi())
        self.assertEqual(code, 0)
        self.assertEqual(self.output.read_text(), "review=false\n")

    def test_a_call_to_github_that_fails_gives_no_answer(self):
        class FailingApi(FakeApi):
            def request(self, method, path, query=None, body=None):
                raise ApiError(f"{method} {path}", 502, "Bad Gateway")

        code, output = self.run_command(FailingApi())
        self.assertEqual(code, 1)
        self.assertEqual(self.output.read_text(), "")
        self.assertIn("::error::A call to GitHub failed: GET", output)
        self.assertEqual(self.waits, [10, 20])

    def leave(self, item):
        self.environment = start_environment(
            self.root, {"action": "closed", "pull_request": item}
        )
        self.environment["GITHUB_OUTPUT"] = str(self.output)

    def test_a_pull_request_that_leaves_its_set_starts_the_review_of_the_rest(self):
        self.leave(pull_request_item(number=42, fork=False))
        api = FakeApi({"permission": "write"})
        code, _ = self.run_command(api)
        self.assertEqual(code, 0)
        self.assertEqual(self.output.read_text(), "review=true\n")
        self.assertEqual(
            api.calls,
            [("GET", "/repos/Peppy-bot/peppy/collaborators/alice/permission")],
        )

    def test_a_pull_request_that_leaves_no_set_starts_nothing(self):
        self.leave(pull_request_item(number=42))
        api = FakeApi({"permission": "admin"})
        code, output = self.run_command(api)
        self.assertEqual(code, 0)
        self.assertEqual(self.output.read_text(), "review=false\n")
        self.assertEqual(api.calls, [])
        self.assertIn("peppy#42 leaves no set, so the event starts no review", output)

    def test_a_run_of_another_organization_gives_no_answer(self):
        self.environment["GITHUB_REPOSITORY"] = "someone/peppy"
        api = FakeApi({"permission": "admin"})
        code, output = self.run_command(api)
        self.assertEqual(code, 1)
        self.assertEqual((api.calls, self.output.read_text()), ([], ""))
        self.assertIn("repositories of Peppy-bot alone, not of `someone/peppy`", output)


class DispatchCommand(unittest.TestCase):
    PATH = "/repos/Peppy-bot/peppy-superproject/dispatches"

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)

    def run_command(self, event, event_name="pull_request_target", api=None, **values):
        self.api = api or FakeApi()
        self.tokens = []

        def client(token):
            self.tokens.append(token)
            return self.api

        output = io.StringIO()
        environment = {**start_environment(self.root, event, event_name), **values}
        self.waits = []
        with (
            patch.dict(os.environ, environment, clear=True),
            patch.object(open_code_review, "GitHubApi", client),
            patch.object(open_code_review.time, "sleep", self.waits.append),
            patch("sys.stdout", output),
        ):
            code = open_code_review.dispatch_command()
        return code, output.getvalue()

    def assert_sent(self, *payloads):
        self.assertEqual(self.api.calls, [("POST", self.PATH)] * len(payloads))
        self.assertEqual(
            self.api.bodies,
            [
                (
                    self.PATH,
                    {"event_type": "open-code-review", "client_payload": payload},
                )
                for payload in payloads
            ],
        )
        self.assertEqual(self.tokens, ["ghs_token"])

    def test_a_push_sends_the_review_of_its_set(self):
        code, output = self.run_command(
            {"action": "synchronize", "pull_request": pull_request_item(number=42)}
        )
        self.assertEqual(code, 0)
        self.assert_sent(payload_of())
        self.assertIn(
            "Sent the event `open-code-review` of peppy#42 for its set to "
            "Peppy-bot/peppy-superproject.",
            output,
        )

    def test_a_comment_asks_for_the_review_of_its_pull_request(self):
        code, output = self.run_command(
            {
                "action": "created",
                "issue": {"number": 7, "pull_request": {"url": "https://x"}},
                "comment": {"id": 99, "user": {"login": "bob"}},
            },
            "issue_comment",
            GITHUB_REPOSITORY="Peppy-bot/platform",
            REACTION_TOKEN="ghs_reaction",
        )
        self.assertEqual(code, 0)
        reaction_path = "/repos/Peppy-bot/platform/issues/comments/99/reactions"
        self.assertEqual(
            self.api.calls, [("POST", self.PATH), ("POST", reaction_path)]
        )
        self.assertEqual(
            self.api.bodies,
            [
                (
                    self.PATH,
                    {
                        "event_type": "open-code-review",
                        "client_payload": payload_of(
                            "platform", 7, keep=False, requested=True
                        ),
                    },
                ),
                (reaction_path, {"content": "eyes"}),
            ],
        )
        self.assertEqual(self.tokens, ["ghs_token", "ghs_reaction"])
        self.assertIn(
            "Added the reaction `eyes` to comment 99 on platform#7.", output
        )

    def test_a_comment_reaction_failure_warns_without_failing_the_dispatch(self):
        class FailingReactionApi(FakeApi):
            def request(self, method, path, query=None, body=None):
                self.calls.append((method, path))
                if path.endswith("/reactions"):
                    raise ApiError(f"{method} {path}", 502, "Bad Gateway")
                self.bodies.append((path, body))
                return {}

        code, output = self.run_command(
            {
                "action": "created",
                "issue": {"number": 7, "pull_request": {"url": "https://x"}},
                "comment": {"id": 99, "user": {"login": "bob"}},
            },
            "issue_comment",
            api=FailingReactionApi(),
            GITHUB_REPOSITORY="Peppy-bot/platform",
            REACTION_TOKEN="ghs_reaction",
        )
        self.assertEqual(code, 0)
        self.assertEqual(
            self.api.calls,
            [
                ("POST", self.PATH),
                ("POST", "/repos/Peppy-bot/platform/issues/comments/99/reactions"),
            ],
        )
        self.assertEqual(self.waits, [])
        self.assertIn(
            "::warning::Could not add the `eyes` reaction to comment 99:", output
        )

    def test_a_comment_without_reaction_token_warns_without_failing(self):
        code, output = self.run_command(
            {
                "action": "created",
                "issue": {"number": 7, "pull_request": {"url": "https://x"}},
                "comment": {"id": 99, "user": {"login": "bob"}},
            },
            "issue_comment",
            GITHUB_REPOSITORY="Peppy-bot/platform",
        )
        self.assertEqual(code, 0)
        self.assert_sent(payload_of("platform", 7, keep=False, requested=True))
        self.assertIn("::warning::REACTION_TOKEN is not set", output)

    def test_a_comment_adds_no_reaction_when_the_dispatch_fails(self):
        class RefusingApi(FakeApi):
            def request(self, method, path, query=None, body=None):
                self.calls.append((method, path))
                raise ApiError(f"{method} {path}", 403, "Forbidden")

        code, output = self.run_command(
            {
                "action": "created",
                "issue": {"number": 7, "pull_request": {"url": "https://x"}},
                "comment": {"id": 99, "user": {"login": "bob"}},
            },
            "issue_comment",
            api=RefusingApi(),
            GITHUB_REPOSITORY="Peppy-bot/platform",
            REACTION_TOKEN="ghs_reaction",
        )
        self.assertEqual(code, 1)
        self.assertEqual(self.api.calls, [("POST", self.PATH)])
        self.assertEqual(self.tokens, ["ghs_token"])
        self.assertIn("::error::A call to GitHub failed: POST", output)

    def test_a_pull_request_that_leaves_its_set_sends_the_review_of_the_rest(self):
        for action in ("closed", "converted_to_draft"):
            with self.subTest(action=action):
                code, _ = self.run_command(
                    {
                        "action": action,
                        "pull_request": pull_request_item(number=42, fork=False),
                    }
                )
                self.assertEqual(code, 0)
                self.assert_sent(payload_of(left_set=BRANCH))

    def edit_base(self, old_base, new_base):
        return self.run_command(
            {
                "action": "edited",
                "changes": {"base": {"ref": {"from": old_base}}},
                "pull_request": pull_request_item(number=42, fork=False, base=new_base),
            }
        )

    def test_a_base_away_from_the_set_sends_two_reviews(self):
        code, output = self.edit_base("dev", "feat/stack")
        self.assertEqual(code, 0)
        self.assert_sent(payload_of(keep=False), payload_of(keep=True, left_set=BRANCH))
        self.assertIn("of peppy#42 for its set to", output)
        self.assertIn(f"of peppy#42 for the rest of the set `{BRANCH}` to", output)

    def test_another_change_of_the_base_sends_one_review(self):
        for old_base, new_base in (("feat/stack", "dev"), ("feat/stack", "feat/other")):
            with self.subTest(old=old_base, new=new_base):
                code, _ = self.edit_base(old_base, new_base)
                self.assertEqual(code, 0)
                self.assert_sent(payload_of(keep=False))

    def test_a_pull_request_that_leaves_no_set_sends_nothing(self):
        for name, item, repository in (
            ("from a fork", pull_request_item(number=42), "Peppy-bot/peppy"),
            (
                "into another branch",
                pull_request_item(number=42, fork=False, base="feat/stack"),
                "Peppy-bot/peppy",
            ),
            (
                "of a non-set repo",
                pull_request_item(
                    number=42, fork=False, base="main", repository=OTHER_REPO
                ),
                "Peppy-bot/other-repo",
            ),
        ):
            with self.subTest(pull_request=name):
                code, output = self.run_command(
                    {"action": "closed", "pull_request": item},
                    GITHUB_REPOSITORY=repository,
                )
                self.assertEqual(code, 0)
                self.assertEqual((self.api.calls, self.tokens), ([], []))
                self.assertIn(
                    "#42 leaves no set, so the event starts no review", output
                )

    def test_a_short_fault_of_github_sends_the_event_again(self):
        class FaultyApi(FakeApi):
            def __init__(self):
                super().__init__()
                self.faults = [ApiError("POST", 502, "Bad Gateway")]

            def request(self, method, path, query=None, body=None):
                if self.faults:
                    self.calls.append((method, path))
                    raise self.faults.pop(0)
                return super().request(method, path, query, body)

        code, _ = self.run_command(
            {"action": "synchronize", "pull_request": pull_request_item(number=42)},
            api=FaultyApi(),
        )
        self.assertEqual(code, 0)
        self.assertEqual(self.api.calls, [("POST", self.PATH)] * 2)
        self.assertEqual(self.waits, [10])

    def test_an_event_that_github_refuses_fails_the_step(self):
        class RefusingApi(FakeApi):
            def request(self, method, path, query=None, body=None):
                self.calls.append((method, path))
                raise ApiError(f"{method} {path}", 403, "Resource not accessible")

        code, output = self.run_command(
            {
                "action": "edited",
                "changes": {"base": {"ref": {"from": "dev"}}},
                "pull_request": pull_request_item(
                    number=42, fork=False, base="feat/stack"
                ),
            },
            api=RefusingApi(),
        )
        self.assertEqual(code, 1)
        self.assertIn("::error::A call to GitHub failed: POST", output)
        self.assertEqual(self.api.calls, [("POST", self.PATH)])

    def test_a_run_of_another_organization_sends_nothing(self):
        code, output = self.run_command(
            {"action": "synchronize", "pull_request": pull_request_item(number=42)},
            GITHUB_REPOSITORY="someone/peppy",
        )
        self.assertEqual(code, 1)
        self.assertEqual(self.api.calls, [])
        self.assertIn("not of `someone/peppy`", output)


class Arguments(unittest.TestCase):
    def test_each_command_runs_its_function(self):
        for argv, function in (
            (["author"], "author_command"),
            (["dispatch"], "dispatch_command"),
        ):
            with (
                self.subTest(command=argv[0]),
                patch.object(open_code_review, function, return_value=7) as command,
            ):
                self.assertEqual(open_code_review.main(argv), 7)
                command.assert_called_once_with()

    def test_set_review_commands_are_not_in_peppy(self):
        for command in ("plan", "review", "report", "repositories", "check-set-workflow"):
            with (
                self.subTest(command=command),
                patch("sys.stderr", io.StringIO()),
                self.assertRaises(SystemExit),
            ):
                open_code_review.parse_arguments([command])


KILL_AFTER_MINUTES = 1
STEP_LIMIT = re.compile(rf"^timeout --kill-after={KILL_AFTER_MINUTES}m (\d+)m \\$")
TOKEN_STEP_MINUTES = 1
SLIM_RUNNER_MINUTES = 15
ACTION_PATH = re.compile(r'"\$GITHUB_ACTION_PATH/([^"]+)"')


def condition_of(text: str, start: str, end: str) -> str:
    lines = text.splitlines()
    first = next(
        index for index, line in enumerate(lines) if line.strip().startswith(start)
    )
    last = next(
        index
        for index, line in enumerate(lines[first + 1 :], first + 1)
        if line.strip().startswith(end)
    )
    return re.sub(r"\s+", " ", " ".join(lines[first + 1 : last])).strip()


def step_limits(text: str) -> dict[str, int | None]:
    steps: dict[str, int | None] = {}
    step = None
    for line in text.splitlines():
        if line.startswith("    - name: "):
            step = line.removeprefix("    - name: ")
            steps[step] = None
        elif step is not None and (found := STEP_LIMIT.match(line.strip())):
            steps[step] = int(found[1])
    return steps


def run_name_of(text: str) -> str:
    line = next(line for line in text.splitlines() if line.startswith("run-name: "))
    value = line.removeprefix("run-name: ")
    if value.startswith('"'):
        return json.loads(value)
    return value.split(" #", 1)[0].rstrip()


def job_text(text: str, job: str) -> str:
    found = re.search(rf"(?ms)^  {re.escape(job)}:\n(.*?)(?=^  [a-z-]+:\n|\Z)", text)
    if found is None:
        raise AssertionError(f"the workflow has no job `{job}`")
    return found[1]


def job_limit(text: str, job: str) -> int:
    found = re.findall(r"(?m)^    timeout-minutes: (\d+)$", job_text(text, job))
    if len(found) != 1:
        raise AssertionError(f"the job `{job}` has not one limit")
    return int(found[0])


def worst_minutes(limits: dict[str, int | None]) -> int:
    bounded = [minutes for minutes in limits.values() if minutes is not None]
    return sum(bounded) + KILL_AFTER_MINUTES * len(bounded)


def step_text(text: str, name: str) -> str:
    return text.split(f"    - name: {name}\n", 1)[1].split("    - name:")[0]


def permissions_of(step: str) -> list[str]:
    return re.findall(r"(?m)^        (permission-[a-z-]+: \w+)$", step)


def attempts_fit(test: unittest.TestCase, minutes: int) -> None:
    waits = sum(
        open_code_review.API_RETRY_SECONDS * attempt
        for attempt in range(1, open_code_review.API_ATTEMPTS)
    )
    test.assertGreater(minutes * 60, waits + 60)


class ActionPaths(unittest.TestCase):
    def test_each_path_from_the_directory_of_an_action_is_a_file(self):
        root = Path(__file__).resolve().parent
        actions = sorted(root.glob("**/action.yml"))
        self.assertEqual(
            actions, sorted([AUTHOR_ACTION, START_ACTION, CHECK_ACTION])
        )
        for action in actions:
            paths = ACTION_PATH.findall(action.read_text())
            self.assertTrue(paths, action)
            for path in paths:
                with self.subTest(action=action.parent.name, path=path):
                    self.assertTrue((action.parent / path).resolve().is_file())


class AuthorActionContract(unittest.TestCase):
    def test_the_action_gives_what_the_script_reads(self):
        self.assertEqual(
            open_code_review.step_problems(
                AUTHOR_ACTION.read_text(),
                open_code_review.AUTHOR_ACTION_LINES,
                ("REVIEW_TOKEN",),
            ),
            [],
        )

    def test_the_action_reads_with_the_token_of_the_job_and_holds_no_secret(self):
        text = AUTHOR_ACTION.read_text()
        self.assertEqual(
            tuple(step_limits(text)), ("Read the permission of the author",)
        )
        self.assertNotIn("inputs:", text)
        self.assertNotIn("secrets.", text)
        self.assertNotIn("create-github-app-token", text)
        self.assertEqual(text.count("github.token"), 1)

    def test_the_command_has_a_time_limit_that_the_job_holds(self):
        limits = step_limits(AUTHOR_ACTION.read_text())
        self.assertEqual(limits, {"Read the permission of the author": 2})
        attempts_fit(self, limits["Read the permission of the author"])
        self.assertIn(
            "        timeout --kill-after=1m 2m \\\n"
            f"          {open_code_review.AUTHOR_COMMAND}\n",
            AUTHOR_ACTION.read_text(),
        )
        self.assertGreater(open_code_review.AUTHOR_JOB_MINUTES, worst_minutes(limits))
        self.assertLessEqual(open_code_review.AUTHOR_JOB_MINUTES, SLIM_RUNNER_MINUTES)


class StartActionContract(unittest.TestCase):
    STEPS = (
        "Make the token of the event",
        "Make the token of the reaction",
        "Start the review of the set",
    )

    def test_the_action_gives_what_the_script_reads(self):
        self.assertEqual(
            open_code_review.step_problems(
                START_ACTION.read_text(),
                open_code_review.START_ACTION_LINES,
                ("REVIEW_TOKEN", "REACTION_TOKEN"),
            ),
            [],
        )

    def test_only_the_reaction_token_step_is_conditional(self):
        text = START_ACTION.read_text()
        self.assertEqual(tuple(step_limits(text)), self.STEPS)
        self.assertNotIn(" if: ", step_text(text, "Make the token of the event"))
        self.assertNotIn(" if: ", step_text(text, "Start the review of the set"))
        self.assertIn(
            "      if: github.event_name == 'issue_comment'\n",
            step_text(text, "Make the token of the reaction"),
        )
        self.assertNotIn("github.token", text)
        self.assertNotIn(open_code_review.AUTHOR_COMMAND, text)

    def test_the_tokens_are_scoped_to_their_repositories_and_permissions(self):
        text = START_ACTION.read_text()
        token = step_text(text, "Make the token of the event")
        self.assertEqual(permissions_of(token), ["permission-contents: write"])
        self.assertIn(
            f"        repositories: {open_code_review.SET_REVIEW_REPOSITORY.name}\n",
            token,
        )
        reaction = step_text(text, "Make the token of the reaction")
        self.assertEqual(
            permissions_of(reaction), ["permission-pull-requests: write"]
        )
        self.assertIn(
            "        repositories: ${{ github.event.repository.name }}\n",
            reaction,
        )
        self.assertIn("      continue-on-error: true\n", reaction)
        dispatch_step = step_text(text, "Start the review of the set")
        self.assertEqual(text.count("steps.token.outputs.token"), 1)
        self.assertEqual(text.count("steps.reaction-token.outputs.token"), 1)
        self.assertIn(
            "        REVIEW_TOKEN: ${{ steps.token.outputs.token }}\n",
            dispatch_step,
        )
        self.assertIn(
            "        REACTION_TOKEN: ${{ steps.reaction-token.outputs.token }}\n",
            dispatch_step,
        )

    def test_each_command_has_a_time_limit_that_the_job_holds(self):
        limits = step_limits(START_ACTION.read_text())
        self.assertEqual(
            limits,
            {
                "Make the token of the event": None,
                "Make the token of the reaction": None,
                "Start the review of the set": 2,
            },
        )
        self.assertIn(
            "        timeout --kill-after=1m 2m \\\n"
            f"          {open_code_review.DISPATCH_COMMAND}\n",
            START_ACTION.read_text(),
        )
        self.assertGreater(
            open_code_review.START_JOB_MINUTES,
            worst_minutes(limits) + 2 * TOKEN_STEP_MINUTES,
        )
        self.assertLessEqual(open_code_review.START_JOB_MINUTES, SLIM_RUNNER_MINUTES)


class CheckActionContract(unittest.TestCase):
    def test_the_action_runs_the_check_with_a_limit(self):
        text = CHECK_ACTION.read_text()
        self.assertEqual(
            open_code_review.step_problems(
                text,
                (
                    open_code_review.CHECK_COMMAND,
                    open_code_review.CHECK_VISIBILITY_LINE,
                ),
                ("VISIBILITY",),
            ),
            [],
        )
        self.assertEqual(step_limits(text), {"Check the workflow OpenCodeReview": 2})

    def test_the_action_checks_the_path_of_the_workflow_of_peppy(self):
        self.assertEqual(
            WORKFLOWS.parents[1] / open_code_review.WORKFLOW_PATH, WORKFLOW
        )

    def run_check(self, workflow_text, visibility="public"):
        with tempfile.TemporaryDirectory() as directory:
            workspace = Path(directory)
            workflow = workspace / open_code_review.WORKFLOW_PATH
            workflow.parent.mkdir(parents=True)
            workflow.write_text(workflow_text)
            return subprocess.run(
                ["bash", "-c", open_code_review.CHECK_COMMAND],
                capture_output=True,
                text=True,
                env={
                    **os.environ,
                    "GITHUB_ACTION_PATH": str(CHECK_ACTION.parent),
                    "GITHUB_WORKSPACE": str(workspace),
                    "VISIBILITY": visibility,
                },
                check=False,
            )

    def test_the_command_passes_a_workflow_that_gives_what_the_actions_need(self):
        checked = self.run_check(WORKFLOW.read_text())
        self.assertEqual((checked.returncode, checked.stdout), (0, ""))

    def test_the_command_fails_a_workflow_that_lacks_a_line(self):
        checked = self.run_check(
            WORKFLOW.read_text().replace("deployment: false", "deployment: true")
        )
        self.assertEqual(checked.returncode, 1)
        self.assertIn(
            "lacks the line `deployment: false`", checked.stdout + checked.stderr
        )

    def test_the_command_checks_the_runners_of_a_private_repository(self):
        checked = self.run_check(private_workflow(), "private")
        self.assertEqual((checked.returncode, checked.stdout), (0, ""))
        checked = self.run_check(copied_workflow(), "private")
        self.assertEqual(checked.returncode, 1)
        self.assertIn(
            f"the job `author` lacks the line `{PRIVATE_RUNNER}`", checked.stdout
        )

    def test_the_command_fails_an_event_with_no_visibility(self):
        checked = self.run_check(WORKFLOW.read_text(), "")
        self.assertEqual(checked.returncode, 2)
        self.assertIn(
            "`` is not the visibility of a repository: public or private",
            checked.stderr,
        )


APP_JOBS = ("start",)
PUBLIC_FORM = open_code_review.workflow_form(Visibility.PUBLIC)
PRIVATE_FORM = open_code_review.workflow_form(Visibility.PRIVATE)
PUBLIC_RUNNER = "runs-on: ubuntu-slim"
PRIVATE_RUNNER = (
    "runs-on: runs-on=${{ github.run_id }}/runner=ci-small"
    "${{ fromJSON(github.run_attempt) >= 3 && '/spot=false' || '' }}"
)


def copied_workflow():
    text = WORKFLOW.read_text()
    for action in ("open-code-review/author", "open-code-review/start"):
        text = text.replace(
            f"uses: $/.github/actions/{action}\n",
            f"uses: Peppy-bot/peppy/.github/actions/{action}@dev\n",
        )
    return text


def private_workflow():
    text = copied_workflow()
    if text.count(f"    {PUBLIC_RUNNER}\n") != 2:
        raise AssertionError("the workflow of peppy has not two jobs on ubuntu-slim")
    return text.replace(f"    {PUBLIC_RUNNER}\n", f"    {PRIVATE_RUNNER}\n")


def replaced_in_job(text: str, job: str, old: str, new: str) -> str:
    found = job_text(text, job)
    if old not in found:
        raise AssertionError(f"the job `{job}` has no `{old}`")
    return text.replace(found, found.replace(old, new))


class WorkflowContract(unittest.TestCase):
    def problems(self, text):
        return open_code_review.workflow_problems(text, PUBLIC_FORM)

    def test_the_workflow_gives_what_the_action_needs(self):
        self.assertEqual(self.problems(WORKFLOW.read_text()), [])

    def test_a_copy_that_runs_the_actions_of_peppy_at_dev_gives_what_they_need(self):
        text = copied_workflow()
        self.assertIn(
            "uses: Peppy-bot/peppy/.github/actions/open-code-review/start@dev", text
        )
        self.assertNotIn("uses: $/", text)
        self.assertEqual(self.problems(text), [])

    def test_a_copy_that_runs_another_action_is_reported(self):
        text = copied_workflow().replace(
            "open-code-review/start@dev", "open-code-review/start@main"
        )
        self.assertEqual(
            self.problems(text),
            ["the job `start` does not run the action open-code-review/start of peppy"],
        )

    def test_a_workflow_with_another_event_is_reported(self):
        for old, new in (
            (", ready_for_review, edited, closed", ", ready_for_review, closed"),
            (", closed, converted_to_draft]", "]"),
            ("  pull_request_target:\n", "  pull_request:\n"),
            ("    types: [created]\n", "    types: [created]\n  push:\n"),
            ("    types: [created]\n", "    types: [created, edited]\n"),
            ("\npermissions: {}\n\njobs:", "\npermissions: read-all\n\njobs:"),
        ):
            with self.subTest(change=new):
                text = WORKFLOW.read_text().replace(old, new, 1)
                self.assertNotEqual(text, WORKFLOW.read_text())
                self.assertIn(
                    "its events and its permissions are not these alone:\n"
                    + PUBLIC_FORM.events,
                    self.problems(text),
                )

    def test_a_workflow_whose_jobs_of_the_app_create_a_deployment_is_reported(self):
        text = WORKFLOW.read_text().replace("deployment: false", "deployment: true")
        self.assertEqual(
            self.problems(text),
            [f"the job `{job}` lacks the line `deployment: false`" for job in APP_JOBS],
        )

    def test_a_workflow_with_no_key_of_the_app_is_reported(self):
        line = "private-key: ${{ secrets.OPEN_CODE_REVIEW_PRIVATE_KEY }}"
        text = WORKFLOW.read_text().replace(line, "private-key: ${{ secrets.KEY }}")
        self.assertEqual(
            self.problems(text),
            [f"the job `{job}` lacks the line `{line}`" for job in APP_JOBS],
        )

    def test_the_workflow_has_the_two_jobs_of_the_start_of_a_review(self):
        _, _, jobs = WORKFLOW.read_text().partition("\njobs:\n")
        self.assertEqual(
            open_code_review.WORKFLOW_JOB_NAME.findall(jobs), ["author", "start"]
        )
        self.assertEqual(list(PUBLIC_FORM.jobs), ["author", "start"])

    def test_a_write_permission_is_reported(self):
        for job, old, new in (
            ("author", "      contents: read\n", "      contents: write\n"),
            (
                "start",
                "    permissions: {}\n    steps:",
                "    permissions: write-all\n    steps:",
            ),
        ):
            with self.subTest(job=job):
                text = replaced_in_job(WORKFLOW.read_text(), job, old, new)
                granted = new.split("\n")[0].strip()
                self.assertIn(
                    f"it gives a token the permission `{granted}`", self.problems(text)
                )

    def test_a_job_with_another_limit_is_reported(self):
        for job, minutes in (
            ("author", open_code_review.AUTHOR_JOB_MINUTES),
            ("start", open_code_review.START_JOB_MINUTES),
        ):
            with self.subTest(job=job):
                text = replaced_in_job(
                    WORKFLOW.read_text(),
                    job,
                    f"timeout-minutes: {minutes}\n",
                    "timeout-minutes: 3\n",
                )
                self.assertEqual(
                    self.problems(text),
                    [f"the job `{job}` lacks the line `timeout-minutes: {minutes}`"],
                )

    def test_a_job_that_is_not_one_of_the_review_is_reported(self):
        text = WORKFLOW.read_text() + (
            "\n  other:\n    runs-on: ubuntu-slim\n    steps:\n      - run: true\n"
        )
        self.assertEqual(
            self.problems(text),
            ["it has the job `other`, which is not one of the jobs of the review"],
        )

    def test_the_limits_of_the_jobs_are_those_of_the_check(self):
        text = WORKFLOW.read_text()
        self.assertEqual(job_limit(text, "author"), open_code_review.AUTHOR_JOB_MINUTES)
        self.assertEqual(job_limit(text, "start"), open_code_review.START_JOB_MINUTES)

    def test_no_token_of_a_job_writes(self):
        text = WORKFLOW.read_text()
        self.assertNotIn(": write", text)
        self.assertNotIn("write-all", text)

    def test_the_check_workflow_command_checks_the_file(self):
        with patch("sys.stdout", io.StringIO()):
            self.assertEqual(
                open_code_review.main(
                    ["check-workflow", "--visibility", "public", str(WORKFLOW)]
                ),
                0,
            )

    def test_the_merge_set_bot_reads_no_run_of_this_workflow(self):
        text = WORKFLOW.read_text()
        self.assertEqual(re.findall(r"(?m)^name: (.+)$", text), ["OpenCodeReview"])
        self.assertNotEqual("OpenCodeReview", merge_set.OPEN_CODE_REVIEW_WORKFLOW)
        name = re.sub(r"\$\{\{.*?\}\}", "42", run_name_of(text))
        self.assertEqual(name, "OpenCodeReview of #42")
        self.assertIsNone(merge_set.OPEN_CODE_REVIEW_RUN_NAME.fullmatch(name))

    def test_no_workflow_of_peppy_reads_the_association_of_an_author(self):
        for workflow in sorted(WORKFLOWS.glob("*.yml")):
            with self.subTest(workflow=workflow.name):
                code = [
                    line
                    for line in workflow.read_text().splitlines()
                    if not line.strip().startswith("#")
                ]
                self.assertNotIn("author_association", "\n".join(code))

    def test_a_secret_in_the_author_job_is_reported(self):
        anchor = "    permissions:\n      contents: read\n"
        for added, word in (
            ("    environment:\n      name: open-code-review\n", "environment:"),
            (
                "    env:\n      KEY: ${{ secrets.OPEN_CODE_REVIEW_PRIVATE_KEY }}\n",
                "OPEN_CODE_REVIEW_PRIVATE_KEY",
            ),
            (
                "    env:\n      ID: ${{ secrets.OPEN_CODE_REVIEW_CLIENT_ID }}\n",
                "OPEN_CODE_REVIEW_CLIENT_ID",
            ),
        ):
            with self.subTest(word=word):
                text = replaced_in_job(
                    WORKFLOW.read_text(), "author", anchor, added + anchor
                )
                self.assertEqual(
                    self.problems(text), [f"the job `author` holds `{word}`"]
                )


class WorkflowRunnerContract(unittest.TestCase):
    def test_the_two_forms_differ_in_the_runner_of_each_job_alone(self):
        self.assertEqual(PUBLIC_FORM.lines, PRIVATE_FORM.lines)
        self.assertEqual(PUBLIC_FORM.events, PRIVATE_FORM.events)
        self.assertEqual(PUBLIC_FORM.exclusions, PRIVATE_FORM.exclusions)
        for job, (action, required) in PUBLIC_FORM.jobs.items():
            with self.subTest(job=job):
                private_action, private_required = PRIVATE_FORM.jobs[job]
                self.assertEqual(private_action, action)
                self.assertEqual(
                    [
                        (public, private)
                        for public, private in zip(
                            required, private_required, strict=True
                        )
                        if public != private
                    ],
                    [(PUBLIC_RUNNER, PRIVATE_RUNNER)],
                )

    def test_a_private_repository_runs_its_jobs_on_the_smallest_runner_class(self):
        text = private_workflow()
        self.assertEqual(open_code_review.workflow_problems(text, PRIVATE_FORM), [])

    def test_a_private_repository_on_ubuntu_slim_is_reported(self):
        self.assertEqual(
            open_code_review.workflow_problems(copied_workflow(), PRIVATE_FORM),
            [
                f"the job `{job}` lacks the line `{PRIVATE_RUNNER}`"
                for job in ("author", "start")
            ],
        )

    def test_a_public_repository_on_runs_on_is_reported(self):
        self.assertEqual(
            open_code_review.workflow_problems(private_workflow(), PUBLIC_FORM),
            [
                f"the job `{job}` lacks the line `{PUBLIC_RUNNER}`"
                for job in ("author", "start")
            ],
        )

    def test_the_check_command_takes_the_form_of_the_visibility(self):
        with tempfile.TemporaryDirectory() as directory:
            workflow = Path(directory) / "open-code-review.yml"
            for text, visibility, code in (
                (copied_workflow(), "public", 0),
                (copied_workflow(), "private", 1),
                (private_workflow(), "private", 0),
                (private_workflow(), "public", 1),
            ):
                with self.subTest(visibility=visibility, code=code):
                    workflow.write_text(text)
                    with patch("sys.stdout", io.StringIO()):
                        self.assertEqual(
                            open_code_review.main(
                                [
                                    "check-workflow",
                                    "--visibility",
                                    visibility,
                                    str(workflow),
                                ]
                            ),
                            code,
                        )


if __name__ == "__main__":
    unittest.main()
