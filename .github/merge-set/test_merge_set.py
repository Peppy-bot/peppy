"""Tests for the merge-set bot.

The decisions run on fixed input data. The sync runs against FakeGitHub, an
in-memory GitHub with the methods of GitHubGateway, which records what the bot
writes; its waits are recorded, never slept. GitHubGateway runs against
FakeApi, which answers each call from a table, and FakeGit. GitMerges runs the
git of the host against GitFixture, a repository in a temporary directory
that it fetches from as it fetches from GitHub. Nothing touches the network.
The last cases hold the workflows of this repository to the names the script
uses, so the changes job of tests.yml runs these cases on every change.
"""

import base64
import http.client
import io
import json
import os
import subprocess
import tempfile
import textwrap
import unittest
import zipfile
from dataclasses import replace
from datetime import UTC, datetime
from pathlib import Path
from unittest.mock import patch

import merge_set
import resolve_conflicts
from merge_set import (
    HONEZ,
    PEPPY,
    PLATFORM,
    PUBLIC_PEPPY_LIBS,
    SUPERPROJECT,
    AccessRefusal,
    Action,
    ApiError,
    BaseChanges,
    BaseCommit,
    BranchRules,
    CheckRun,
    CheckState,
    CommitStatus,
    Gate,
    RecordedRun,
    JobRecord,
    MergeCommit,
    MergeMethod,
    MergeRefused,
    MergeSetError,
    PullRequest,
    RequiredCheck,
    ReviewDecision,
    TestedRef,
    TestedSet,
    resolve,
)

REPOSITORY_ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = REPOSITORY_ROOT / ".github" / "workflows"

NODES_HUB = merge_set.REPOSITORIES_BY_NAME["nodes-hub"]
CONTRACTS_HUB = merge_set.REPOSITORIES_BY_NAME["contracts-hub"]
LAUNCHERS_HUB = merge_set.REPOSITORIES_BY_NAME["launchers-hub"]
PRIVATE_NODES_HUB = merge_set.REPOSITORIES_BY_NAME["private-nodes-hub"]

SET_NAME = "feat/gripper-force"
BOT = "peppy-merge-set[bot]"
REVIEWER = merge_set.REVIEWER_LOGIN
RUN_URL = "https://github.com/Peppy-bot/peppy/actions/runs/99"
TEST_CHECK = RequiredCheck("test", 15368)
# The ruleset of the integration branches that requires an approval.
APPROVAL_RULESET = 20864833
# The ruleset of the integration branches that requires the CI, which the App
# does not bypass.
CI_RULESET = 24119421
RULES = BranchRules(
    {TEST_CHECK: (CI_RULESET,)}, strict=False, approval_rulesets=(APPROVAL_RULESET,)
)
# A check that only a ruleset the App bypasses requires, as the OpenCodeReview
# review of platform: an admin of every repository of the set merges without
# it.
OCR_CHECK = RequiredCheck("open-code-review", 15368)
OCR_RULESET = 30120458
OCR_RULES = BranchRules(
    {TEST_CHECK: (CI_RULESET,), OCR_CHECK: (OCR_RULESET,)},
    strict=False,
    approval_rulesets=(APPROVAL_RULESET,),
)


# When each pull request opened, unless a test names another time.
OPENED_AT = datetime(2026, 10, 26, 20, 32, tzinfo=UTC)
# A merge while the pull requests of the set are open.
MERGED_AT = datetime(2026, 10, 28, 8, 13, tzinfo=UTC)
# A merge of an earlier set of the same name, before every pull request of
# the set opened.
MERGED_BEFORE_THE_SET = datetime(2026, 9, 1, 12, 0, tzinfo=UTC)


def commit(repository, label="head"):
    """A distinct, fixed commit for each repository and label."""
    return f"{repository.name}:{label}".encode().hex()[:40].ljust(40, "0")


def pull_request(repository, number=1, **changes):
    fields = {
        "repository": repository,
        "number": number,
        "url": f"https://github.com/Peppy-bot/{repository.name}/pull/{number}",
        "title": f"Change {repository.name}",
        # The user who ticks the boxes unless a test names another one.
        "author": "alice",
        "is_open": True,
        "created_at": OPENED_AT,
        "merged_at": None,
        "draft": False,
        "head_commit": commit(repository),
        "head_branch": SET_NAME,
        "base_branch": repository.integration_branch,
        "base_commit": commit(repository, "base"),
        "from_fork": False,
    }
    fields.update(changes)
    return PullRequest(**fields)


def member(repository, *pull_requests, head=None):
    return merge_set.Member(
        repository, head or commit(repository), tuple(pull_requests)
    )


def merged_member(repository, *pull_requests):
    return merge_set.MergedMember(repository, tuple(pull_requests))


def set_state(*members, merged=(), left_behind=()):
    return merge_set.SetState(
        SET_NAME, tuple(members), tuple(merged), tuple(left_behind)
    )


def tested_set(hubs=None, peppy=None, honez=None):
    return TestedSet(hubs=hubs or {}, peppy=peppy, honez=honez)


def no_clean_base_merge(mismatch):
    """The answer of a branch that changed on its own since the job ran."""
    return False


def holds_nothing(repository, commit, ancestor):
    """The answer of a commit that does not hold the head that merged."""
    return False


def run_url(repository, run_id):
    return f"https://github.com/Peppy-bot/{repository.name}/actions/runs/{run_id}"


def recorded_run(repository, run_id=10, completed=True, records=()):
    return RecordedRun(
        repository=repository,
        id=run_id,
        name=f"Tests #{run_id}",
        url=run_url(repository, run_id),
        completed=completed,
        records=tuple(records),
    )


def ci_run_of(repository, state=CheckState.PASSED, run_id=10):
    return merge_set.CiRun(run_url(repository, run_id), state)


def report(pr, **changes):
    fields = {
        "pull_request": pr,
        "mergeable": True,
        "review": ReviewDecision.APPROVED,
        "checks": ((TEST_CHECK, CheckState.PASSED),),
        "ci": ci_run_of(pr.repository),
        "behind": False,
        "stale": (),
        "unbypassed_approval_rulesets": (),
        "waivable_checks": (),
    }
    fields.update(changes)
    return merge_set.PullRequestReport(**fields)


def reports_by_label(*reports):
    return {report.pull_request.label: report for report in reports}


def blocker_texts(state, reports):
    return [blocker.text for blocker in merge_set.set_blockers(state, reports)]


def review(review_id, commit_id, author=REVIEWER, state="APPROVED"):
    """A review; an approval of the reviewer unless the case says otherwise."""
    return merge_set.Review(id=review_id, author=author, state=state, commit=commit_id)


def approval_of(pr, approved_at=None, decision=None, merge_set_approved=False):
    """The approval of the reviewer on a pull request: none unless the case
    gives one."""
    return merge_set.PullRequestApproval(pr, approved_at, decision, merge_set_approved)


def set_approvals(*pull_requests):
    return merge_set.SetApprovals(tuple(pull_requests))


# The approvals of a set in a case that is about another part of its
# dashboard.
NO_APPROVAL = set_approvals()


def record_bundle(text, name=resolve.SET_RECORD_FILE):
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w") as archive:
        archive.writestr(name, text)
    return buffer.getvalue()


def set_record_text(hubs, peppy=None):
    return json.dumps(
        {
            "name": SET_NAME,
            "peppy": peppy
            or {
                "build": "latest-release",
                "version": "peppy v0.31.3",
                "source": "https://peppy.bot/latest/x.tgz",
                "ref": None,
                "commit": None,
            },
            "hubs": hubs,
        }
    )


class Repositories(unittest.TestCase):
    def test_honez_merges_first_then_peppy_and_the_superproject_last(self):
        self.assertEqual(
            [repository.name for repository in merge_set.REPOSITORIES],
            [
                "honez",
                "peppy",
                "public-peppy-libs",
                *(hub.name for hub in resolve.HUBS),
                "platform",
                "peppy-superproject",
            ],
        )

    def test_each_repository_merges_into_its_integration_branch(self):
        self.assertEqual(HONEZ.integration_branch, "main")
        self.assertEqual(PEPPY.integration_branch, "dev")
        self.assertEqual(PUBLIC_PEPPY_LIBS.integration_branch, "main")
        self.assertEqual(PLATFORM.integration_branch, "main")
        self.assertEqual(SUPERPROJECT.integration_branch, "main")
        for hub in resolve.HUBS:
            with self.subTest(hub=hub.name):
                repository = merge_set.REPOSITORIES_BY_NAME[hub.name]
                self.assertEqual(repository.integration_branch, "main")
                self.assertIs(repository.hub, hub)

    def test_every_hub_is_a_repository_of_a_set_and_no_other_repository_is_a_hub(
        self,
    ):
        self.assertEqual(
            [
                repository.hub
                for repository in merge_set.REPOSITORIES
                if repository.hub is not None
            ],
            list(resolve.HUBS),
        )
        for repository in (HONEZ, PEPPY, PUBLIC_PEPPY_LIBS, PLATFORM, SUPERPROJECT):
            with self.subTest(repository=repository.name):
                self.assertIsNone(repository.hub)

    def test_honez_is_no_hub_that_a_job_or_a_daemon_reads(self):
        # honez is a source that peppy builds with: no hub job and no daemon
        # reads it as a repository of nodes.
        self.assertNotIn("honez", resolve.HUBS_BY_NAME)
        self.assertEqual(HONEZ.full_name, resolve.HONEZ_REPOSITORY)

    def test_the_public_repositories_are_honez_peppy_the_libs_and_the_public_hubs(
        self,
    ):
        self.assertEqual(
            [
                repository.name
                for repository in merge_set.REPOSITORIES
                if repository.public
            ],
            [
                "honez",
                "peppy",
                "public-peppy-libs",
                "nodes-hub",
                "launchers-hub",
                "contracts-hub",
                "mcp-hub",
                "pairings-hub",
            ],
        )

    def test_the_review_runs_in_the_superproject(self):
        self.assertIs(merge_set.REVIEW_REPOSITORY, SUPERPROJECT)
        self.assertIs(
            merge_set.repository_of_full_name("Peppy-bot/peppy-superproject"),
            SUPERPROJECT,
        )

    def test_platform_squashes_and_every_other_repository_makes_a_merge_commit(self):
        for repository in merge_set.REPOSITORIES:
            with self.subTest(repository=repository.name):
                self.assertIs(
                    repository.merge_method,
                    MergeMethod.SQUASH if repository is PLATFORM else MergeMethod.MERGE,
                )

    def test_a_pull_request_from_an_integration_branch_names_no_set(self):
        for repository in merge_set.REPOSITORIES:
            with self.subTest(repository=repository.name):
                self.assertIn(
                    repository.integration_branch, resolve.BRANCHES_WITHOUT_SET_NAME
                )

    def test_peppy_is_the_repository_resolve_names(self):
        self.assertEqual(PEPPY.full_name, resolve.PEPPY_REPOSITORY)

    def test_the_token_reaches_every_repository_of_a_set_and_no_other(self):
        self.assertEqual(
            merge_set.repository_list(),
            "honez,peppy,public-peppy-libs,nodes-hub,launchers-hub,contracts-hub,"
            "mcp-hub,pairings-hub,private-nodes-hub,private-launchers-hub,"
            "private-contracts-hub,private-mcp-hub,private-pairings-hub,platform,"
            "peppy-superproject",
        )

    def test_a_repository_outside_every_set_is_refused(self):
        with self.assertRaises(MergeSetError):
            merge_set.repository_named("landing-page")

    def test_a_full_name_names_a_repository_of_a_set_or_none(self):
        self.assertIs(merge_set.repository_of_full_name("Peppy-bot/peppy"), PEPPY)
        self.assertIs(merge_set.repository_of_full_name("peppy-bot/peppy"), PEPPY)
        self.assertIs(
            merge_set.repository_of_full_name("Peppy-bot/public-peppy-libs"),
            PUBLIC_PEPPY_LIBS,
        )
        self.assertIs(merge_set.repository_of_full_name("Peppy-bot/platform"), PLATFORM)
        self.assertIs(merge_set.repository_of_full_name("Peppy-bot/honez"), HONEZ)
        self.assertIsNone(merge_set.repository_of_full_name("Peppy-bot/sim-chat"))
        self.assertIsNone(merge_set.repository_of_full_name("someone/peppy"))
        self.assertIsNone(merge_set.repository_of_full_name("Peppy-bot/landing-page"))


class Events(unittest.TestCase):
    def test_the_branch_of_an_event_names_its_set(self):
        event = merge_set.parse_event(
            "nodes-hub", SET_NAME, "Peppy-bot/nodes-hub", "12"
        )
        self.assertEqual(event.set_name, SET_NAME)
        self.assertEqual(event.pull_request, 12)
        self.assertFalse(event.from_fork)

    def test_an_event_from_a_fork_or_an_integration_branch_has_no_set(self):
        cases = [
            ("nodes-hub", SET_NAME, "someone/nodes-hub"),
            ("nodes-hub", SET_NAME, ""),
            ("nodes-hub", "main", "Peppy-bot/nodes-hub"),
            ("peppy", "dev", "Peppy-bot/peppy"),
        ]
        for repository, branch, head_repository in cases:
            with self.subTest(branch=branch, head_repository=head_repository):
                event = merge_set.parse_event(repository, branch, head_repository, "")
                self.assertIsNone(event.set_name)

    def test_a_malformed_event_is_refused(self):
        for arguments in (
            ("nodes-hub", "", "Peppy-bot/nodes-hub", ""),
            ("nodes-hub", SET_NAME, "Peppy-bot/nodes-hub", "twelve"),
            ("landing-page", SET_NAME, "Peppy-bot/landing-page", ""),
        ):
            with self.subTest(arguments=arguments), self.assertRaises(MergeSetError):
                merge_set.parse_event(*arguments)


class Relay(unittest.TestCase):
    # The events of pull request 7 of nodes-hub, from branch SET_NAME into
    # main, as the webhook of the App gets them.

    def assert_relayed(self, event_name, payload, subject):
        self.assertEqual(merge_set.relay_subject(event_name, payload, BOT), subject)

    def assert_dropped(self, event_name, payload):
        self.assertIsNone(merge_set.relay_subject(event_name, payload, BOT))

    def test_a_pull_request_that_changes_names_its_branch_and_head_repository(self):
        for action in sorted(merge_set.PULL_REQUEST_ACTIONS - {"edited"}):
            with self.subTest(action=action):
                self.assert_relayed(
                    "pull_request", pull_request_event(action), PULL_REQUEST_SUBJECT
                )

    def test_a_pull_request_moved_onto_the_default_branch_is_relayed(self):
        moved = pull_request_event("edited", changes={"base": {"ref": {"from": "x"}}})
        self.assert_relayed("pull_request", moved, PULL_REQUEST_SUBJECT)
        self.assert_dropped(
            "pull_request",
            pull_request_event("edited", changes={"title": {"from": "x"}}),
        )

    def test_a_pull_request_into_another_branch_or_that_does_not_change_is_dropped(
        self,
    ):
        self.assert_dropped("pull_request", pull_request_event("opened", base="other"))
        for action in ("labeled", "assigned", "review_requested"):
            with self.subTest(action=action):
                self.assert_dropped("pull_request", pull_request_event(action))

    def test_a_pull_request_from_a_deleted_fork_has_no_head_repository(self):
        payload = pull_request_event("opened", head_repository=None)
        subject = merge_set.relay_subject("pull_request", payload, BOT)
        self.assertIsNone(subject.head_repository)
        inputs = merge_set.dispatch_inputs(NODES_HUB, subject)
        self.assertEqual(inputs["head-repository"], "")
        event = merge_set.parse_event(
            inputs["repository"],
            inputs["branch"],
            inputs["head-repository"],
            inputs["pull-request"],
        )
        self.assertTrue(event.from_fork)

    def test_a_review_that_changes_the_approvals_is_relayed(self):
        for action in sorted(merge_set.REVIEW_ACTIONS):
            with self.subTest(action=action):
                self.assert_relayed(
                    "pull_request_review",
                    pull_request_event(action),
                    PULL_REQUEST_SUBJECT,
                )
        self.assert_dropped("pull_request_review", pull_request_event("edited"))
        self.assert_dropped(
            "pull_request_review", pull_request_event("submitted", base="other")
        )

    def test_a_review_of_the_reviewer_is_relayed_as_each_other_review(self):
        for action in sorted(merge_set.REVIEW_ACTIONS):
            with self.subTest(action=action):
                payload = pull_request_event(
                    action,
                    review={"user": {"login": REVIEWER}, "state": "approved"},
                    sender={"login": REVIEWER, "type": "Bot"},
                )
                self.assert_relayed(
                    "pull_request_review", payload, PULL_REQUEST_SUBJECT
                )

    def test_a_user_edit_of_a_dashboard_names_its_pull_request_alone(self):
        subject = merge_set.relay_subject(
            "issue_comment", comment_edit(dashboard_text(), dashboard_text()), BOT
        )
        self.assertEqual(subject, merge_set.RelaySubject(7, None, None))
        with self.assertRaises(MergeSetError):
            merge_set.dispatch_inputs(NODES_HUB, subject)

    def test_every_other_comment_event_is_dropped(self):
        def edit(**changes):
            payload = comment_edit(dashboard_text(), dashboard_text(Action.MERGE))
            for path, value in changes.items():
                *parents, key = path.split("__")
                node = payload
                for parent in parents:
                    node = node[parent]
                node[key] = value
            return payload

        for case, payload in (
            ("a new comment", edit(action="created")),
            ("a comment of an issue", edit(issue__pull_request=None)),
            ("a comment of a user", edit(comment__user__login="alice")),
            ("a comment of another bot", edit(comment__user__login="other[bot]")),
            ("an edit of a bot", edit(sender__type="Bot")),
            ("another comment of the bot", edit(comment__body="Merged.")),
        ):
            with self.subTest(case=case):
                self.assert_dropped("issue_comment", payload)

    def test_a_summary_comment_of_the_reviewer_is_dropped(self):
        # The dashboards show the approvals of the reviewer, which come as
        # reviews, and nothing of its summary comment.
        for case, payload in (
            ("a new comment", summary_comment_event("created", SUMMARY_COMMENT)),
            (
                "an edit",
                summary_comment_event(
                    "edited", SUMMARY_COMMENT, before="<!-- ocr-summary -->\n"
                ),
            ),
            ("a deleted comment", summary_comment_event("deleted", SUMMARY_COMMENT)),
        ):
            with self.subTest(case=case):
                self.assert_dropped("issue_comment", payload)

    def test_the_start_and_the_end_of_a_ci_run_name_its_branch_and_pull_request(
        self,
    ):
        for action in ("requested", "completed"):
            with self.subTest(action=action):
                self.assert_relayed(
                    "workflow_run", ci_run_event(action), PULL_REQUEST_SUBJECT
                )

    def test_the_start_of_a_re_run_alone_is_relayed_as_in_progress(self):
        # GitHub sends no `requested` for a re-run.
        self.assert_dropped("workflow_run", ci_run_event("in_progress", attempt=1))
        self.assert_relayed(
            "workflow_run",
            ci_run_event("in_progress", attempt=2),
            PULL_REQUEST_SUBJECT,
        )

    def test_a_run_of_another_workflow_or_event_is_dropped(self):
        self.assert_dropped("workflow_run", ci_run_event("completed", workflow="Lint"))
        self.assert_dropped("workflow_run", ci_run_event("completed", event="push"))

    def test_a_push_to_main_of_a_hub_that_tests_by_project_names_main(self):
        for repository in (NODES_HUB, PRIVATE_NODES_HUB):
            with self.subTest(repository=repository.name):
                self.assert_relayed(
                    "workflow_run",
                    base_push_event(repository),
                    merge_set.RelaySubject(None, "main", repository.full_name),
                )

    def test_every_other_ci_run_of_a_push_is_dropped(self):
        for payload in (
            base_push_event(action="completed"),
            base_push_event(action="in_progress"),
            base_push_event(branch="other"),
            base_push_event(CONTRACTS_HUB),
            base_push_event(PEPPY, branch="dev"),
        ):
            with self.subTest(payload=payload):
                self.assert_dropped("workflow_run", payload)

    def test_the_end_of_a_run_of_the_title_check_names_its_branch(self):
        # GitHub lists no pull request for a run on `pull_request_target`.
        payload = title_check_run_event("completed")
        payload["workflow_run"]["pull_requests"] = []
        self.assert_relayed(
            "workflow_run",
            payload,
            merge_set.RelaySubject(None, SET_NAME, "Peppy-bot/nodes-hub"),
        )

    def test_the_start_of_a_run_of_the_title_check_is_dropped(self):
        for action, attempt in (("requested", 1), ("in_progress", 2)):
            with self.subTest(action=action):
                self.assert_dropped(
                    "workflow_run", title_check_run_event(action, attempt=attempt)
                )

    def test_a_run_of_the_title_check_on_another_event_is_dropped(self):
        self.assert_dropped(
            "workflow_run", title_check_run_event("completed", event="pull_request")
        )

    def test_the_end_of_an_open_code_review_run_names_its_pull_request(self):
        for conclusion in ("success", "failure", "cancelled"):
            with self.subTest(conclusion=conclusion):
                self.assert_relayed(
                    "workflow_run",
                    open_code_review_run_event(conclusion=conclusion),
                    merge_set.RelaySubject(7, None, None, NODES_HUB),
                )

    def test_an_open_code_review_run_whose_plan_is_skipped_is_dropped(self):
        # The plan skips a run of an event of another sender than the App.
        self.assert_dropped(
            "workflow_run", open_code_review_run_event(conclusion="skipped")
        )

    def test_the_start_of_an_open_code_review_run_is_dropped(self):
        for action in ("requested", "in_progress"):
            with self.subTest(action=action):
                self.assert_dropped(
                    "workflow_run", open_code_review_run_event(action=action)
                )

    def test_an_open_code_review_run_on_another_event_is_dropped(self):
        for event in (
            "pull_request_target",
            "issue_comment",
            "workflow_dispatch",
            "push",
        ):
            with self.subTest(event=event):
                self.assert_dropped(
                    "workflow_run", open_code_review_run_event(event=event)
                )

    def test_an_open_code_review_run_of_another_name_is_dropped(self):
        for title in (
            "OpenCodeReview",
            "OpenCodeReview of #7",
            "OpenCodeReview of nodes-hub#",
            "OpenCodeReview of nodes-hub#0",
            "OpenCodeReview of nodes-hub#07",
            "OpenCodeReview of nodes-hub#7 again",
            "OpenCodeReview of nodes-hub#7\n",
            "Run OpenCodeReview of nodes-hub#7",
            "OpenCodeReview of nodes-hub#-7",
            "OpenCodeReview of nodes hub#7",
        ):
            with self.subTest(title=title):
                self.assert_dropped(
                    "workflow_run", open_code_review_run_event(title=title)
                )

    def test_an_open_code_review_run_of_a_repository_of_no_set_is_dropped(self):
        for name in ("infraops", "landing-page", "elsewhere"):
            with self.subTest(name=name):
                self.assert_dropped(
                    "workflow_run",
                    open_code_review_run_event(title=f"OpenCodeReview of {name}#7"),
                )

    def test_an_open_code_review_run_names_a_pull_request_of_honez(self):
        self.assert_relayed(
            "workflow_run",
            open_code_review_run_event(title="OpenCodeReview of honez#7"),
            merge_set.RelaySubject(7, None, None, HONEZ),
        )

    def test_an_open_code_review_run_names_a_pull_request_of_the_review_repository(
        self,
    ):
        # The review repository is a repository of a set too.
        self.assert_relayed(
            "workflow_run",
            open_code_review_run_event(title="OpenCodeReview of peppy-superproject#7"),
            merge_set.RelaySubject(7, None, None, SUPERPROJECT),
        )

    def test_a_run_of_another_workflow_of_the_review_repository_is_dropped(self):
        # `OpenCodeReview` starts the review of the set of a pull request of
        # the review repository, as in each repository of a set.
        for workflow in ("OpenCodeReview", "Review service", "verify-lockfile"):
            for event in ("repository_dispatch", "pull_request", "push"):
                with self.subTest(workflow=workflow, event=event):
                    payload = open_code_review_run_event(event=event)
                    payload["workflow"] = {"name": workflow}
                    self.assert_dropped("workflow_run", payload)
                    self.assertEqual(self.relay("workflow_run", payload)[1], [])

    def test_the_ci_and_the_title_check_of_the_review_repository_are_relayed(self):
        # They are those of a repository of a set: the review repository is
        # one.
        subject = merge_set.RelaySubject(7, SET_NAME, "Peppy-bot/peppy-superproject")
        for case, payload in (
            ("the start of a CI run", ci_run_event("requested")),
            ("the end of a CI run", ci_run_event("completed")),
            ("the end of a title check", title_check_run_event("completed")),
        ):
            with self.subTest(case=case):
                in_review_repository(payload)
                self.assert_relayed("workflow_run", payload, subject)
                token, method, path, body = self.DISPATCH
                inputs = {
                    **body["inputs"],
                    "repository": "peppy-superproject",
                    "head-repository": "Peppy-bot/peppy-superproject",
                }
                self.assertEqual(
                    self.relay("workflow_run", payload)[1],
                    [(token, method, path, {**body, "inputs": inputs})],
                )

    def test_a_review_run_of_a_repository_that_is_not_the_review_repository_is_dropped(
        self,
    ):
        # The review of a set runs in the review repository alone: a workflow
        # of that name elsewhere sets no status of a set.
        payload = open_code_review_run_event()
        payload["repository"] = {
            "full_name": "Peppy-bot/nodes-hub",
            "default_branch": "main",
        }
        self.assert_dropped("workflow_run", payload)

    def test_a_run_of_the_workflow_of_a_repository_of_the_set_is_dropped(self):
        # The workflow `OpenCodeReview` of a repository of a set starts the
        # review of the set and applies the suggestions: it sets no status.
        payload = open_code_review_run_event()
        payload["repository"] = {
            "full_name": "Peppy-bot/nodes-hub",
            "default_branch": "main",
        }
        payload["workflow"] = {"name": "OpenCodeReview"}
        payload["workflow_run"]["event"] = "pull_request_target"
        payload["workflow_run"]["display_title"] = "OpenCodeReview of #7"
        self.assert_dropped("workflow_run", payload)

    def test_the_relay_reads_the_branch_of_the_pull_request_of_a_review_run(self):
        text, calls = self.relay("workflow_run", open_code_review_run_event())
        self.assertEqual(
            calls,
            [
                (
                    "nodes-hub:pull_requests=write",
                    "GET",
                    "/repos/Peppy-bot/nodes-hub/pulls/7",
                    None,
                ),
                self.DISPATCH,
            ],
        )
        self.assertIn(RELAY_RUN_URL, text)

    def test_a_ci_run_of_a_fork_names_no_pull_request(self):
        payload = ci_run_event("completed", head_repository="someone/nodes-hub")
        payload["workflow_run"]["pull_requests"] = []
        subject = merge_set.relay_subject("workflow_run", payload, BOT)
        self.assertIsNone(subject.pull_request)
        self.assertEqual(
            merge_set.dispatch_inputs(NODES_HUB, subject)["pull-request"], ""
        )

    def test_a_deleted_branch_is_relayed_and_a_deleted_tag_is_not(self):
        branch = webhook_event(ref=SET_NAME, ref_type="branch")
        self.assert_relayed(
            "delete",
            branch,
            merge_set.RelaySubject(None, SET_NAME, "Peppy-bot/nodes-hub"),
        )
        self.assert_dropped("delete", {**branch, "ref_type": "tag"})

    def test_an_event_the_relay_does_not_serve_is_dropped(self):
        for event_name in ("push", "installation", "check_run"):
            with self.subTest(event_name=event_name):
                self.assert_dropped(event_name, webhook_event(action="created"))

    def test_an_event_without_what_the_relay_reads_is_refused(self):
        with self.assertRaises(MergeSetError):
            merge_set.relay_subject("pull_request", {"pull_request": {}}, BOT)

    def relay(self, event_name, payload):
        """What the relay says, and its API calls, each (token, method, path,
        body). The token of each call names its scope."""
        calls = []

        def request(api, method, path, query=None, body=None):
            calls.append((api.token, method, path, body))
            if method == "GET":
                return pull_request_item()
            if path.endswith("/dispatches"):
                return {
                    "workflow_run_id": 99,
                    "run_url": "https://api.github.com/repos/Peppy-bot/peppy/actions/runs/99",
                    "html_url": RELAY_RUN_URL,
                }
            return {"id": 1}

        with patch.object(merge_set.GitHubApi, "request", request):
            text = merge_set.relay(
                event_name,
                payload,
                BOT,
                lambda scope: merge_set.GitHubApi(token_of_scope(scope)),
            )
        return text, calls

    DISPATCH = (
        "peppy:actions=write",
        "POST",
        "/repos/Peppy-bot/peppy/actions/workflows/merge-set.yml/dispatches",
        {
            "ref": "dev",
            "inputs": {
                "repository": "nodes-hub",
                "branch": SET_NAME,
                "head-repository": "Peppy-bot/nodes-hub",
                "pull-request": "7",
            },
            "return_run_details": True,
        },
    )

    def test_the_relay_starts_the_sync_for_an_event_that_can_change_a_set(self):
        text, calls = self.relay("pull_request", pull_request_event("synchronize"))
        self.assertEqual(calls, [self.DISPATCH])
        self.assertIn(RELAY_RUN_URL, text)

    def test_the_relay_starts_the_sync_for_an_event_of_a_repository_that_is_no_hub(
        self,
    ):
        token, method, path, body = self.DISPATCH
        for repository in (PUBLIC_PEPPY_LIBS, PLATFORM, SUPERPROJECT):
            with self.subTest(repository=repository.name):
                payload = pull_request_event(
                    "synchronize", head_repository=repository.full_name
                )
                payload["repository"]["full_name"] = repository.full_name
                text, calls = self.relay("pull_request", payload)
                inputs = {
                    **body["inputs"],
                    "repository": repository.name,
                    "head-repository": repository.full_name,
                }
                self.assertEqual(
                    calls, [(token, method, path, {**body, "inputs": inputs})]
                )
                self.assertIn(RELAY_RUN_URL, text)

    def test_a_push_to_main_starts_the_sync_of_main(self):
        token, method, path, body = self.DISPATCH
        _, calls = self.relay("workflow_run", base_push_event())
        inputs = {**body["inputs"], "branch": "main", "pull-request": ""}
        self.assertEqual(calls, [(token, method, path, {**body, "inputs": inputs})])

    def test_the_relay_reads_the_branch_of_a_dashboard_edit(self):
        edit = comment_edit(before=dashboard_text(), after=dashboard_text() + "x")
        text, calls = self.relay("issue_comment", edit)
        self.assertEqual(
            calls,
            [
                (
                    "nodes-hub:pull_requests=write",
                    "GET",
                    "/repos/Peppy-bot/nodes-hub/pulls/7",
                    None,
                ),
                self.DISPATCH,
            ],
        )
        self.assertNotIn("Answered", text)

    def test_the_relay_starts_nothing_for_a_summary_comment_with_a_ticked_box(
        self,
    ):
        # Only a dashboard has boxes: a ticked box in a comment of the
        # reviewer is no request.
        box = merge_set.box_line(Action.MERGE, "Merge").replace("- [ ]", "- [x]")
        payload = summary_comment_event(
            "edited", f"{SUMMARY_COMMENT}\n{box}\n", before=SUMMARY_COMMENT
        )
        text, calls = self.relay("issue_comment", payload)
        self.assertEqual(calls, [])
        self.assertEqual(text, "The `issue_comment` event cannot change a set.")

    def test_a_ticked_box_is_answered_on_its_pull_request_with_the_run(self):
        edit = comment_edit(
            before=dashboard_text(), after=dashboard_text(Action.MERGE), login="bob"
        )
        text, calls = self.relay("issue_comment", edit)
        self.assertEqual(
            calls[1:],
            [
                self.DISPATCH,
                (
                    "nodes-hub:pull_requests=write",
                    "POST",
                    "/repos/Peppy-bot/nodes-hub/issues/7/comments",
                    {
                        "body": f"@bob, the merge-set bot got your request to merge the "
                        f"set `{SET_NAME}`. [This run]({RELAY_RUN_URL}) acts on it, and "
                        "the bot reports the result here.\n"
                    },
                ),
            ],
        )
        self.assertTrue(text.endswith("Answered the request of @bob on #7."))

    def test_the_relay_calls_nothing_for_an_event_that_cannot_change_a_set(self):
        text, calls = self.relay("pull_request", pull_request_event("labeled"))
        self.assertEqual(calls, [])
        self.assertEqual(text, "The `pull_request` event cannot change a set.")

    def test_the_relay_calls_nothing_for_a_repository_no_set_spans(self):
        payload = pull_request_event("opened")
        payload["repository"]["full_name"] = "Peppy-bot/landing-page"
        text, calls = self.relay("pull_request", payload)
        self.assertEqual(calls, [])
        self.assertEqual(text, "No set spans the repository `Peppy-bot/landing-page`.")

    def honez_dispatch(self, head_repository="Peppy-bot/honez"):
        """The start of the sync of the branch of pull request 7 of honez."""
        token, method, path, body = self.DISPATCH
        inputs = {
            **body["inputs"],
            "repository": "honez",
            "head-repository": head_repository,
        }
        return (token, method, path, {**body, "inputs": inputs})

    def test_an_event_of_honez_starts_the_sync_of_its_branch(self):
        # The webhook of the App gets the events of honez as of every
        # repository it is installed on: a pull request and the CI of honez
        # change its set.
        honez = "Peppy-bot/honez"
        for event_name, payload in (
            ("pull_request", pull_request_event("synchronize", head_repository=honez)),
            (
                "pull_request_review",
                pull_request_event("submitted", head_repository=honez),
            ),
            ("workflow_run", ci_run_event("completed", head_repository=honez)),
        ):
            with self.subTest(event=event_name):
                payload["repository"]["full_name"] = honez
                text, calls = self.relay(event_name, payload)
                self.assertEqual(calls, [self.honez_dispatch()])
                self.assertTrue(text.startswith("Started merge-set.yml of peppy for"))

    def test_a_pull_request_of_a_fork_of_honez_names_its_fork_to_the_sync(self):
        # The sync then gives it the status of a pull request of no set.
        payload = pull_request_event("opened", head_repository="someone/honez")
        payload["repository"]["full_name"] = "Peppy-bot/honez"
        _, calls = self.relay("pull_request", payload)
        self.assertEqual(calls, [self.honez_dispatch("someone/honez")])

    def test_a_dispatch_that_names_no_run_is_refused(self):
        self.assertEqual(
            merge_set.dispatched_run_url(
                {"workflow_run_id": 99, "html_url": RELAY_RUN_URL}
            ),
            RELAY_RUN_URL,
        )
        for response in (None, {}, {"workflow_run_id": 99, "html_url": None}):
            with self.subTest(response=response):
                with self.assertRaises(MergeSetError) as refused:
                    merge_set.dispatched_run_url(response)
                self.assertIn("merge-set.yml names no run", str(refused.exception))


RELAY_RUN_URL = "https://github.com/Peppy-bot/peppy/actions/runs/99"
PULL_REQUEST_SUBJECT = merge_set.RelaySubject(7, SET_NAME, "Peppy-bot/nodes-hub")


def token_of_scope(scope):
    """A stand-in token that names its scope."""
    permissions = ",".join(f"{name}={level}" for name, level in scope.permissions)
    return f"{','.join(scope.repositories)}:{permissions}"


def webhook_event(**fields):
    """A webhook payload of an event of nodes-hub."""
    return {
        "repository": {"full_name": "Peppy-bot/nodes-hub", "default_branch": "main"},
        "installation": {"id": 5},
        "sender": {"login": "alice", "type": "User"},
        **fields,
    }


def pull_request_item(base="main", head_repository="Peppy-bot/nodes-hub"):
    """Pull request 7 of nodes-hub, from branch SET_NAME."""
    return {
        "number": 7,
        "head": {
            "ref": SET_NAME,
            "repo": None if head_repository is None else {"full_name": head_repository},
        },
        "base": {"ref": base},
    }


def pull_request_event(
    action, base="main", head_repository="Peppy-bot/nodes-hub", **fields
):
    """A `pull_request` or `pull_request_review` event of pull request 7."""
    return webhook_event(
        action=action,
        pull_request=pull_request_item(base, head_repository),
        **fields,
    )


def ci_run_event(
    action,
    attempt=1,
    workflow=merge_set.CI_WORKFLOW,
    event="pull_request",
    head_repository="Peppy-bot/nodes-hub",
):
    """A `workflow_run` event of a CI run of pull request 7."""
    return webhook_event(
        action=action,
        workflow={"name": workflow},
        workflow_run={
            "event": event,
            "run_attempt": attempt,
            "head_branch": SET_NAME,
            "head_repository": {"full_name": head_repository},
            "pull_requests": [{"number": 7}],
        },
    )


def base_push_event(repository=NODES_HUB, action="requested", branch="main"):
    """A `workflow_run` event of the CI run of a push to a branch."""
    payload = ci_run_event(action, event="push", head_repository=repository.full_name)
    payload["repository"]["full_name"] = repository.full_name
    payload["workflow_run"].update(head_branch=branch, pull_requests=[])
    return payload


def in_review_repository(payload):
    """Make `payload`, an event of a run of pull request 7 of nodes-hub, the
    same event of pull request 7 of the review repository."""
    full_name = merge_set.REVIEW_REPOSITORY.full_name
    payload["repository"]["full_name"] = full_name
    payload["workflow_run"]["head_repository"] = {"full_name": full_name}
    return payload


def title_check_run_event(action, attempt=1, event="pull_request_target"):
    """A `workflow_run` event of a run of the PR title check of pull request
    7."""
    return ci_run_event(
        action, attempt=attempt, workflow=merge_set.TITLE_CHECK_WORKFLOW, event=event
    )


def open_code_review_run_event(
    action="completed",
    event="repository_dispatch",
    conclusion="success",
    title="OpenCodeReview of nodes-hub#7",
):
    """A `workflow_run` event of a run of the OpenCodeReview review of a set
    in peppy-superproject, for an event of nodes-hub#7. GitHub lists no pull
    request for it, and its head branch is the default branch."""
    return webhook_event(
        action=action,
        repository={
            "full_name": "Peppy-bot/peppy-superproject",
            "default_branch": "main",
        },
        workflow={"name": merge_set.OPEN_CODE_REVIEW_WORKFLOW},
        workflow_run={
            "event": event,
            "run_attempt": 1,
            "head_branch": "main",
            "head_repository": {"full_name": "Peppy-bot/peppy-superproject"},
            "pull_requests": [],
            "conclusion": None if action != "completed" else conclusion,
            "display_title": title,
        },
    )


def dashboard_text(*ticked):
    """A merge-set comment whose boxes of `ticked` are ticked."""
    boxes = [merge_set.box_line(action, action.value) for action in Action]
    return (
        f"{merge_set.DASHBOARD_MARKER}\n### Set `{SET_NAME}`\n\n"
        + "\n".join(
            box.replace("- [ ]", "- [x]") if action in ticked else box
            for action, box in zip(Action, boxes)
        )
        + "\n"
    )


def comment_edit(before, after, login="alice"):
    """A user's edit of the merge-set comment of pull request 7."""
    return webhook_event(
        action="edited",
        issue={"number": 7, "pull_request": {"number": 7}},
        comment={"body": after, "user": {"login": BOT}},
        changes={"body": {"from": before}},
        sender={"login": login, "type": "User"},
    )


# A summary comment of the reviewer.
SUMMARY_COMMENT = (
    "<!-- ocr-summary -->\n### OpenCodeReview\n\n"
    f"Set `{SET_NAME}`, round 4, head `abc1234`.\n\n"
    "**Full review:** "
    "[https://review.peppy.bot/sets/set-feat-gripper-force-b6643ea71aab/]"
    "(https://review.peppy.bot/sets/set-feat-gripper-force-b6643ea71aab/).\n"
)


def summary_comment_event(action, body, before=None, login=REVIEWER):
    """An `issue_comment` event of a comment that `login` wrote on pull
    request 7, with the text `body`. `before` is the text from before an
    edit."""
    event = webhook_event(
        action=action,
        issue={"number": 7, "pull_request": {"number": 7}},
        comment={"body": body, "user": {"login": login}},
        sender={"login": login, "type": "Bot"},
    )
    if before is not None:
        event["changes"] = {"body": {"from": before}}
    return event


class TickedBoxesOfAnEdit(unittest.TestCase):
    def test_a_box_ticked_by_the_edit_is_a_request_of_its_editor(self):
        edit = comment_edit(dashboard_text(), dashboard_text(Action.RERUN), "bob")
        self.assertEqual(
            merge_set.ticked_boxes_of_edit(edit),
            merge_set.TickedBoxes("bob", (Action.RERUN,)),
        )

    def test_both_boxes_ticked_by_one_edit_are_both_requests(self):
        edit = comment_edit(
            dashboard_text(), dashboard_text(Action.MERGE, Action.RERUN)
        )
        self.assertEqual(
            merge_set.ticked_boxes_of_edit(edit).actions, (Action.MERGE, Action.RERUN)
        )

    def test_an_edit_that_ticks_no_box_is_no_request(self):
        for before, after in (
            # A box ticked before the edit and still ticked.
            (dashboard_text(Action.MERGE), dashboard_text(Action.MERGE) + "x"),
            # A box unticked.
            (dashboard_text(Action.MERGE), dashboard_text()),
            # Other text changed.
            (dashboard_text(), dashboard_text() + "x"),
        ):
            with self.subTest(before=before, after=after):
                edit = comment_edit(before, after)
                self.assertEqual(merge_set.ticked_boxes_of_edit(edit).actions, ())

    def test_an_edit_without_the_text_from_before_changed_no_text(self):
        for changes in (None, {}, {"body": None}, {"body": {"from": None}}):
            with self.subTest(changes=changes):
                edit = comment_edit(dashboard_text(), dashboard_text(Action.MERGE))
                edit["changes"] = changes
                self.assertEqual(merge_set.ticked_boxes_of_edit(edit).actions, ())
        edit = comment_edit(dashboard_text(), dashboard_text(Action.MERGE))
        del edit["changes"]
        self.assertEqual(merge_set.ticked_boxes_of_edit(edit).actions, ())

    def test_an_edit_without_its_comment_or_editor_is_refused(self):
        for missing in ("comment", "sender"):
            edit = comment_edit(dashboard_text(), dashboard_text(Action.MERGE))
            del edit[missing]
            with self.subTest(missing=missing), self.assertRaises(MergeSetError):
                merge_set.ticked_boxes_of_edit(edit)

    def test_the_answer_names_each_request_and_the_run(self):
        ticked = merge_set.TickedBoxes(
            "bob", (Action.MERGE, Action.APPROVE, Action.RERUN)
        )
        self.assertEqual(
            merge_set.render_request_received(ticked, SET_NAME, RELAY_RUN_URL),
            f"@bob, the merge-set bot got your request to merge the set `{SET_NAME}` "
            f"and to approve the pull requests of the set `{SET_NAME}` "
            f"and to re-run the out-of-date CI of the set `{SET_NAME}`. "
            f"[This run]({RELAY_RUN_URL}) acts on it, and the bot reports the result "
            "here.\n",
        )


def rest_pull_request_item(**changes):
    """Pull request 12 of nodes-hub as the REST API returns it."""
    item = {
        "number": 12,
        "html_url": "https://github.com/Peppy-bot/nodes-hub/pull/12",
        "title": "Add the gripper force",
        "user": {"login": "alice"},
        "state": "open",
        "created_at": "2026-10-26T20:32:00Z",
        "merged_at": None,
        "draft": False,
        "head": {
            "sha": commit(NODES_HUB),
            "ref": SET_NAME,
            "repo": {"full_name": "Peppy-bot/nodes-hub"},
        },
        "base": {
            "ref": "main",
            "sha": commit(NODES_HUB, "base"),
            "repo": {"full_name": "Peppy-bot/nodes-hub"},
        },
    }
    item.update(changes)
    return item


class PullRequests(unittest.TestCase):
    def test_an_open_pull_request_of_the_repository(self):
        parsed = merge_set.parse_pull_request(NODES_HUB, rest_pull_request_item())
        self.assertEqual(
            parsed, pull_request(NODES_HUB, 12, url=parsed.url, title=parsed.title)
        )
        self.assertEqual(parsed.label, "nodes-hub#12")
        self.assertEqual(parsed.reference, "Peppy-bot/nodes-hub#12")

    def test_a_merged_pull_request(self):
        parsed = merge_set.parse_pull_request(
            NODES_HUB,
            rest_pull_request_item(state="closed", merged_at="2026-10-28T08:13:00Z"),
        )
        self.assertFalse(parsed.is_open)
        self.assertTrue(parsed.merged)
        self.assertEqual(parsed.merged_at, MERGED_AT)
        self.assertEqual(parsed.created_at, OPENED_AT)

    def test_the_author_is_the_user_who_opened_it(self):
        self.assertEqual(
            merge_set.parse_pull_request(NODES_HUB, rest_pull_request_item()).author,
            "alice",
        )

    def test_a_pull_request_whose_author_github_does_not_name(self):
        unnamed = rest_pull_request_item()
        del unnamed["user"]
        for item in (rest_pull_request_item(user=None), unnamed):
            with self.subTest(item=item):
                self.assertIsNone(merge_set.parse_pull_request(NODES_HUB, item).author)

    def test_a_pull_request_from_a_fork_or_a_deleted_fork(self):
        for repo in ({"full_name": "someone/nodes-hub"}, None):
            with self.subTest(repo=repo):
                item = rest_pull_request_item()
                item["head"] = {**item["head"], "repo": repo}
                self.assertTrue(merge_set.parse_pull_request(NODES_HUB, item).from_fork)


class ChooseSet(unittest.TestCase):
    def heads(self, *repositories):
        return {
            repository: commit(repository) if repository in repositories else None
            for repository in merge_set.REPOSITORIES
        }

    def pulls(self, **by_name):
        pulls = {repository: [] for repository in merge_set.REPOSITORIES}
        for name, pull_requests in by_name.items():
            pulls[merge_set.REPOSITORIES_BY_NAME[name.replace("_", "-")]] = (
                pull_requests
            )
        return pulls

    def test_the_members_are_the_repositories_with_the_branch_in_merge_order(self):
        state = merge_set.choose_set(
            SET_NAME,
            self.heads(CONTRACTS_HUB, PEPPY, NODES_HUB),
            self.pulls(
                peppy=[pull_request(PEPPY)],
                nodes_hub=[pull_request(NODES_HUB)],
                contracts_hub=[pull_request(CONTRACTS_HUB)],
            ),
        )
        self.assertEqual(
            [m.repository for m in state.members], [PEPPY, NODES_HUB, CONTRACTS_HUB]
        )
        self.assertFalse(state.is_alone)
        self.assertEqual(state.left_behind, ())

    def test_one_repository_with_the_branch_is_alone(self):
        state = merge_set.choose_set(
            SET_NAME,
            self.heads(NODES_HUB),
            self.pulls(nodes_hub=[pull_request(NODES_HUB)]),
        )
        self.assertTrue(state.is_alone)
        self.assertEqual(state.open_pull_requests(), [pull_request(NODES_HUB)])

    def test_a_branch_without_an_open_pull_request_is_a_member(self):
        closed = pull_request(CONTRACTS_HUB, 3, is_open=False)
        state = merge_set.choose_set(
            SET_NAME,
            self.heads(NODES_HUB, CONTRACTS_HUB),
            self.pulls(nodes_hub=[pull_request(NODES_HUB)], contracts_hub=[closed]),
        )
        contracts = state.member_of(CONTRACTS_HUB)
        self.assertEqual(contracts.open_pull_requests, ())
        self.assertIsNone(contracts.pull_request)

    def test_the_branch_of_a_merged_pull_request_is_left_behind(self):
        merged = pull_request(
            CONTRACTS_HUB, 3, is_open=False, merged_at=MERGED_BEFORE_THE_SET
        )
        state = merge_set.choose_set(
            SET_NAME,
            self.heads(NODES_HUB, CONTRACTS_HUB),
            self.pulls(nodes_hub=[pull_request(NODES_HUB)], contracts_hub=[merged]),
        )
        self.assertEqual([m.repository for m in state.members], [NODES_HUB])
        self.assertEqual(state.left_behind, (CONTRACTS_HUB,))
        self.assertTrue(state.is_alone)

    def test_a_branch_with_commits_after_its_merged_pull_request_is_a_member(self):
        merged = pull_request(
            CONTRACTS_HUB,
            3,
            is_open=False,
            merged_at=MERGED_BEFORE_THE_SET,
            head_commit=commit(CONTRACTS_HUB, "old"),
        )
        state = merge_set.choose_set(
            SET_NAME,
            self.heads(NODES_HUB, CONTRACTS_HUB),
            self.pulls(nodes_hub=[pull_request(NODES_HUB)], contracts_hub=[merged]),
        )
        self.assertEqual(
            [m.repository for m in state.members], [NODES_HUB, CONTRACTS_HUB]
        )

    def test_only_the_newest_closed_pull_request_decides(self):
        # The branch name was used before: the newest pull request of it
        # closed unmerged, so the branch still holds a change.
        older = pull_request(
            CONTRACTS_HUB, 3, is_open=False, merged_at=MERGED_BEFORE_THE_SET
        )
        newer = pull_request(CONTRACTS_HUB, 5, is_open=False)
        state = merge_set.choose_set(
            SET_NAME,
            self.heads(NODES_HUB, CONTRACTS_HUB),
            self.pulls(
                nodes_hub=[pull_request(NODES_HUB)], contracts_hub=[older, newer]
            ),
        )
        self.assertEqual(len(state.members), 2)

    def test_pull_requests_from_forks_are_not_part_of_the_set(self):
        fork = pull_request(CONTRACTS_HUB, 3, from_fork=True)
        state = merge_set.choose_set(
            SET_NAME,
            self.heads(NODES_HUB, CONTRACTS_HUB),
            self.pulls(nodes_hub=[pull_request(NODES_HUB)], contracts_hub=[fork]),
        )
        self.assertEqual(state.member_of(CONTRACTS_HUB).open_pull_requests, ())

    def test_several_open_pull_requests_from_the_branch_are_kept(self):
        first = pull_request(NODES_HUB, 1)
        second = pull_request(NODES_HUB, 2, base_branch="release")
        state = merge_set.choose_set(
            SET_NAME, self.heads(NODES_HUB), self.pulls(nodes_hub=[first, second])
        )
        self.assertEqual(state.member_of(NODES_HUB).open_pull_requests, (first, second))
        self.assertIsNone(state.member_of(NODES_HUB).pull_request)

    def test_a_pull_request_that_merged_with_the_set_open_stays_in_it_as_merged(
        self,
    ):
        # GitHub deleted the branch of launchers-hub#132 when it merged.
        merged = pull_request(LAUNCHERS_HUB, 132, is_open=False, merged_at=MERGED_AT)
        state = merge_set.choose_set(
            SET_NAME,
            self.heads(PEPPY, NODES_HUB),
            self.pulls(
                peppy=[pull_request(PEPPY)],
                nodes_hub=[pull_request(NODES_HUB)],
                launchers_hub=[merged],
            ),
        )
        self.assertEqual([m.repository for m in state.members], [PEPPY, NODES_HUB])
        self.assertEqual(state.merged, (merged_member(LAUNCHERS_HUB, merged),))
        self.assertEqual(state.merged_pull_requests(), [merged])
        self.assertEqual(state.left_behind, ())
        self.assertFalse(state.is_alone)

    def test_the_last_repository_left_to_merge_is_alone(self):
        merged = pull_request(LAUNCHERS_HUB, 132, is_open=False, merged_at=MERGED_AT)
        state = merge_set.choose_set(
            SET_NAME,
            self.heads(NODES_HUB),
            self.pulls(nodes_hub=[pull_request(NODES_HUB)], launchers_hub=[merged]),
        )
        self.assertTrue(state.is_alone)
        self.assertEqual(state.merged, (merged_member(LAUNCHERS_HUB, merged),))

    def test_a_branch_left_at_the_head_that_merged_with_the_set_is_merged(self):
        merged = pull_request(CONTRACTS_HUB, 3, is_open=False, merged_at=MERGED_AT)
        state = merge_set.choose_set(
            SET_NAME,
            self.heads(NODES_HUB, CONTRACTS_HUB),
            self.pulls(nodes_hub=[pull_request(NODES_HUB)], contracts_hub=[merged]),
        )
        self.assertEqual(state.merged, (merged_member(CONTRACTS_HUB, merged),))
        self.assertEqual(state.left_behind, ())
        self.assertEqual([m.repository for m in state.members], [NODES_HUB])

    def test_a_pull_request_that_merged_before_the_set_opened_is_not_part_of_it(
        self,
    ):
        merged = pull_request(
            CONTRACTS_HUB, 3, is_open=False, merged_at=MERGED_BEFORE_THE_SET
        )
        state = merge_set.choose_set(
            SET_NAME,
            self.heads(NODES_HUB),
            self.pulls(nodes_hub=[pull_request(NODES_HUB)], contracts_hub=[merged]),
        )
        self.assertEqual([m.repository for m in state.members], [NODES_HUB])
        self.assertEqual(state.merged, ())
        self.assertEqual(state.left_behind, ())

    def test_a_merged_pull_request_joins_the_set_through_another_merged_one(self):
        # contracts-hub#3 was open while nodes-hub#1 is, and launchers-hub#5
        # was open while contracts-hub#3 was. peppy#7 merged before any of
        # them opened.
        def day(number):
            return datetime(2026, 10, number, 12, 0, tzinfo=UTC)

        peppy = pull_request(
            PEPPY, 7, is_open=False, created_at=day(1), merged_at=day(2)
        )
        launchers = pull_request(
            LAUNCHERS_HUB, 5, is_open=False, created_at=day(3), merged_at=day(5)
        )
        contracts = pull_request(
            CONTRACTS_HUB, 3, is_open=False, created_at=day(4), merged_at=day(7)
        )
        nodes = pull_request(NODES_HUB, 1, created_at=day(6))
        state = merge_set.choose_set(
            SET_NAME,
            self.heads(NODES_HUB),
            self.pulls(
                peppy=[peppy],
                nodes_hub=[nodes],
                launchers_hub=[launchers],
                contracts_hub=[contracts],
            ),
        )
        self.assertEqual(
            state.merged,
            (
                merged_member(LAUNCHERS_HUB, launchers),
                merged_member(CONTRACTS_HUB, contracts),
            ),
        )

    def test_a_pull_request_merged_into_another_branch_did_not_merge_with_the_set(
        self,
    ):
        merged = pull_request(
            CONTRACTS_HUB, 3, is_open=False, merged_at=MERGED_AT, base_branch="release"
        )
        state = merge_set.choose_set(
            SET_NAME,
            self.heads(NODES_HUB),
            self.pulls(nodes_hub=[pull_request(NODES_HUB)], contracts_hub=[merged]),
        )
        self.assertEqual(state.merged, ())

    def test_a_set_without_an_open_pull_request_has_no_merged_member(self):
        merged = pull_request(CONTRACTS_HUB, 3, is_open=False, merged_at=MERGED_AT)
        state = merge_set.choose_set(
            SET_NAME, self.heads(NODES_HUB), self.pulls(contracts_hub=[merged])
        )
        self.assertEqual(state.merged, ())
        self.assertEqual(state.member_of(NODES_HUB).open_pull_requests, ())

    def test_the_pull_requests_a_repository_merged_with_the_set_keep_their_order(
        self,
    ):
        first = pull_request(
            CONTRACTS_HUB,
            3,
            is_open=False,
            merged_at=MERGED_AT,
            head_commit=commit(CONTRACTS_HUB, "first"),
        )
        second = pull_request(
            CONTRACTS_HUB, 4, is_open=False, merged_at=MERGED_AT.replace(hour=9)
        )
        state = merge_set.choose_set(
            SET_NAME,
            self.heads(NODES_HUB),
            self.pulls(
                nodes_hub=[pull_request(NODES_HUB)], contracts_hub=[second, first]
            ),
        )
        self.assertEqual(state.merged, (merged_member(CONTRACTS_HUB, first, second),))
        self.assertEqual(state.merged[0].head, commit(CONTRACTS_HUB))


class Rules(unittest.TestCase):
    def rule(self, *checks, strict=False, ruleset_id=CI_RULESET):
        return {
            "type": "required_status_checks",
            "ruleset_id": ruleset_id,
            "parameters": {
                "strict_required_status_checks_policy": strict,
                "required_status_checks": [
                    {"context": context, **({"integration_id": app} if app else {})}
                    for context, app in checks
                ],
            },
        }

    def test_the_required_checks_of_every_ruleset_leave_out_the_gate(self):
        rules = merge_set.parse_branch_rules(
            [
                {"type": "deletion", "ruleset_id": 1},
                self.rule(("test", 15368), ("merge-set", 4242), ruleset_id=2),
                self.rule(("test", 15368), ("check-index", None), ruleset_id=3),
            ]
        )
        self.assertEqual(
            rules,
            BranchRules(
                {
                    RequiredCheck("test", 15368): (2, 3),
                    RequiredCheck("check-index", None): (3,),
                },
                strict=False,
                approval_rulesets=(),
            ),
        )

    def test_each_check_keeps_the_rulesets_that_require_it_once_in_order(self):
        rules = merge_set.parse_branch_rules(
            [
                self.rule(("open-code-review", 15368), ruleset_id=9),
                self.rule(("test", 15368), ruleset_id=7),
                self.rule(("test", 15368), ("test", 15368), ruleset_id=8),
                self.rule(("test", 15368), ruleset_id=7),
            ]
        )
        self.assertEqual(
            list(rules.required_checks.items()),
            [
                (RequiredCheck("open-code-review", 15368), (9,)),
                (RequiredCheck("test", 15368), (7, 8)),
            ],
        )

    def test_one_strict_ruleset_makes_the_branch_strict(self):
        rules = merge_set.parse_branch_rules(
            [self.rule(("test", 15368)), self.rule(("lint", None), strict=True)]
        )
        self.assertTrue(rules.strict)

    def test_the_rulesets_that_require_an_approval_are_kept_by_id(self):
        def pull_request_rule(ruleset_id, **parameters):
            return {
                "type": "pull_request",
                "ruleset_id": ruleset_id,
                "parameters": {
                    "required_approving_review_count": 0,
                    "require_code_owner_review": False,
                    "required_reviewers": [],
                    **parameters,
                },
            }

        rules = merge_set.parse_branch_rules(
            [
                {"type": "deletion", "ruleset_id": 1},
                pull_request_rule(2, required_approving_review_count=1),
                pull_request_rule(3),
                pull_request_rule(4, require_code_owner_review=True),
                pull_request_rule(
                    5, required_reviewers=[{"reviewer": {"id": 7, "type": "Team"}}]
                ),
                pull_request_rule(2, required_approving_review_count=2),
            ]
        )
        self.assertEqual(rules.approval_rulesets, (2, 4, 5))


class RequiredChecks(unittest.TestCase):
    def run_of(
        self,
        run_id,
        name="test",
        app_id=15368,
        status="completed",
        conclusion="success",
    ):
        return CheckRun(run_id, name, app_id, status == "completed", conclusion)

    def test_the_newest_check_run_of_the_app_decides(self):
        runs = [self.run_of(1, conclusion="failure"), self.run_of(2)]
        self.assertIs(
            merge_set.required_check_state(TEST_CHECK, runs, [], {}), CheckState.PASSED
        )
        runs = [self.run_of(2, conclusion="failure"), self.run_of(1)]
        self.assertIs(
            merge_set.required_check_state(TEST_CHECK, runs, [], {}), CheckState.FAILED
        )

    def test_a_skipped_or_neutral_check_run_passes(self):
        for conclusion in ("skipped", "neutral"):
            with self.subTest(conclusion=conclusion):
                runs = [self.run_of(1, conclusion=conclusion)]
                self.assertIs(
                    merge_set.required_check_state(TEST_CHECK, runs, [], {}),
                    CheckState.PASSED,
                )

    def test_an_unfinished_check_run_is_running(self):
        runs = [self.run_of(1, status="in_progress", conclusion=None)]
        self.assertIs(
            merge_set.required_check_state(TEST_CHECK, runs, [], {}), CheckState.RUNNING
        )

    def test_a_check_run_of_another_app_does_not_count(self):
        runs = [self.run_of(1, app_id=999)]
        self.assertIs(
            merge_set.required_check_state(TEST_CHECK, runs, [], {}), CheckState.MISSING
        )

    def test_a_commit_status_answers_a_check_no_check_run_reports(self):
        check = RequiredCheck("legacy", None)
        for state, expected in (
            ("success", CheckState.PASSED),
            ("pending", CheckState.RUNNING),
            ("error", CheckState.FAILED),
        ):
            with self.subTest(state=state):
                statuses = [CommitStatus("legacy", state, "", None, "alice")]
                self.assertIs(
                    merge_set.required_check_state(check, [], statuses, {}), expected
                )

    def test_a_check_that_names_an_app_counts_the_statuses_of_its_bot_alone(self):
        apps = {"github-actions[bot]": 15368, "peppy-merge-set[bot]": 5103051}
        for creator, expected in (
            ("github-actions[bot]", CheckState.PASSED),
            ("mallory", CheckState.MISSING),
            ("peppy-merge-set[bot]", CheckState.MISSING),
            # A bot whose App GitHub does not have.
            ("gone[bot]", CheckState.MISSING),
            (None, CheckState.MISSING),
        ):
            with self.subTest(creator=creator):
                statuses = [
                    CommitStatus("open-code-review", "success", "", None, creator)
                ]
                self.assertIs(
                    merge_set.required_check_state(OCR_CHECK, [], statuses, apps),
                    expected,
                )

    def test_the_newest_status_of_the_app_decides_over_a_newer_forged_one(self):
        apps = {"github-actions[bot]": 15368}
        statuses = [
            CommitStatus("open-code-review", "success", "forged", None, "mallory"),
            CommitStatus(
                "open-code-review", "failure", "", None, "github-actions[bot]"
            ),
            CommitStatus(
                "open-code-review", "success", "", None, "github-actions[bot]"
            ),
        ]
        self.assertIs(
            merge_set.required_check_state(OCR_CHECK, [], statuses, apps),
            CheckState.FAILED,
        )

    def test_a_check_that_names_no_app_counts_the_status_of_any_creator(self):
        check = RequiredCheck("legacy", None)
        for creator in ("mallory", "github-actions[bot]", None):
            with self.subTest(creator=creator):
                statuses = [CommitStatus("legacy", "success", "", None, creator)]
                self.assertIs(
                    merge_set.required_check_state(check, [], statuses, {}),
                    CheckState.PASSED,
                )

    def test_the_slug_of_an_app_is_read_from_the_login_of_its_bot(self):
        self.assertEqual(
            merge_set.bot_app_slug("github-actions[bot]"), "github-actions"
        )
        self.assertIsNone(merge_set.bot_app_slug("mallory"))
        self.assertIsNone(merge_set.bot_app_slug("[bot]"))

    def test_the_gate_is_the_newest_merge_set_status_of_the_bot(self):
        statuses = [
            CommitStatus("merge-set", "success", "forged", None, "someone"),
            CommitStatus("merge-set", "pending", "part of a set", "u", BOT),
            CommitStatus("merge-set", "success", "alone", None, BOT),
        ]
        self.assertEqual(
            merge_set.current_gate(statuses, BOT), Gate("pending", "part of a set", "u")
        )
        self.assertIsNone(merge_set.current_gate([], BOT))

    def test_the_review_decision(self):
        self.assertIs(
            merge_set.parse_review_decision(None), ReviewDecision.NOT_REQUIRED
        )
        self.assertIs(
            merge_set.parse_review_decision("APPROVED"), ReviewDecision.APPROVED
        )
        with self.assertRaises(MergeSetError):
            merge_set.parse_review_decision("MAYBE")


# The id of the CI workflow in the cases, and of another workflow.
CI_WORKFLOW_ID = 4
OTHER_WORKFLOW_ID = 3


def run_item(
    run_id, status="completed", conclusion="success", workflow_id=CI_WORKFLOW_ID
):
    """A workflow run as the REST API lists it."""
    return {
        "id": run_id,
        "workflow_id": workflow_id,
        "html_url": f"u{run_id}",
        "status": status,
        "conclusion": conclusion,
    }


class CiRuns(unittest.TestCase):
    def latest(self, *runs):
        return merge_set.latest_ci_run(runs, frozenset({CI_WORKFLOW_ID}))

    def test_the_newest_run_of_the_head_decides(self):
        latest = self.latest(
            run_item(7, status="in_progress", conclusion=None),
            run_item(5, conclusion="failure"),
        )
        self.assertEqual(latest, merge_set.CiRun("u7", CheckState.RUNNING))

    def test_the_runs_of_other_workflows_do_not_count(self):
        latest = self.latest(
            run_item(5, conclusion="failure"),
            run_item(9, workflow_id=OTHER_WORKFLOW_ID),
        )
        self.assertEqual(latest, merge_set.CiRun("u5", CheckState.FAILED))

    def test_a_head_the_ci_has_not_started_on_has_no_ci_run(self):
        self.assertIsNone(self.latest())
        self.assertIsNone(self.latest(run_item(9, workflow_id=OTHER_WORKFLOW_ID)))

    def test_the_state_of_a_ci_run(self):
        cases = [
            *(
                (status, None, CheckState.RUNNING)
                for status in (
                    "requested",
                    "queued",
                    "pending",
                    "waiting",
                    "in_progress",
                )
            ),
            *(
                ("completed", conclusion, CheckState.PASSED)
                for conclusion in ("success", "neutral", "skipped")
            ),
            *(
                ("completed", conclusion, CheckState.FAILED)
                for conclusion in (
                    "failure",
                    "cancelled",
                    "timed_out",
                    "startup_failure",
                    "action_required",
                    "stale",
                )
            ),
        ]
        for status, conclusion, expected in cases:
            with self.subTest(status=status, conclusion=conclusion):
                run = run_item(1, status=status, conclusion=conclusion)
                self.assertIs(self.latest(run).state, expected)

    def test_the_ci_workflows_are_found_by_their_own_name(self):
        # A branch can add a second workflow of the name, which the
        # workflow_run trigger names too.
        workflows = [
            {"id": OTHER_WORKFLOW_ID, "name": "Merge set events"},
            {"id": CI_WORKFLOW_ID, "name": merge_set.CI_WORKFLOW},
            {"id": 5, "name": merge_set.CI_WORKFLOW},
        ]
        self.assertEqual(
            merge_set.ci_workflow_ids(NODES_HUB, workflows),
            frozenset({CI_WORKFLOW_ID, 5}),
        )

    def test_a_repository_without_a_ci_workflow_is_refused(self):
        workflows = [{"id": OTHER_WORKFLOW_ID, "name": "Merge set events"}]
        with self.assertRaises(MergeSetError) as refusal:
            merge_set.ci_workflow_ids(NODES_HUB, workflows)
        self.assertEqual(
            str(refusal.exception),
            "nodes-hub has no workflow named Tests: the merge-set bot reads the CI "
            "of a pull request from it",
        )


class SetRecords(unittest.TestCase):
    def test_a_record_of_a_dev_build_names_the_peppy_branch(self):
        text = set_record_text(
            {"nodes-hub": {"ref": "checkout", "commit": commit(NODES_HUB)}},
            peppy={
                "build": "dev-build",
                "version": "peppy dev-aaaaaaaaaaaa",
                "source": "https://github.com/Peppy-bot/peppy/actions/runs/7",
                "ref": SET_NAME,
                "commit": commit(PEPPY),
            },
        )
        tested = merge_set.parse_tested_set(text)
        self.assertEqual(tested.peppy, TestedRef(SET_NAME, commit(PEPPY)))
        self.assertEqual(
            tested.hubs["nodes-hub"], TestedRef("checkout", commit(NODES_HUB))
        )

    def test_a_record_of_any_other_peppy_names_none(self):
        tested = merge_set.parse_tested_set(set_record_text({}))
        self.assertIsNone(tested.peppy)
        self.assertIsNone(tested.honez)

    def dev_build(self, **honez):
        return {
            "build": "dev-build",
            "version": "peppy dev-aaaaaaaaaaaa",
            "source": "https://github.com/Peppy-bot/peppy/actions/runs/7",
            "ref": SET_NAME,
            "commit": commit(PEPPY),
            **honez,
        }

    def test_a_record_of_a_dev_build_names_the_honez_it_was_built_with(self):
        built_with = {"ref": SET_NAME, "commit": commit(HONEZ)}
        tested = merge_set.parse_tested_set(
            set_record_text({}, peppy=self.dev_build(honez=built_with))
        )
        self.assertEqual(tested.honez, TestedRef(SET_NAME, commit(HONEZ)))

    def test_a_record_of_a_dev_build_whose_run_recorded_no_honez_names_none(self):
        # The record of a job that ran an action from before the honez record
        # has no `honez`, and the record of a build whose run uploaded no
        # honez record has a null one.
        for peppy in (self.dev_build(), self.dev_build(honez=None)):
            with self.subTest(peppy=peppy):
                tested = merge_set.parse_tested_set(set_record_text({}, peppy=peppy))
                self.assertIsNone(tested.honez)

    def test_a_record_that_names_honez_without_a_commit_is_refused(self):
        for honez in ("main", {"ref": SET_NAME}, {"ref": SET_NAME, "commit": "short"}):
            with self.subTest(honez=honez), self.assertRaises(MergeSetError):
                merge_set.parse_tested_set(
                    set_record_text({}, peppy=self.dev_build(honez=honez))
                )

    def test_the_honez_record_of_a_run_of_peppy_names_honez_alone(self):
        record = resolve.HonezRecord(
            resolve.HonezSource(SET_NAME, commit(HONEZ)), commit(HONEZ)
        )
        bundle = record_bundle(
            json.dumps(resolve.honez_record_document(record)),
            name=resolve.HONEZ_RECORD_FILE,
        )
        self.assertEqual(
            merge_set.PEPPY_RUN_RECORDS.tested_set(bundle),
            tested_set(honez=TestedRef(SET_NAME, commit(HONEZ))),
        )

    def test_the_set_record_of_a_hub_job_is_read_from_its_artifact(self):
        text = set_record_text(
            {"nodes-hub": {"ref": "checkout", "commit": commit(NODES_HUB)}}
        )
        self.assertEqual(
            merge_set.HUB_RUN_RECORDS.tested_set(record_bundle(text)),
            tested_set(hubs={"nodes-hub": TestedRef("checkout", commit(NODES_HUB))}),
        )

    def test_the_runs_of_peppy_and_of_the_hubs_alone_have_records(self):
        for repository in merge_set.REPOSITORIES:
            with self.subTest(repository=repository.name):
                records = merge_set.run_records_of(repository)
                if repository.hub is not None:
                    self.assertIs(records, merge_set.HUB_RUN_RECORDS)
                elif repository is PEPPY:
                    self.assertIs(records, merge_set.PEPPY_RUN_RECORDS)
                else:
                    self.assertIsNone(records)

    def test_the_first_job_of_a_run_of_peppy_finds_the_honez_record_of_its_check_run(
        self,
    ):
        artifacts = [
            merge_set.Artifact("peppy-ci-honez-100", False, "u100"),
            merge_set.Artifact("peppy-ci-honez-200", False, "u200"),
            merge_set.Artifact("peppy-dev-x86_64-unknown-linux-gnu", False, "u"),
        ]
        # Job 200 ran `changes` again in a later attempt.
        jobs = [{"id": 200, "name": "changes"}, {"id": 300, "name": "lint"}]
        self.assertEqual(
            merge_set.recorded_jobs(
                jobs, artifacts, merge_set.PEPPY_RUN_RECORDS.artifact_name
            ),
            [("changes", artifacts[1])],
        )

    def test_a_malformed_record_is_refused(self):
        for text in (
            "not json",
            json.dumps({"hubs": {}}),
            set_record_text({"nodes-hub": {"ref": "main", "commit": "short"}}),
            set_record_text({"nodes-hub": "main"}),
        ):
            with self.subTest(text=text), self.assertRaises(MergeSetError):
                merge_set.parse_tested_set(text)

    def test_the_record_is_read_from_the_artifact_zip(self):
        self.assertEqual(merge_set.set_record_of_bundle(record_bundle("{}")), "{}")
        with self.assertRaises(MergeSetError):
            merge_set.set_record_of_bundle(record_bundle("{}", name="other.json"))

    def test_the_latest_run_of_each_workflow_counts(self):
        runs = [
            {"id": 5, "workflow_id": 1},
            {"id": 9, "workflow_id": 2},
            {"id": 7, "workflow_id": 1},
        ]
        self.assertEqual(
            [run["id"] for run in merge_set.latest_run_of_each_workflow(runs)], [7, 9]
        )

    def test_each_latest_job_finds_the_record_named_after_its_check_run(self):
        artifacts = [
            merge_set.Artifact("hub-ci-set-100", False, "u100"),
            merge_set.Artifact("hub-ci-set-200", True, "u200"),
            merge_set.Artifact("peppy-dev-x86_64-unknown-linux-gnu", False, "u"),
        ]
        # Job 300 re-ran job 100 in a later attempt: only the latest job ids
        # are listed, so the record of the first attempt no longer counts.
        jobs = [{"id": 200, "name": "check-index"}, {"id": 300, "name": "discover"}]
        self.assertEqual(
            merge_set.recorded_jobs(jobs, artifacts, resolve.set_record_artifact_name),
            [("check-index", artifacts[1])],
        )


class Freshness(unittest.TestCase):
    def state(self):
        return set_state(
            member(PEPPY, pull_request(PEPPY)),
            member(NODES_HUB, pull_request(NODES_HUB)),
            member(CONTRACTS_HUB, pull_request(CONTRACTS_HUB)),
        )

    def fresh_record(self):
        return tested_set(
            hubs={
                "nodes-hub": TestedRef("checkout", commit(NODES_HUB)),
                "contracts-hub": TestedRef(SET_NAME, commit(CONTRACTS_HUB)),
                "launchers-hub": TestedRef("main", commit(LAUNCHERS_HUB, "main")),
            },
            peppy=TestedRef(SET_NAME, commit(PEPPY)),
        )

    def stale_of(self, tested):
        run = recorded_run(NODES_HUB, records=[JobRecord("check-index", tested)])
        return merge_set.stale_jobs(
            self.state(), [run], no_clean_base_merge, holds_nothing
        )

    def test_a_job_that_ran_with_every_head_of_the_set_is_fresh(self):
        self.assertEqual(self.stale_of(self.fresh_record()), [])

    def test_a_job_that_ran_with_an_older_commit_of_a_branch_is_stale(self):
        tested = self.fresh_record()
        old = TestedRef(SET_NAME, commit(CONTRACTS_HUB, "old"))
        stale = self.stale_of(
            replace(tested, hubs={**tested.hubs, "contracts-hub": old})
        )
        self.assertEqual(len(stale), 1)
        self.assertEqual(
            stale[0].mismatches,
            (merge_set.Mismatch(CONTRACTS_HUB, old, commit(CONTRACTS_HUB), False),),
        )

    def test_a_job_that_ran_a_commit_its_head_merges_its_base_into_is_fresh(self):
        tested = self.fresh_record()
        old = TestedRef(SET_NAME, commit(CONTRACTS_HUB, "old"))
        run = recorded_run(
            NODES_HUB,
            records=[
                JobRecord(
                    "check-index",
                    replace(tested, hubs={**tested.hubs, "contracts-hub": old}),
                )
            ],
        )
        asked = []

        def is_clean_base_merge(mismatch):
            asked.append(mismatch)
            return True

        self.assertEqual(
            merge_set.stale_jobs(
                self.state(), [run], is_clean_base_merge, holds_nothing
            ),
            [],
        )
        # Only the branch that moved since the job ran is checked.
        self.assertEqual(
            asked,
            [merge_set.Mismatch(CONTRACTS_HUB, old, commit(CONTRACTS_HUB), False)],
        )

    def test_a_job_that_ran_before_the_branch_existed_is_stale(self):
        tested = self.fresh_record()
        at_main = TestedRef("main", commit(CONTRACTS_HUB, "main"))
        stale = self.stale_of(
            replace(tested, hubs={**tested.hubs, "contracts-hub": at_main})
        )
        self.assertEqual(stale[0].mismatches[0].tested, at_main)

    def test_a_job_that_ran_main_at_the_commit_of_the_branch_is_fresh(self):
        # A branch made from main that has no commit of its own yet.
        tested = self.fresh_record()
        at_main = TestedRef("main", commit(CONTRACTS_HUB))
        self.assertEqual(
            self.stale_of(
                replace(tested, hubs={**tested.hubs, "contracts-hub": at_main})
            ),
            [],
        )

    def test_a_job_that_ran_an_older_peppy_dev_build_is_stale(self):
        tested = replace(
            self.fresh_record(), peppy=TestedRef("dev", commit(PEPPY, "dev"))
        )
        stale = self.stale_of(tested)
        self.assertEqual(stale[0].mismatches[0].repository, PEPPY)

    def test_a_repository_the_job_did_not_read_does_not_make_it_stale(self):
        state = set_state(
            member(NODES_HUB, pull_request(NODES_HUB)),
            member(PRIVATE_NODES_HUB, pull_request(PRIVATE_NODES_HUB)),
        )
        tested = tested_set(
            hubs={"nodes-hub": TestedRef("checkout", commit(NODES_HUB))}
        )
        run = recorded_run(NODES_HUB, records=[JobRecord("check-index", tested)])
        self.assertEqual(
            merge_set.stale_jobs(state, [run], no_clean_base_merge, holds_nothing), []
        )

    def test_the_libs_and_platform_branches_of_the_set_make_no_job_stale(self):
        # No job reads them, so their heads are in no set record.
        state = set_state(
            *self.state().members,
            member(PUBLIC_PEPPY_LIBS, pull_request(PUBLIC_PEPPY_LIBS)),
            member(PLATFORM, pull_request(PLATFORM)),
        )
        run = recorded_run(
            NODES_HUB, records=[JobRecord("check-index", self.fresh_record())]
        )
        self.assertEqual(
            merge_set.stale_jobs(state, [run], no_clean_base_merge, holds_nothing), []
        )
        for repository in (PUBLIC_PEPPY_LIBS, PLATFORM):
            with self.subTest(repository=repository.name):
                self.assertIsNone(
                    merge_set.tested_ref_of(self.fresh_record(), repository, SET_NAME)
                )

    def test_an_expired_record_is_stale(self):
        stale = self.stale_of(None)
        self.assertTrue(stale[0].record_expired)
        self.assertIn(
            "expired set record", merge_set.stale_job_text("nodes-hub#1", stale[0])
        )

    def test_each_stale_run_is_named_once(self):
        tested = replace(
            self.fresh_record(), peppy=TestedRef("dev", commit(PEPPY, "dev"))
        )
        run = recorded_run(
            NODES_HUB,
            records=[JobRecord("check-index", tested), JobRecord("discover", tested)],
        )
        nodes = pull_request(NODES_HUB)
        reports = {
            nodes.label: report(
                nodes,
                stale=tuple(
                    merge_set.stale_jobs(
                        self.state(), [run], no_clean_base_merge, holds_nothing
                    )
                ),
            )
        }
        self.assertEqual(merge_set.stale_runs(reports), [run])


class FreshnessOfMergedBranches(unittest.TestCase):
    """nodes-hub#1 is open, and launchers-hub#132 merged before the rest of
    the set. Its branch is gone, so a job that reads it reads `main`."""

    def setUp(self):
        self.merged = pull_request(
            LAUNCHERS_HUB, 132, is_open=False, merged_at=MERGED_AT
        )
        self.state = set_state(
            member(NODES_HUB, pull_request(NODES_HUB)),
            member(CONTRACTS_HUB, pull_request(CONTRACTS_HUB)),
            merged=(merged_member(LAUNCHERS_HUB, self.merged),),
        )
        # The (repository name, commit, ancestor) triples where the commit
        # holds the ancestor, and the triples the bot asked about.
        self.held = set()
        self.asked = []

    def holds(self, repository, commit, ancestor):
        self.asked.append((repository.name, commit, ancestor))
        return (repository.name, commit, ancestor) in self.held

    def stale_of(self, hubs, is_clean_base_merge=no_clean_base_merge):
        tested = tested_set(
            hubs={
                "nodes-hub": TestedRef("checkout", commit(NODES_HUB)),
                "contracts-hub": TestedRef(SET_NAME, commit(CONTRACTS_HUB)),
                **hubs,
            }
        )
        run = recorded_run(NODES_HUB, records=[JobRecord("check-index", tested)])
        return merge_set.stale_jobs(self.state, [run], is_clean_base_merge, self.holds)

    def test_a_job_that_ran_the_head_that_merged_is_fresh(self):
        at_head = TestedRef(SET_NAME, self.merged.head_commit)
        self.assertEqual(self.stale_of({"launchers-hub": at_head}), [])
        self.assertEqual(self.asked, [])

    def test_a_job_that_ran_an_older_commit_of_the_merged_branch_is_stale(self):
        old = TestedRef(SET_NAME, commit(LAUNCHERS_HUB, "old"))
        (stale,) = self.stale_of({"launchers-hub": old})
        self.assertEqual(
            stale.mismatches,
            (merge_set.Mismatch(LAUNCHERS_HUB, old, self.merged.head_commit, True),),
        )
        self.assertEqual(self.asked, [])
        self.assertIn(
            f"ran with launchers-hub at `{SET_NAME}` `{old.commit[:7]}`, and its "
            f"branch of the set merged at `{self.merged.head_commit[:7]}`: re-run it.",
            merge_set.stale_job_text("nodes-hub#1", stale),
        )

    def test_a_job_that_ran_main_after_the_merge_is_fresh(self):
        after = TestedRef("main", commit(LAUNCHERS_HUB, "main"))
        self.held.add(("launchers-hub", after.commit, self.merged.head_commit))
        self.assertEqual(self.stale_of({"launchers-hub": after}), [])
        self.assertEqual(
            self.asked, [("launchers-hub", after.commit, self.merged.head_commit)]
        )

    def test_a_job_that_ran_main_before_the_merge_is_stale(self):
        before = TestedRef("main", commit(LAUNCHERS_HUB, "main"))
        (stale,) = self.stale_of({"launchers-hub": before})
        self.assertEqual(stale.mismatches[0].tested, before)

    def test_only_main_is_read_in_place_of_the_merged_branch(self):
        other = TestedRef("release", commit(LAUNCHERS_HUB, "release"))
        self.held.add(("launchers-hub", other.commit, self.merged.head_commit))
        self.assertEqual(len(self.stale_of({"launchers-hub": other})), 1)
        self.assertEqual(self.asked, [])

    def test_a_head_that_merged_its_base_alone_since_the_job_ran_is_fresh(self):
        old = TestedRef(SET_NAME, commit(LAUNCHERS_HUB, "old"))
        self.assertEqual(
            self.stale_of(
                {"launchers-hub": old}, is_clean_base_merge=lambda mismatch: True
            ),
            [],
        )

    def test_a_branch_that_did_not_merge_is_never_read_as_main(self):
        # contracts-hub#1 is open: a job that ran main ran without it, even
        # at a commit that holds its head.
        at_main = TestedRef("main", commit(CONTRACTS_HUB, "main"))
        self.held.add(("contracts-hub", at_main.commit, commit(CONTRACTS_HUB)))
        (stale,) = self.stale_of({"contracts-hub": at_main})
        self.assertFalse(stale.mismatches[0].merged)
        self.assertEqual(self.asked, [])


class FreshnessOfDepartedBranches(unittest.TestCase):
    """nodes-hub#1 and contracts-hub#1 are open. launchers-hub and peppy are
    neither members nor merged members of the set: a pull request from their
    branch of the set closed without a merge, and the branch was deleted."""

    def setUp(self):
        self.state = set_state(
            member(NODES_HUB, pull_request(NODES_HUB)),
            member(CONTRACTS_HUB, pull_request(CONTRACTS_HUB)),
        )

    def stale_of(self, hubs=None, peppy=None):
        tested = tested_set(
            hubs={
                "nodes-hub": TestedRef("checkout", commit(NODES_HUB)),
                "contracts-hub": TestedRef(SET_NAME, commit(CONTRACTS_HUB)),
                **(hubs or {}),
            },
            peppy=peppy,
        )
        run = recorded_run(NODES_HUB, records=[JobRecord("check-index", tested)])
        return merge_set.stale_jobs(
            self.state, [run], no_clean_base_merge, holds_nothing
        )

    def test_a_job_that_ran_a_hub_branch_that_left_the_set_is_stale(self):
        departed = TestedRef(SET_NAME, commit(LAUNCHERS_HUB))
        (stale,) = self.stale_of({"launchers-hub": departed})
        self.assertEqual(stale.mismatches, ())
        self.assertEqual(
            stale.departed, (merge_set.DepartedBranch(LAUNCHERS_HUB, departed),)
        )
        self.assertFalse(stale.record_expired)
        self.assertEqual(
            merge_set.stale_job_text("nodes-hub#1", stale),
            f"The job `check-index` of [Tests #10]({run_url(NODES_HUB, 10)}) of "
            f"nodes-hub#1 ran with launchers-hub at `{SET_NAME}` "
            f"`{departed.commit[:7]}`, whose branch is no longer in the set: "
            "re-run it.",
        )

    def test_a_job_that_ran_the_peppy_dev_build_of_a_departed_branch_is_stale(self):
        departed = TestedRef(SET_NAME, commit(PEPPY))
        (stale,) = self.stale_of(peppy=departed)
        self.assertEqual(stale.departed, (merge_set.DepartedBranch(PEPPY, departed),))
        self.assertIn(
            f"ran with peppy at `{SET_NAME}` `{departed.commit[:7]}`, whose branch "
            "is no longer in the set: re-run it.",
            merge_set.stale_job_text("nodes-hub#1", stale),
        )

    def test_a_job_that_ran_the_base_of_a_repository_with_no_branch_is_fresh(self):
        self.assertEqual(
            self.stale_of(
                {"launchers-hub": TestedRef("main", commit(LAUNCHERS_HUB, "main"))},
                peppy=TestedRef("dev", commit(PEPPY, "dev")),
            ),
            [],
        )

    def test_a_branch_left_behind_by_an_earlier_set_makes_no_job_stale(self):
        self.state = replace(self.state, left_behind=(PEPPY, LAUNCHERS_HUB))
        self.assertEqual(
            self.stale_of(
                {"launchers-hub": TestedRef(SET_NAME, commit(LAUNCHERS_HUB))},
                peppy=TestedRef(SET_NAME, commit(PEPPY)),
            ),
            [],
        )

    def test_a_job_names_a_moved_branch_and_a_departed_branch_together(self):
        old = TestedRef(SET_NAME, commit(CONTRACTS_HUB, "old"))
        departed = TestedRef(SET_NAME, commit(LAUNCHERS_HUB))
        (stale,) = self.stale_of({"contracts-hub": old, "launchers-hub": departed})
        self.assertIn(
            f"ran with contracts-hub at `{SET_NAME}` `{old.commit[:7]}`, and its "
            f"branch of the set is now at `{commit(CONTRACTS_HUB)[:7]}`; "
            f"launchers-hub at `{SET_NAME}` `{departed.commit[:7]}`, whose branch "
            "is no longer in the set: re-run it.",
            merge_set.stale_job_text("nodes-hub#1", stale),
        )

    def test_the_departed_branches_follow_the_order_of_the_repositories(self):
        departed_hub = TestedRef(SET_NAME, commit(LAUNCHERS_HUB))
        departed_peppy = TestedRef(SET_NAME, commit(PEPPY))
        (stale,) = self.stale_of({"launchers-hub": departed_hub}, peppy=departed_peppy)
        self.assertEqual(
            stale.departed,
            (
                merge_set.DepartedBranch(PEPPY, departed_peppy),
                merge_set.DepartedBranch(LAUNCHERS_HUB, departed_hub),
            ),
        )


LOCKED_HONEZ = TestedRef(resolve.LOCKED_HONEZ_REF, commit(HONEZ, "locked"))


class FreshnessOfHonez(unittest.TestCase):
    """honez#1, peppy#1 and nodes-hub#1 are open. Each job of a run of peppy
    builds with the honez that the first job of the run recorded, and a hub
    job reads honez through the dev build of peppy's branch of the set."""

    def setUp(self):
        self.state = set_state(
            member(HONEZ, pull_request(HONEZ)),
            member(PEPPY, pull_request(PEPPY)),
            member(NODES_HUB, pull_request(NODES_HUB)),
        )
        self.at_head = TestedRef(SET_NAME, commit(HONEZ))
        self.old = TestedRef(SET_NAME, commit(HONEZ, "old"))

    def stale_of_peppy(self, honez, is_clean_base_merge=no_clean_base_merge):
        run = recorded_run(
            PEPPY, records=[JobRecord("changes", tested_set(honez=honez))]
        )
        return merge_set.stale_jobs(
            self.state, [run], is_clean_base_merge, holds_nothing
        )

    def stale_of_the_hub(self, honez, peppy=None, state=None):
        tested = tested_set(
            hubs={"nodes-hub": TestedRef("checkout", commit(NODES_HUB))},
            peppy=peppy or TestedRef(SET_NAME, commit(PEPPY)),
            honez=honez,
        )
        run = recorded_run(NODES_HUB, records=[JobRecord("check-index", tested)])
        return merge_set.stale_jobs(
            state or self.state, [run], no_clean_base_merge, holds_nothing
        )

    def test_a_run_of_peppy_that_built_with_the_head_of_honez_is_fresh(self):
        self.assertEqual(self.stale_of_peppy(self.at_head), [])

    def test_a_new_commit_of_honez_makes_the_run_of_peppy_stale(self):
        (stale,) = self.stale_of_peppy(self.old)
        self.assertEqual(
            stale.mismatches,
            (merge_set.Mismatch(HONEZ, self.old, commit(HONEZ), False),),
        )
        self.assertEqual(
            merge_set.stale_job_text("peppy#1", stale),
            f"The job `changes` of [Tests #10]({run_url(PEPPY, 10)}) of peppy#1 ran "
            f"with honez at `{SET_NAME}` `{self.old.commit[:7]}`, and its branch of "
            f"the set is now at `{commit(HONEZ)[:7]}`: re-run it.",
        )

    def test_a_run_of_peppy_from_before_the_branch_of_honez_is_stale(self):
        # It built with the commit of the lockfiles: honez had no branch of
        # the set yet.
        (stale,) = self.stale_of_peppy(LOCKED_HONEZ)
        self.assertEqual(stale.mismatches[0].tested, LOCKED_HONEZ)
        self.assertIn(
            f"ran with honez at `Cargo.lock` `{LOCKED_HONEZ.commit[:7]}`",
            merge_set.stale_job_text("peppy#1", stale),
        )

    def test_a_clean_merge_of_main_into_the_branch_of_honez_makes_the_run_stale(
        self,
    ):
        # A hub job takes no dev build whose run chose its honez before
        # honez's branch moved, whatever the move: the bot offers the re-run
        # that builds peppy again.
        asked = []

        def is_clean_base_merge(mismatch):
            asked.append(mismatch)
            return True

        (stale,) = self.stale_of_peppy(self.old, is_clean_base_merge)
        self.assertEqual(
            stale.mismatches,
            (merge_set.Mismatch(HONEZ, self.old, commit(HONEZ), False),),
        )
        self.assertEqual(asked, [])

    def test_a_clean_merge_of_its_base_still_keeps_a_hub_branch_current(self):
        state = set_state(
            *self.state.members, member(CONTRACTS_HUB, pull_request(CONTRACTS_HUB))
        )
        old_hub = TestedRef(SET_NAME, commit(CONTRACTS_HUB, "old"))
        tested = tested_set(
            hubs={
                "nodes-hub": TestedRef("checkout", commit(NODES_HUB)),
                "contracts-hub": old_hub,
            },
            peppy=TestedRef(SET_NAME, commit(PEPPY)),
            honez=self.old,
        )
        run = recorded_run(NODES_HUB, records=[JobRecord("check-index", tested)])
        (stale,) = merge_set.stale_jobs(
            state, [run], lambda mismatch: True, holds_nothing
        )
        self.assertEqual(
            [mismatch.repository for mismatch in stale.mismatches], [HONEZ]
        )

    def test_a_hub_job_that_ran_the_build_of_the_head_of_honez_is_fresh(self):
        self.assertEqual(self.stale_of_the_hub(self.at_head), [])

    def test_a_new_commit_of_honez_makes_the_hub_job_of_its_build_stale(self):
        (stale,) = self.stale_of_the_hub(self.old)
        self.assertEqual(
            stale.mismatches,
            (merge_set.Mismatch(HONEZ, self.old, commit(HONEZ), False),),
        )

    def test_a_hub_job_that_ran_the_build_of_dev_reads_no_branch_of_honez(self):
        # peppy has no branch of the set: the job ran the dev build of `dev`,
        # built with the commit of the lockfiles, which no branch of honez
        # changes.
        state = set_state(
            member(HONEZ, pull_request(HONEZ)),
            member(NODES_HUB, pull_request(NODES_HUB)),
        )
        at_dev = TestedRef("dev", commit(PEPPY, "dev"))
        self.assertEqual(
            self.stale_of_the_hub(LOCKED_HONEZ, peppy=at_dev, state=state), []
        )
        self.assertIsNone(
            merge_set.tested_ref_of(
                tested_set(peppy=at_dev, honez=LOCKED_HONEZ), HONEZ, SET_NAME
            )
        )

    def test_a_hub_job_whose_build_names_no_honez_is_not_stale_for_it(self):
        self.assertEqual(self.stale_of_the_hub(None), [])

    def test_a_job_of_honez_reads_no_branch_of_the_set(self):
        self.assertIsNone(merge_set.run_records_of(HONEZ))


class FreshnessOfMergedHonez(unittest.TestCase):
    """peppy#1 and nodes-hub#1 are open, and honez#4 merged before them, as
    the bot merges it. Its branch is gone, so a run of peppy that starts now
    builds with the head that merged, or with the commit of its lockfiles."""

    def setUp(self):
        self.merged = pull_request(HONEZ, 4, is_open=False, merged_at=MERGED_AT)
        self.state = set_state(
            member(PEPPY, pull_request(PEPPY)),
            member(NODES_HUB, pull_request(NODES_HUB)),
            merged=(merged_member(HONEZ, self.merged),),
        )
        self.held = set()
        self.asked = []

    def holds(self, repository, commit, ancestor):
        self.asked.append((repository.name, commit, ancestor))
        return (repository.name, commit, ancestor) in self.held

    def stale_of_peppy(self, honez):
        run = recorded_run(
            PEPPY, records=[JobRecord("changes", tested_set(honez=honez))]
        )
        return merge_set.stale_jobs(self.state, [run], no_clean_base_merge, self.holds)

    def test_a_run_that_built_with_the_head_that_merged_is_fresh(self):
        at_head = TestedRef(SET_NAME, self.merged.head_commit)
        self.assertEqual(self.stale_of_peppy(at_head), [])
        self.assertEqual(self.asked, [])

    def test_a_hub_job_that_ran_the_build_of_the_head_that_merged_is_fresh(self):
        tested = tested_set(
            hubs={"nodes-hub": TestedRef("checkout", commit(NODES_HUB))},
            peppy=TestedRef(SET_NAME, commit(PEPPY)),
            honez=TestedRef(SET_NAME, self.merged.head_commit),
        )
        run = recorded_run(NODES_HUB, records=[JobRecord("check-index", tested)])
        self.assertEqual(
            merge_set.stale_jobs(self.state, [run], no_clean_base_merge, self.holds),
            [],
        )

    def test_a_run_that_built_with_a_locked_commit_that_holds_the_merge_is_fresh(
        self,
    ):
        self.held.add(("honez", LOCKED_HONEZ.commit, self.merged.head_commit))
        self.assertEqual(self.stale_of_peppy(LOCKED_HONEZ), [])
        self.assertEqual(
            self.asked, [("honez", LOCKED_HONEZ.commit, self.merged.head_commit)]
        )

    def test_a_run_that_built_with_a_locked_commit_from_before_the_merge_is_stale(
        self,
    ):
        (stale,) = self.stale_of_peppy(LOCKED_HONEZ)
        self.assertEqual(
            stale.mismatches,
            (merge_set.Mismatch(HONEZ, LOCKED_HONEZ, self.merged.head_commit, True),),
        )

    def test_only_the_lockfiles_are_read_in_place_of_the_merged_branch_of_honez(
        self,
    ):
        at_main = TestedRef("main", commit(HONEZ, "main"))
        self.held.add(("honez", at_main.commit, self.merged.head_commit))
        self.assertEqual(len(self.stale_of_peppy(at_main)), 1)
        self.assertEqual(self.asked, [])

    def test_the_hubs_and_peppy_are_read_at_their_integration_branch(self):
        self.assertEqual(
            merge_set.ref_read_after_a_merge(HONEZ), resolve.LOCKED_HONEZ_REF
        )
        self.assertEqual(merge_set.ref_read_after_a_merge(PEPPY), "dev")
        self.assertEqual(merge_set.ref_read_after_a_merge(NODES_HUB), "main")


class FreshnessOfDepartedHonez(unittest.TestCase):
    """peppy#1 and nodes-hub#1 are open. The pull request of honez closed
    without a merge, and its branch was deleted."""

    def setUp(self):
        self.state = set_state(
            member(PEPPY, pull_request(PEPPY)),
            member(NODES_HUB, pull_request(NODES_HUB)),
        )

    def stale_of_peppy(self, honez):
        run = recorded_run(
            PEPPY, records=[JobRecord("changes", tested_set(honez=honez))]
        )
        return merge_set.stale_jobs(
            self.state, [run], no_clean_base_merge, holds_nothing
        )

    def test_a_run_that_built_with_the_departed_branch_of_honez_is_stale(self):
        departed = TestedRef(SET_NAME, commit(HONEZ))
        (stale,) = self.stale_of_peppy(departed)
        self.assertEqual(stale.departed, (merge_set.DepartedBranch(HONEZ, departed),))
        self.assertIn(
            f"ran with honez at `{SET_NAME}` `{departed.commit[:7]}`, whose branch "
            "is no longer in the set: re-run it.",
            merge_set.stale_job_text("peppy#1", stale),
        )

    def test_a_run_that_built_with_the_locked_commit_is_fresh(self):
        self.assertEqual(self.stale_of_peppy(LOCKED_HONEZ), [])

    def test_a_branch_of_honez_left_behind_by_an_earlier_set_makes_no_run_stale(
        self,
    ):
        self.state = replace(self.state, left_behind=(HONEZ,))
        self.assertEqual(self.stale_of_peppy(LOCKED_HONEZ), [])


class Blockers(unittest.TestCase):
    def two_member_state(self, nodes=None):
        return set_state(
            member(PEPPY, pull_request(PEPPY)),
            member(NODES_HUB, nodes or pull_request(NODES_HUB)),
        )

    def reports(self, nodes_report):
        peppy = pull_request(PEPPY)
        return {
            peppy.label: report(peppy),
            nodes_report.pull_request.label: nodes_report,
        }

    def test_a_set_ready_to_merge_has_no_blocker(self):
        state = self.two_member_state()
        self.assertEqual(
            blocker_texts(state, self.reports(report(pull_request(NODES_HUB)))), []
        )

    def test_each_reason_a_pull_request_cannot_merge(self):
        stale = merge_set.StaleJob(
            recorded_run(NODES_HUB),
            "check-index",
            (
                merge_set.Mismatch(
                    PEPPY,
                    TestedRef(SET_NAME, commit(PEPPY, "old")),
                    commit(PEPPY),
                    False,
                ),
            ),
            (),
            record_expired=False,
        )
        cases = [
            (
                {"pull_request": pull_request(NODES_HUB, base_branch="dev")},
                "targets `dev`: retarget it onto `main`",
            ),
            ({"pull_request": pull_request(NODES_HUB, draft=True)}, "is a draft"),
            ({"mergeable": False}, "has conflicts with `main`"),
            ({"mergeable": None}, "has not yet computed"),
            ({"behind": True}, "is behind `main`"),
            ({"review": ReviewDecision.REVIEW_REQUIRED}, "needs an approving review"),
            ({"review": ReviewDecision.CHANGES_REQUESTED}, "requested changes"),
            (
                {"checks": ((TEST_CHECK, CheckState.FAILED),)},
                "`test` of nodes-hub#1 failed",
            ),
            (
                {"checks": ((TEST_CHECK, CheckState.RUNNING),)},
                "`test` of nodes-hub#1 is running",
            ),
            ({"checks": ((TEST_CHECK, CheckState.MISSING),)}, "has not reported yet"),
            ({"stale": (stale,)}, "ran with peppy at `feat/gripper-force`"),
        ]
        for changes, expected in cases:
            with self.subTest(expected=expected):
                nodes_report = report(
                    changes.get("pull_request", pull_request(NODES_HUB)),
                    **{
                        key: value
                        for key, value in changes.items()
                        if key != "pull_request"
                    },
                )
                texts = blocker_texts(
                    self.two_member_state(nodes_report.pull_request),
                    self.reports(nodes_report),
                )
                self.assertEqual(len(texts), 1, texts)
                self.assertIn(expected, texts[0])

    def test_only_a_missing_approval_is_waived_for_an_admin(self):
        unapproved = report(
            pull_request(NODES_HUB), review=ReviewDecision.REVIEW_REQUIRED
        )
        (missing,) = merge_set.set_blockers(
            self.two_member_state(), self.reports(unapproved)
        )
        self.assertTrue(missing.waived_for_admins)
        self.assertEqual(merge_set.blockers_for([missing], admin=True), [])
        self.assertEqual(merge_set.blockers_for([missing], admin=False), [missing])
        refused = report(
            pull_request(NODES_HUB), review=ReviewDecision.CHANGES_REQUESTED
        )
        (changes,) = merge_set.set_blockers(
            self.two_member_state(), self.reports(refused)
        )
        self.assertFalse(changes.waived_for_admins)
        self.assertEqual(merge_set.blockers_for([changes], admin=True), [changes])

    def test_a_check_that_only_bypassed_rulesets_require_is_waived_for_an_admin(self):
        for state in (CheckState.FAILED, CheckState.RUNNING, CheckState.MISSING):
            with self.subTest(state=state):
                waivable = report(
                    pull_request(NODES_HUB),
                    checks=((TEST_CHECK, CheckState.PASSED), (OCR_CHECK, state)),
                    waivable_checks=(OCR_CHECK,),
                )
                (blocker,) = merge_set.set_blockers(
                    self.two_member_state(), self.reports(waivable)
                )
                self.assertIs(blocker.kind, merge_set.BlockerKind.WAIVABLE_CHECK)
                self.assertTrue(blocker.waived_for_admins)
                self.assertEqual(merge_set.blockers_for([blocker], admin=True), [])
                self.assertEqual(
                    merge_set.blockers_for([blocker], admin=False), [blocker]
                )

    def test_a_check_that_the_app_does_not_bypass_blocks_an_admin(self):
        failing = report(
            pull_request(NODES_HUB),
            checks=((TEST_CHECK, CheckState.FAILED), (OCR_CHECK, CheckState.FAILED)),
            waivable_checks=(OCR_CHECK,),
        )
        test, ocr = merge_set.set_blockers(
            self.two_member_state(), self.reports(failing)
        )
        self.assertEqual(test.text, "The required check `test` of nodes-hub#1 failed.")
        self.assertFalse(test.waived_for_admins)
        self.assertTrue(ocr.waived_for_admins)
        self.assertEqual(merge_set.blockers_for([test, ocr], admin=True), [test])

    def test_an_approval_the_app_cannot_bypass_is_not_waived_for_an_admin(self):
        for rulesets, expected in (
            (("Protect main and dev",), "of the ruleset `Protect main and dev`."),
            (("A", "B"), "of the rulesets `A`, `B`."),
        ):
            with self.subTest(rulesets=rulesets):
                unapproved = report(
                    pull_request(NODES_HUB),
                    review=ReviewDecision.REVIEW_REQUIRED,
                    unbypassed_approval_rulesets=rulesets,
                )
                (missing,) = merge_set.set_blockers(
                    self.two_member_state(), self.reports(unapproved)
                )
                self.assertFalse(missing.waived_for_admins)
                self.assertEqual(
                    missing.text,
                    "nodes-hub#1 needs an approving review. No admin merges it "
                    "without one: the merge-set App is not a bypass actor " + expected,
                )

    def test_a_review_no_rule_asks_for_does_not_block(self):
        nodes_report = report(
            pull_request(NODES_HUB), review=ReviewDecision.NOT_REQUIRED
        )
        self.assertEqual(
            blocker_texts(self.two_member_state(), self.reports(nodes_report)), []
        )

    def test_a_branch_without_a_pull_request_blocks_the_set(self):
        state = set_state(member(PEPPY, pull_request(PEPPY)), member(CONTRACTS_HUB))
        peppy = pull_request(PEPPY)
        texts = blocker_texts(state, {peppy.label: report(peppy)})
        self.assertEqual(len(texts), 1)
        self.assertIn("contracts-hub has a change on the branch", texts[0])
        self.assertIn("no open pull request", texts[0])

    def test_several_open_pull_requests_from_the_branch_block_the_set(self):
        state = set_state(
            member(PEPPY, pull_request(PEPPY)),
            member(NODES_HUB, pull_request(NODES_HUB, 1), pull_request(NODES_HUB, 2)),
        )
        peppy = pull_request(PEPPY)
        texts = blocker_texts(state, {peppy.label: report(peppy)})
        self.assertIn("more than one open pull request", texts[0])
        self.assertIn("nodes-hub#1, nodes-hub#2", texts[0])


class Access(unittest.TestCase):
    def setUp(self):
        self.peppy = pull_request(PEPPY, 512)
        self.nodes = pull_request(NODES_HUB, 88)
        self.state = set_state(member(PEPPY, self.peppy), member(NODES_HUB, self.nodes))

    @staticmethod
    def permissions(peppy="write", nodes="write"):
        return {PEPPY: peppy, NODES_HUB: nodes}

    def test_the_author_of_every_pull_request_with_write_access_is_not_refused(self):
        for permission in sorted(merge_set.WRITE_PERMISSIONS):
            with self.subTest(permission=permission):
                self.assertIsNone(
                    merge_set.access_refusal(
                        self.state, "alice", self.permissions(permission, permission)
                    )
                )

    def test_an_admin_of_every_repository_who_opened_no_pull_request_is_not_refused(
        self,
    ):
        self.assertIsNone(
            merge_set.access_refusal(
                self.state, "bob", self.permissions("admin", "admin")
            )
        )

    def test_a_user_with_write_access_who_opened_no_pull_request_is_refused(self):
        self.assertEqual(
            merge_set.access_refusal(self.state, "bob", self.permissions()),
            AccessRefusal(not_opened=(self.peppy, self.nodes), no_write_access=()),
        )

    def test_the_author_of_some_pull_requests_of_the_set_alone_is_refused(self):
        nodes = replace(self.nodes, author="bob")
        state = set_state(member(PEPPY, self.peppy), member(NODES_HUB, nodes))
        self.assertEqual(
            merge_set.access_refusal(state, "alice", self.permissions()),
            AccessRefusal(not_opened=(nodes,), no_write_access=()),
        )
        self.assertEqual(
            merge_set.access_refusal(state, "bob", self.permissions()),
            AccessRefusal(not_opened=(self.peppy,), no_write_access=()),
        )

    def test_an_admin_of_some_repositories_alone_is_refused_what_they_did_not_open(
        self,
    ):
        self.assertEqual(
            merge_set.access_refusal(
                self.state, "bob", self.permissions("admin", "write")
            ),
            AccessRefusal(not_opened=(self.peppy, self.nodes), no_write_access=()),
        )
        self.assertIsNone(
            merge_set.access_refusal(
                self.state, "alice", self.permissions("admin", "write")
            )
        )

    def test_the_author_without_write_access_to_a_repository_is_refused(self):
        for permission in ("triage", "read", "none"):
            with self.subTest(permission=permission):
                self.assertEqual(
                    merge_set.access_refusal(
                        self.state, "alice", self.permissions(nodes=permission)
                    ),
                    AccessRefusal(not_opened=(), no_write_access=(NODES_HUB,)),
                )

    def test_a_pull_request_without_a_named_author_leaves_the_set_to_an_admin(self):
        nodes = replace(self.nodes, author=None)
        state = set_state(member(PEPPY, self.peppy), member(NODES_HUB, nodes))
        self.assertEqual(
            merge_set.access_refusal(state, "alice", self.permissions()),
            AccessRefusal(not_opened=(nodes,), no_write_access=()),
        )
        self.assertIsNone(
            merge_set.access_refusal(state, "bob", self.permissions("admin", "admin"))
        )

    def test_every_open_pull_request_of_a_member_has_to_be_the_users(self):
        other = pull_request(NODES_HUB, 89, author="bob")
        state = set_state(
            member(PEPPY, self.peppy), member(NODES_HUB, self.nodes, other)
        )
        self.assertEqual(
            merge_set.access_refusal(state, "alice", self.permissions()),
            AccessRefusal(not_opened=(other,), no_write_access=()),
        )

    def test_a_refusal_names_each_reason_and_who_the_bot_acts_for(self):
        refusals = {
            "bob": AccessRefusal((self.peppy, self.nodes), (NODES_HUB,)),
            "carol": AccessRefusal((), (PEPPY,)),
        }
        self.assertEqual(
            merge_set.render_access_refusal(Action.RERUN, refusals),
            "@bob, the bot did not re-run the CI of the set for you: you did not "
            "open peppy#512, nodes-hub#88, and you have no write access to "
            f"nodes-hub. It does that only for {merge_set.WHO_MAY_ASK}.\n\n"
            "@carol, the bot did not re-run the CI of the set for you: you have "
            f"no write access to peppy. It does that only for {merge_set.WHO_MAY_ASK}.\n",
        )


class Dashboards(unittest.TestCase):
    def test_a_ready_set_lists_every_member_and_offers_the_merge(self):
        peppy, nodes = pull_request(PEPPY, 512), pull_request(NODES_HUB, 88)
        state = set_state(member(PEPPY, peppy), member(NODES_HUB, nodes))
        body = merge_set.render_set_dashboard(
            state, reports_by_label(report(peppy), report(nodes)), NO_APPROVAL
        )
        self.assertTrue(body.startswith(merge_set.DASHBOARD_MARKER))
        self.assertIn("| Repository | Pull request | Head | CI | State |", body)
        self.assertIn(
            f"| peppy | [#512](https://github.com/Peppy-bot/peppy/pull/512) "
            f"| `{commit(PEPPY)[:7]}` | [passed]({run_url(PEPPY, 10)}) | ready |",
            body,
        )
        self.assertIn("**Ready to merge.**", body)
        self.assertIn(
            "- [ ] <!-- merge-set:merge --> Merge the 2 pull requests of this set together",
            body,
        )
        self.assertIn(
            f"The bot acts on Merge and Re-run only for {merge_set.WHO_MAY_ASK}, "
            f"and on Approve only for {merge_set.WHO_MAY_APPROVE}.",
            body,
        )
        self.assertNotIn("merge-set:approve", body)
        self.assertNotIn("merge-set:rerun", body)
        self.assertEqual(merge_set.ticked_actions(body), [])

    def test_a_set_with_unapproved_pull_requests_offers_the_approve_box(self):
        peppy, nodes = pull_request(PEPPY, 512), pull_request(NODES_HUB, 88)
        state = set_state(member(PEPPY, peppy), member(NODES_HUB, nodes))
        one = merge_set.render_set_dashboard(
            state,
            reports_by_label(
                report(peppy),
                report(nodes, review=ReviewDecision.REVIEW_REQUIRED),
            ),
            NO_APPROVAL,
        )
        two = merge_set.render_set_dashboard(
            state,
            reports_by_label(
                report(peppy, review=ReviewDecision.REVIEW_REQUIRED),
                report(nodes, review=ReviewDecision.REVIEW_REQUIRED),
            ),
            NO_APPROVAL,
        )
        self.assertIn(
            "- [ ] <!-- merge-set:approve --> Approve the pull requests of this set (1 pull request)",
            one,
        )
        self.assertIn(
            "- [ ] <!-- merge-set:approve --> Approve the pull requests of this set (2 pull requests)",
            two,
        )

    def test_the_approve_box_is_hidden_when_a_bot_approval_cannot_clear_any_pull_request(
        self,
    ):
        peppy = pull_request(PEPPY, 512, draft=True)
        nodes = pull_request(NODES_HUB, 88)
        contracts = pull_request(CONTRACTS_HUB, 9)
        state = set_state(
            member(PEPPY, peppy), member(NODES_HUB, nodes), member(CONTRACTS_HUB, contracts)
        )
        approvals = merge_set.SetApprovals(
            (
                approval_of(peppy),
                approval_of(nodes, commit(NODES_HUB), ReviewDecision.REVIEW_REQUIRED),
                approval_of(contracts, merge_set_approved=True),
            )
        )
        body = merge_set.render_set_dashboard(
            state,
            reports_by_label(
                report(peppy, review=ReviewDecision.REVIEW_REQUIRED),
                report(nodes, review=ReviewDecision.REVIEW_REQUIRED),
                report(contracts, review=ReviewDecision.REVIEW_REQUIRED),
            ),
            approvals,
        )
        self.assertNotIn("merge-set:approve", body)

    def test_each_member_shows_the_ci_of_its_head(self):
        peppy, nodes, contracts = (
            pull_request(PEPPY, 512),
            pull_request(NODES_HUB, 88),
            pull_request(CONTRACTS_HUB, 9),
        )
        state = set_state(
            member(PEPPY, peppy),
            member(NODES_HUB, nodes),
            member(CONTRACTS_HUB, contracts),
            member(LAUNCHERS_HUB),
        )
        running = ci_run_of(NODES_HUB, CheckState.RUNNING, 11)
        failed = ci_run_of(CONTRACTS_HUB, CheckState.FAILED, 12)
        body = merge_set.render_set_dashboard(
            state,
            reports_by_label(
                report(peppy, ci=None),
                report(nodes, ci=running),
                report(contracts, ci=failed),
            ),
            NO_APPROVAL,
        )
        self.assertIn(f"| `{commit(PEPPY)[:7]}` | not started |", body)
        self.assertIn(f"| `{commit(NODES_HUB)[:7]}` | [running]({running.url}) |", body)
        self.assertIn(
            f"| `{commit(CONTRACTS_HUB)[:7]}` | [failed]({failed.url}) |", body
        )
        # The Pull request cell of a member without one says why it has no CI.
        self.assertIn(
            f"| launchers-hub | no open pull request | `{commit(LAUNCHERS_HUB)[:7]}` "
            "|  | blocked |",
            body,
        )

    def test_a_blocked_set_names_what_blocks_it_and_offers_the_re_run(self):
        peppy, nodes = pull_request(PEPPY), pull_request(NODES_HUB)
        state = set_state(
            member(PEPPY, peppy),
            member(NODES_HUB, nodes),
            member(CONTRACTS_HUB),
            left_behind=(LAUNCHERS_HUB,),
        )
        stale = merge_set.StaleJob(
            recorded_run(NODES_HUB), "check-index", (), (), record_expired=True
        )
        body = merge_set.render_set_dashboard(
            state,
            reports_by_label(report(peppy), report(nodes, stale=(stale,))),
            NO_APPROVAL,
        )
        self.assertIn(
            f"| `{commit(NODES_HUB)[:7]}` | [passed]({run_url(NODES_HUB, 10)}) "
            "| CI out of date |",
            body,
        )
        self.assertIn("| contracts-hub | no open pull request |", body)
        self.assertIn(
            "**What blocks the merge**\n\n"
            f"- {merge_set.stale_job_text(nodes.label, stale)}\n"
            "- contracts-hub has a change on the branch",
            body,
        )
        self.assertIn("launchers-hub still has the branch", body)
        self.assertIn(
            "<!-- merge-set:rerun --> Re-run the out-of-date CI of this set and automatically fix conflicts with Claude (1 pull request)",
            body,
        )

    def test_a_set_that_lacks_approvals_alone_is_ready_for_an_admin(self):
        peppy, nodes = pull_request(PEPPY, 512), pull_request(NODES_HUB, 88)
        state = set_state(member(PEPPY, peppy), member(NODES_HUB, nodes))
        body = merge_set.render_set_dashboard(
            state,
            reports_by_label(
                report(peppy),
                report(nodes, review=ReviewDecision.REVIEW_REQUIRED),
            ),
            NO_APPROVAL,
        )
        self.assertIn("**Ready to merge for an admin.**", body)
        self.assertIn(merge_set.ADMIN_WAIVER, body)
        self.assertIn("- nodes-hub#88 needs an approving review.", body)
        self.assertIn(f"| [passed]({run_url(NODES_HUB, 10)}) | not approved |", body)
        self.assertIn(f"| [passed]({run_url(PEPPY, 10)}) | ready |", body)
        self.assertNotIn("What blocks the merge", body)

    def test_the_dashboard_of_a_set_that_lacks_approvals_alone_says_so(self):
        peppy, nodes = pull_request(PEPPY, 512), pull_request(NODES_HUB, 88)
        state = set_state(member(PEPPY, peppy), member(NODES_HUB, nodes))
        body = merge_set.render_set_dashboard(
            state,
            reports_by_label(
                report(peppy), report(nodes, review=ReviewDecision.REVIEW_REQUIRED)
            ),
            NO_APPROVAL,
        )
        self.assertIn(
            "**Ready to merge for an admin.** Each required check passed and "
            f"{merge_set.CURRENT_RUNS}, but approvals are missing. An admin of "
            "every repository of the set merges it without them.",
            body,
        )

    def waivable_platform_report(self, platform, **changes):
        return report(
            platform,
            checks=((TEST_CHECK, CheckState.PASSED), (OCR_CHECK, CheckState.FAILED)),
            waivable_checks=(OCR_CHECK,),
            **changes,
        )

    def test_a_set_whose_waivable_checks_alone_have_not_passed_is_ready_for_an_admin(
        self,
    ):
        peppy, platform = pull_request(PEPPY, 512), pull_request(PLATFORM, 52)
        state = set_state(member(PEPPY, peppy), member(PLATFORM, platform))
        body = merge_set.render_set_dashboard(
            state,
            reports_by_label(report(peppy), self.waivable_platform_report(platform)),
            NO_APPROVAL,
        )
        self.assertIn(
            "**Ready to merge for an admin.** Each pull request is approved and "
            f"{merge_set.CURRENT_RUNS}, but required checks have not passed. "
            f"{merge_set.ADMIN_WAIVER}\n\n"
            "- The required check `open-code-review` of platform#52 failed.",
            body,
        )
        self.assertIn("| ready for an admin |", body)
        self.assertNotIn("What blocks the merge", body)

    def test_a_set_that_lacks_approvals_and_waivable_checks_is_ready_for_an_admin(
        self,
    ):
        nodes, platform = pull_request(NODES_HUB, 88), pull_request(PLATFORM, 52)
        state = set_state(member(NODES_HUB, nodes), member(PLATFORM, platform))
        body = merge_set.render_set_dashboard(
            state,
            reports_by_label(
                report(nodes, review=ReviewDecision.REVIEW_REQUIRED),
                self.waivable_platform_report(platform),
            ),
            NO_APPROVAL,
        )
        current = merge_set.CURRENT_RUNS
        self.assertIn(
            f"**Ready to merge for an admin.** {current[0].upper()}{current[1:]}, but "
            "approvals are missing and required checks have not passed. "
            f"{merge_set.ADMIN_WAIVER}",
            body,
        )
        self.assertIn("| not approved |", body)
        self.assertIn("| ready for an admin |", body)

    def test_a_blocked_set_names_its_waivable_checks_apart(self):
        peppy = pull_request(PEPPY, 512, draft=True)
        platform = pull_request(PLATFORM, 52)
        state = set_state(member(PEPPY, peppy), member(PLATFORM, platform))
        body = merge_set.render_set_dashboard(
            state,
            reports_by_label(report(peppy), self.waivable_platform_report(platform)),
            NO_APPROVAL,
        )
        self.assertIn(
            "**What blocks the merge**\n\n- peppy#512 is a draft: mark it ready for "
            f"review.\n\nRequired checks have not passed too. {merge_set.ADMIN_WAIVER}"
            "\n\n- The required check `open-code-review` of platform#52 failed.",
            body,
        )

    def test_a_blocked_set_names_its_missing_approvals_apart(self):
        peppy = pull_request(PEPPY, 512, draft=True)
        nodes = pull_request(NODES_HUB, 88)
        state = set_state(member(PEPPY, peppy), member(NODES_HUB, nodes))
        body = merge_set.render_set_dashboard(
            state,
            reports_by_label(
                report(peppy),
                report(nodes, review=ReviewDecision.REVIEW_REQUIRED),
            ),
            NO_APPROVAL,
        )
        self.assertIn(
            "**What blocks the merge**\n\n- peppy#512 is a draft: mark it ready for review.\n\n"
            f"Approvals are missing too. {merge_set.ADMIN_WAIVER}\n\n"
            "- nodes-hub#88 needs an approving review.",
            body,
        )
        self.assertIn("| blocked |", body)
        self.assertIn("| not approved |", body)

    def test_the_state_of_a_member_names_a_re_run_when_it_alone_clears_it(self):
        stale = merge_set.StaleJob(
            recorded_run(NODES_HUB), "check-index", (), (), record_expired=True
        )
        nodes = pull_request(NODES_HUB)
        cases = [
            ({}, "ready"),
            ({"review": ReviewDecision.REVIEW_REQUIRED}, "not approved"),
            ({"stale": (stale,)}, "CI out of date"),
            (
                {"stale": (stale,), "review": ReviewDecision.REVIEW_REQUIRED},
                "CI out of date",
            ),
            (
                {"stale": (stale,), "checks": ((TEST_CHECK, CheckState.FAILED),)},
                "blocked",
            ),
            ({"mergeable": False}, "blocked"),
            (
                {
                    "checks": (
                        (TEST_CHECK, CheckState.PASSED),
                        (OCR_CHECK, CheckState.FAILED),
                    ),
                    "waivable_checks": (OCR_CHECK,),
                },
                "ready for an admin",
            ),
            (
                {
                    "review": ReviewDecision.REVIEW_REQUIRED,
                    "checks": (
                        (TEST_CHECK, CheckState.PASSED),
                        (OCR_CHECK, CheckState.MISSING),
                    ),
                    "waivable_checks": (OCR_CHECK,),
                },
                "ready for an admin",
            ),
            (
                {
                    "checks": (
                        (TEST_CHECK, CheckState.FAILED),
                        (OCR_CHECK, CheckState.FAILED),
                    ),
                    "waivable_checks": (OCR_CHECK,),
                },
                "blocked",
            ),
        ]
        for changes, expected in cases:
            with self.subTest(changes=changes):
                blockers = merge_set.pull_request_blockers(report(nodes, **changes))
                self.assertEqual(merge_set.member_state(NODES_HUB, blockers), expected)
        # The blockers of another member leave this one ready.
        peppy_blockers = merge_set.pull_request_blockers(
            report(pull_request(PEPPY), mergeable=False)
        )
        self.assertEqual(merge_set.member_state(NODES_HUB, peppy_blockers), "ready")

    def test_the_ticked_boxes_are_read_by_their_marker(self):
        body = (
            "- [x] <!-- merge-set:merge --> Merge the 2 pull requests\n"
            "- [x] <!-- merge-set:approve --> Approve the pull requests\n"
            "- [X] <!-- merge-set:rerun --> any text\n"
            "- [x] <!-- merge-set:unknown --> ignored\n"
            "- [ ] <!-- merge-set:merge --> unticked\n"
            "- [x] merge-set:merge without a marker\n"
        )
        self.assertEqual(
            merge_set.ticked_actions(body), [Action.MERGE, Action.APPROVE, Action.RERUN]
        )

    def test_only_a_user_counts_as_the_one_who_ticked(self):
        self.assertEqual(
            merge_set.parse_editor(
                {"editor": {"__typename": "User", "login": "alice"}}
            ),
            "alice",
        )
        self.assertIsNone(
            merge_set.parse_editor(
                {"editor": {"__typename": "Bot", "login": "peppy-merge-set"}}
            )
        )
        self.assertIsNone(merge_set.parse_editor({"editor": None}))
        self.assertIsNone(merge_set.parse_editor(None))

    def test_a_status_description_fits_what_github_keeps(self):
        gate = merge_set.member_gate("feat/" + "x" * 200, "https://example.com")
        self.assertEqual(len(gate.description), merge_set.STATUS_DESCRIPTION_LIMIT)
        self.assertTrue(gate.description.endswith("…"))
        self.assertEqual(
            merge_set.alone_gate(SET_NAME).description,
            f"Alone: no other repository has a change on the branch {SET_NAME}",
        )


class MergedDashboards(unittest.TestCase):
    """peppy#512 and contracts-hub#9 are open, and launchers-hub#132 merged
    before them."""

    def setUp(self):
        self.peppy = pull_request(PEPPY, 512)
        self.contracts = pull_request(CONTRACTS_HUB, 9)
        self.launchers = pull_request(
            LAUNCHERS_HUB, 132, is_open=False, merged_at=MERGED_AT
        )
        self.state = set_state(
            member(PEPPY, self.peppy),
            member(CONTRACTS_HUB, self.contracts),
            merged=(merged_member(LAUNCHERS_HUB, self.launchers),),
        )

    def test_a_merged_member_is_listed_as_merged_in_the_order_of_the_repositories(
        self,
    ):
        body = merge_set.render_set_dashboard(
            self.state,
            reports_by_label(report(self.peppy), report(self.contracts)),
            NO_APPROVAL,
        )
        rows = [
            line.split(" | ")[0]
            for line in body.splitlines()
            if line.startswith("| ") and not line.startswith(("| Repository", "| ---"))
        ]
        self.assertEqual(rows, ["| peppy", "| launchers-hub", "| contracts-hub"])
        self.assertIn(
            f"| launchers-hub | [#132]({self.launchers.url}) "
            f"| `{self.launchers.head_commit[:7]}` |  | merged |",
            body,
        )
        self.assertIn("**Ready to merge.**", body)
        self.assertIn(
            "- [ ] <!-- merge-set:merge --> Merge the 2 pull requests of this set "
            "together",
            body,
        )

    def test_a_repository_that_merged_several_pull_requests_links_each(self):
        later = pull_request(
            LAUNCHERS_HUB, 140, is_open=False, merged_at=MERGED_AT.replace(hour=9)
        )
        state = replace(
            self.state, merged=(merged_member(LAUNCHERS_HUB, self.launchers, later),)
        )
        body = merge_set.render_set_dashboard(
            state,
            reports_by_label(report(self.peppy), report(self.contracts)),
            NO_APPROVAL,
        )
        self.assertIn(
            f"| launchers-hub | [#132]({self.launchers.url}), [#140]({later.url}) |",
            body,
        )

    def test_the_dashboard_after_a_merge_names_the_pull_requests_merged_before(
        self,
    ):
        outcome = merge_set.MergeOutcome(
            merged=(
                merge_set.MergedPullRequest(self.peppy, "a" * 40),
                merge_set.MergedPullRequest(self.contracts, "b" * 40),
            ),
            failure=None,
            not_tried=(),
        )
        self.assertEqual(
            merge_set.render_merged_dashboard(self.state, outcome),
            f"{merge_set.DASHBOARD_MARKER}\n### Set `{SET_NAME}`\n\n"
            "Merged together: peppy#512, contracts-hub#9. Merged before them: "
            "launchers-hub#132.\n",
        )


class MergeMessages(unittest.TestCase):
    def test_a_merge_commit_names_the_other_pull_requests_of_the_set(self):
        peppy, nodes = pull_request(PEPPY, 512), pull_request(NODES_HUB, 88)
        self.assertEqual(
            merge_set.merge_commit(SET_NAME, nodes, [peppy, nodes]),
            MergeCommit(
                MergeMethod.MERGE,
                None,
                f"Change nodes-hub\n\nMerged together with the set `{SET_NAME}`: "
                "Peppy-bot/peppy#512.",
            ),
        )

    def test_a_squashed_commit_is_titled_as_its_pull_request(self):
        nodes, platform = pull_request(NODES_HUB, 88), pull_request(PLATFORM, 52)
        self.assertEqual(
            merge_set.merge_commit(SET_NAME, platform, [nodes, platform]),
            MergeCommit(
                MergeMethod.SQUASH,
                "Change platform (#52)",
                f"Merged together with the set `{SET_NAME}`: Peppy-bot/nodes-hub#88.",
            ),
        )

    def test_the_report_of_a_merge_names_what_an_admin_merged_without(self):
        merged = [
            pull_request(PEPPY, 512),
            pull_request(NODES_HUB, 88),
            pull_request(CONTRACTS_HUB, 9),
            pull_request(PLATFORM, 52),
        ]
        second_check = RequiredCheck("lint", None)
        waivers = {
            "nodes-hub#88": merge_set.AdminWaiver(approval=True, checks=()),
            "contracts-hub#9": merge_set.AdminWaiver(
                approval=False, checks=(OCR_CHECK, second_check)
            ),
            "platform#52": merge_set.AdminWaiver(approval=True, checks=(OCR_CHECK,)),
        }
        outcome = merge_set.MergeOutcome(
            merged=tuple(merge_set.MergedPullRequest(pr, "a" * 40) for pr in merged),
            failure=None,
            not_tried=(),
        )
        text = merge_set.render_merge_report(SET_NAME, ["alice"], outcome, waivers)
        self.assertIn(
            "- peppy#512 merged as `aaaaaaa`.\n"
            "- nodes-hub#88 merged as `aaaaaaa` without an approval.\n"
            "- contracts-hub#9 merged as `aaaaaaa` without the required checks "
            "`open-code-review`, `lint`.\n"
            "- platform#52 merged as `aaaaaaa` without an approval and the required "
            "check `open-code-review`.\n",
            text,
        )

    def test_the_report_of_a_merge_that_stopped(self):
        peppy, nodes, contracts = (
            pull_request(PEPPY, 512),
            pull_request(NODES_HUB, 88),
            pull_request(CONTRACTS_HUB, 9),
        )
        outcome = merge_set.MergeOutcome(
            merged=(merge_set.MergedPullRequest(peppy, "a" * 40),),
            failure=merge_set.MergeFailure(nodes, "Base branch was modified."),
            not_tried=(contracts,),
        )
        text = merge_set.render_merge_report(SET_NAME, ["alice"], outcome, {})
        self.assertIn("which @alice asked for, stopped", text)
        self.assertIn("- peppy#512 merged as `aaaaaaa`.", text)
        self.assertIn("- nodes-hub#88 did not merge: Base branch was modified.", text)
        self.assertIn("- contracts-hub#9 was not tried.", text)
        self.assertEqual(outcome.unmerged, (nodes, contracts))


class ReviewerApprovals(unittest.TestCase):
    def test_the_reviewer_is_the_bot_user_of_the_app_of_the_open_code_review(self):
        self.assertEqual(merge_set.REVIEWER_LOGIN, "peppy-open-code-review[bot]")

    def test_the_approvals_of_the_reviewer_that_stand_are_kept_in_order(self):
        reviews = merge_set.parse_reviews(
            [
                {
                    "id": 1,
                    "user": {"login": REVIEWER},
                    "state": "COMMENTED",
                    "commit_id": "a",
                },
                {
                    "id": 2,
                    "user": {"login": REVIEWER},
                    "state": "APPROVED",
                    "commit_id": "b",
                },
                {
                    "id": 3,
                    "user": {"login": "bob"},
                    "state": "APPROVED",
                    "commit_id": "b",
                },
                {
                    "id": 4,
                    "user": {"login": REVIEWER},
                    "state": "DISMISSED",
                    "commit_id": "c",
                },
                {"id": 5, "user": None, "state": "APPROVED", "commit_id": "d"},
                {
                    "id": 6,
                    "user": {"login": REVIEWER},
                    "state": "APPROVED",
                    "commit_id": "e",
                },
            ]
        )
        self.assertEqual(
            [approval.id for approval in merge_set.reviewer_approvals(reviews)], [2, 6]
        )

    def test_an_approval_of_another_commit_than_the_head_is_stale(self):
        pr = pull_request(NODES_HUB, 88)
        old = commit(NODES_HUB, "old")
        reviews = [review(1, pr.head_commit), review(2, old), review(3, None)]
        stale = merge_set.stale_reviewer_approvals(pr, reviews, lambda *_: False)
        self.assertEqual([approval.id for approval in stale], [2, 3])

    def test_a_head_that_merged_its_base_alone_keeps_the_approval(self):
        pr = pull_request(NODES_HUB, 88)
        old = commit(NODES_HUB, "old")
        asked = []

        def clean(repository, tested, head):
            asked.append((repository, tested, head))
            return True

        self.assertEqual(
            merge_set.stale_reviewer_approvals(pr, [review(1, old)], clean), []
        )
        self.assertEqual(asked, [(NODES_HUB, old, pr.head_commit)])

    def test_the_review_of_a_person_is_never_stale(self):
        pr = pull_request(NODES_HUB, 88)
        person = review(1, commit(NODES_HUB, "old"), author="bob")
        self.assertEqual(
            merge_set.stale_reviewer_approvals(pr, [person], lambda *_: False), []
        )


class ReviewSections(unittest.TestCase):
    """peppy#512 and nodes-hub#88 are the open pull requests of the set."""

    REVIEWER_TEXT = "`peppy-open-code-review[bot]`"

    def setUp(self):
        self.peppy, self.nodes = pull_request(PEPPY, 512), pull_request(NODES_HUB, 88)

    def section(self, *pull_requests):
        return "\n".join(merge_set.review_section(set_approvals(*pull_requests)))

    def test_a_set_that_the_reviewer_did_not_approve_says_so(self):
        self.assertEqual(
            self.section(approval_of(self.peppy), approval_of(self.nodes)),
            "### OpenCodeReview\n\n"
            f"{self.REVIEWER_TEXT} approved no pull request of this set.",
        )

    def test_the_approvals_of_the_reviewer_name_their_commits(self):
        self.assertEqual(
            self.section(
                approval_of(self.peppy, approved_at=self.peppy.head_commit),
                approval_of(self.nodes, approved_at=self.nodes.head_commit),
            ),
            "### OpenCodeReview\n\n"
            f"Approved by {self.REVIEWER_TEXT}: {self.peppy.link} at "
            f"`{self.peppy.head_commit[:7]}`, {self.nodes.link} at "
            f"`{self.nodes.head_commit[:7]}`.",
        )

    def test_the_approvals_come_with_the_pull_requests_that_have_none(self):
        old = commit(PEPPY, "old")
        self.assertEqual(
            self.section(
                approval_of(self.peppy, approved_at=old), approval_of(self.nodes)
            ),
            "### OpenCodeReview\n\n"
            f"Approved by {self.REVIEWER_TEXT}: {self.peppy.link} at "
            f"`{old[:7]}`. Not approved: {self.nodes.link}.",
        )

    def test_an_approval_that_github_does_not_count_names_the_code_owner(self):
        text = self.section(
            approval_of(
                self.peppy,
                approved_at=self.peppy.head_commit,
                decision=ReviewDecision.REVIEW_REQUIRED,
            ),
            approval_of(
                self.nodes,
                approved_at=self.nodes.head_commit,
                decision=ReviewDecision.APPROVED,
            ),
        )
        self.assertTrue(
            text.endswith(
                f"`{self.nodes.head_commit[:7]}`.\n"
                "- peppy#512 changes a file with a code owner, so it also needs the "
                "approval of that owner."
            )
        )
        self.assertNotIn("- nodes-hub#88", text)

    def test_the_section_is_the_last_one_of_the_dashboard_of_a_set(self):
        approvals_of_set = set_approvals(
            approval_of(self.peppy, approved_at=self.peppy.head_commit),
            approval_of(self.nodes),
        )
        state = set_state(member(PEPPY, self.peppy), member(NODES_HUB, self.nodes))
        body = merge_set.render_set_dashboard(
            state,
            reports_by_label(report(self.peppy), report(self.nodes)),
            approvals_of_set,
        )
        self.assertTrue(
            body.endswith(
                "- [ ] <!-- merge-set:merge --> Merge the 2 pull requests of this "
                f"set together\n\n{self.section(*approvals_of_set.pull_requests)}\n"
            )
        )

    def test_the_dashboard_of_a_pull_request_alone_has_no_section_of_the_review(
        self,
    ):
        self.assertEqual(
            merge_set.render_alone_dashboard(set_state(member(NODES_HUB, self.nodes)), {}),
            f"{merge_set.DASHBOARD_MARKER}\n### Set `{SET_NAME}`\n\n"
            f"No other repository has a change on the branch `{SET_NAME}`, so this "
            "pull request is alone: its own merge button merges it.\n",
        )


class FakeComment:
    def __init__(self, comment_id, pull_request, author, body):
        self.id = comment_id
        self.pull_request = pull_request
        self.author = author
        self.body = body
        self.editor = None

    @property
    def url(self):
        return f"{self.pull_request.url}#issuecomment-{self.id}"

    def dashboard(self):
        return merge_set.Dashboard(
            self.pull_request, self.id, f"node-{self.id}", self.url, self.body
        )


class FakeGitHub:
    """GitHub for the sync, with the methods of GitHubGateway. A test sets up
    branches, pull requests, checks, reviews, runs and comments, and reads
    back what the bot wrote."""

    def __init__(self, test):
        self.test = test
        self.bot_login = BOT
        self.heads = {}
        self.pulls = {repository.name: [] for repository in merge_set.REPOSITORIES}
        self.rules = {repository.name: RULES for repository in merge_set.REPOSITORIES}
        # The rulesets the App does not bypass, by repository name and id.
        self.unbypassed = {
            (repository.name, CI_RULESET) for repository in merge_set.REPOSITORIES
        }
        # The (repository name, ruleset id) of each bypass the bot asked for.
        self.bypasses_asked = []
        # The id of each GitHub App, by slug, and each slug the bot asked for.
        self.apps = {"github-actions": 15368, "peppy-merge-set": 5103051}
        self.apps_asked = []
        self.check_runs_of = {}
        # The CI run of each pull request, by label; None before it starts.
        self.ci_runs = {}
        self.statuses_of = {}
        self.decisions = {}
        # The answers of merge_state for a pull request, in order; the last
        # one repeats.
        self.merge_states = {}
        self.behind = set()
        # The answers of base_changes for a pull request, by label, in order;
        # the last one repeats.
        self.base_changes_of = {}
        # The (repository name, subject) of each sync that the sync started,
        # and the error of each one that does not start, by its branch.
        self.syncs_started = []
        self.sync_errors = {}
        # The (repository name, tested commit) pairs whose branch head differs
        # from that commit by a clean merge of its base alone.
        self.clean_base_merges = set()
        # The (repository name, commit, ancestor) triples where the commit
        # holds the ancestor.
        self.held = set()
        self.runs = {}
        self.comments = []
        self.permissions = {}
        self.team_memberships = set()
        self.merge_refusals = {}
        self.approve_refusals = {}
        # Pull requests (by label) whose review decision stays REVIEW_REQUIRED
        # after the merge-set bot approves them, as for a CODEOWNERS file.
        self.codeowner_pulls = set()
        # Edits made while the sync runs, by comment id: someone ticks a box
        # after the sync read the comment.
        self.edits_during_the_run = {}
        # Every read of a branch fails once a merge happened: GitHub fails
        # right after the merge of a set stopped.
        self.fail_reads_after_a_merge = False
        self.merged = []
        self.approved = []
        self.reruns = []
        self.update_requests = []
        self.updates = {}
        self.sleeps = []
        # The reviews of each pull request, by label.
        self.reviews_of = {}
        # (label, review id, message) of each dismissal.
        self.dismissals = []

    # Setting up.

    def open_pull_request(self, repository, number=1, **changes):
        pr = pull_request(repository, number, **changes)
        self.heads[(repository.name, pr.head_branch)] = pr.head_commit
        self.pulls[repository.name].append(pr)
        self.check_runs_of[(repository.name, pr.head_commit)] = [
            CheckRun(1, "test", 15368, True, "success")
        ]
        self.ci_runs[pr.label] = ci_run_of(repository)
        return pr

    def make_admin(self, login, repositories=merge_set.REPOSITORIES):
        for repository in repositories:
            self.permissions[(repository.name, login)] = "admin"

    def add_team_member(self, team_slug, login):
        self.team_memberships.add((team_slug.casefold(), login.casefold()))

    def set_author(self, pr, login):
        """The pull request as `login` opened it."""
        pulls = self.pulls[pr.repository.name]
        opened = replace(pr, author=login)
        pulls[pulls.index(pr)] = opened
        return opened

    def close_and_delete_the_branch(self, pr, merged_at=None):
        """Close the pull request, merged at `merged_at` or not merged at
        all, delete its branch, and return it closed."""
        pulls = self.pulls[pr.repository.name]
        closed = replace(pr, is_open=False, merged_at=merged_at)
        pulls[pulls.index(pr)] = closed
        del self.heads[(pr.repository.name, pr.head_branch)]
        return closed

    def merge_on_its_own(self, pr):
        """Merge the pull request as its own merge button does, and return
        it merged. GitHub deletes the branch of a merged pull request."""
        return self.close_and_delete_the_branch(pr, merged_at=MERGED_AT)

    def dashboard_comment(self, pr, body):
        comment = FakeComment(len(self.comments) + 1, pr, BOT, body)
        self.comments.append(comment)
        return comment

    def tick(self, comment, action, login="alice"):
        marker = f"- [ ] <!-- merge-set:{action.value} -->"
        self.test.assertIn(marker, comment.body)
        comment.body = comment.body.replace(marker, marker.replace("[ ]", "[x]"))
        comment.editor = login

    # Reading back.

    def gates(self, pr):
        return [
            Gate(status.state, status.description, status.target_url)
            for status in reversed(
                self.statuses_of.get((pr.repository.name, pr.head_commit), [])
            )
            if status.context == merge_set.STATUS_CONTEXT
        ]

    def comments_on(self, pr):
        return [
            comment
            for comment in self.comments
            if comment.pull_request.label == pr.label
        ]

    def reports_on(self, pr):
        return [
            comment.body
            for comment in self.comments_on(pr)
            if not comment.body.startswith(merge_set.DASHBOARD_MARKER)
        ]

    def dashboard_body(self, pr):
        dashboards = [
            comment
            for comment in self.comments_on(pr)
            if comment.body.startswith(merge_set.DASHBOARD_MARKER)
        ]
        self.test.assertEqual(len(dashboards), 1, dashboards)
        return dashboards[0].body

    # GitHubGateway.

    def branch_head(self, repository, branch):
        if self.fail_reads_after_a_merge and self.merged:
            raise ApiError("GET branch", 502, "Bad Gateway")
        return self.heads.get((repository.name, branch))

    def pull_requests_from(self, repository, branch):
        return [pr for pr in self.pulls[repository.name] if pr.head_branch == branch]

    def pull_request(self, repository, number):
        return next(pr for pr in self.pulls[repository.name] if pr.number == number)

    def merge_state(self, pr):
        answers = self.merge_states.get(pr.label, [(True, "clean")])
        if len(answers) > 1:
            return answers.pop(0)
        return answers[0]

    def refresh_protection(self):
        pass

    def allows_merge_method(self, repository):
        return True

    def branch_rules(self, repository):
        return self.rules[repository.name]

    def ruleset_bypass(self, repository, ruleset_id):
        self.bypasses_asked.append((repository.name, ruleset_id))
        return merge_set.RulesetBypass(
            f"Ruleset {ruleset_id}",
            (repository.name, ruleset_id) not in self.unbypassed,
        )

    def app_id(self, slug):
        self.apps_asked.append(slug)
        return self.apps.get(slug)

    def check_runs(self, repository, sha):
        return self.check_runs_of.get((repository.name, sha), [])

    def statuses(self, repository, sha):
        return list(self.statuses_of.get((repository.name, sha), []))

    def ci_run(self, pr):
        return self.ci_runs.get(pr.label)

    def review_decision(self, pr):
        return self.decisions.get(pr.label, ReviewDecision.APPROVED)

    def is_behind(self, pr):
        return pr.label in self.behind

    def base_changes(self, pr):
        answers = self.base_changes_of.get(pr.label, [None])
        if len(answers) > 1:
            return answers.pop(0)
        return answers[0]

    def open_pull_requests_into_the_base(self, repository):
        return [
            merge_set.RelaySubject(
                pr.number,
                pr.head_branch,
                "someone/fork" if pr.from_fork else repository.full_name,
            )
            for pr in self.pulls[repository.name]
            if pr.is_open and pr.base_branch == repository.integration_branch
        ]

    def start_sync(self, repository, subject):
        if subject.branch in self.sync_errors:
            raise self.sync_errors[subject.branch]
        self.syncs_started.append((repository.name, subject))

    def is_clean_base_merge(self, mismatch):
        return (
            mismatch.repository.name,
            mismatch.tested.commit,
        ) in self.clean_base_merges

    def holds(self, repository, commit, ancestor):
        return (repository.name, commit, ancestor) in self.held

    def recorded_runs(self, pr, records):
        self.test.assertIs(records, merge_set.run_records_of(pr.repository))
        return self.runs.get(pr.label, [])

    def gate(self, pr):
        return merge_set.current_gate(self.statuses(pr.repository, pr.head_commit), BOT)

    def post_gate(self, pr, gate):
        key = (pr.repository.name, pr.head_commit)
        status = CommitStatus(
            merge_set.STATUS_CONTEXT, gate.state, gate.description, gate.target_url, BOT
        )
        self.statuses_of[key] = [status, *self.statuses_of.get(key, [])]

    def dashboard(self, pr):
        for comment in self.comments_on(pr):
            if comment.author == BOT and comment.body.startswith(
                merge_set.DASHBOARD_MARKER
            ):
                return comment.dashboard()
        return None

    def comment_by_id(self, comment_id):
        return next(comment for comment in self.comments if comment.id == comment_id)

    def comment_body(self, dashboard):
        comment = self.comment_by_id(dashboard.id)
        if comment.id in self.edits_during_the_run:
            comment.body = self.edits_during_the_run.pop(comment.id)
        return comment.body

    def comment_editor(self, dashboard):
        return self.comment_by_id(dashboard.id).editor

    def create_comment(self, pr, body):
        comment = FakeComment(len(self.comments) + 1, pr, BOT, body)
        self.comments.append(comment)
        return comment.url

    def update_comment(self, dashboard, body):
        comment = self.comment_by_id(dashboard.id)
        comment.body = body
        comment.editor = None

    def permission(self, repository, login):
        return self.permissions.get((repository.name, login), "write")

    def is_team_member(self, team_slug, login):
        return (team_slug.casefold(), login.casefold()) in self.team_memberships

    def approve(self, pr, body):
        if pr.label in self.approve_refusals:
            raise ApiError("POST review", 422, self.approve_refusals[pr.label])
        self.approved.append((pr.label, pr.head_commit, body))
        reviews = self.reviews_of.setdefault(pr.label, [])
        reviews.append(
            review(len(reviews) + 100, pr.head_commit, author=BOT, state="APPROVED")
        )
        if pr.label not in self.codeowner_pulls:
            self.decisions[pr.label] = ReviewDecision.APPROVED

    def merged_commit(self, pr, reason):
        current = self.pull_request(pr.repository, pr.number)
        if current.merged:
            return f"{pr.repository.name}-merge".encode().hex()[:40].ljust(40, "0")
        return None

    def merge(self, pr, commit):
        self.test.assertEqual(
            self.gate(pr).state, "success", f"{pr.label} merged while blocked"
        )
        if pr.label in self.merge_refusals:
            raise MergeRefused(self.merge_refusals[pr.label])
        self.merged.append((pr.label, commit))
        self.merge_on_its_own(pr)
        return f"{pr.repository.name}-merge".encode().hex()[:40].ljust(40, "0")

    def update_branch(self, pr):
        self.update_requests.append(pr.label)
        update = self.updates.get(pr.label)
        if isinstance(update, Exception):
            raise update
        if update:
            self.heads[pr.repository.name, pr.head_branch] = update.commit
            pulls = self.pulls[pr.repository.name]
            pulls[pulls.index(pr)] = replace(pr, head_commit=update.commit)
            self.runs[pr.label] = []
            self.base_changes_of.pop(pr.label, None)
        return update

    def rerun(self, run):
        self.reruns.append((run.repository.name, run.id))

    def sleep(self, seconds):
        self.sleeps.append(seconds)

    def differs_by_clean_base_merge(self, repository, commit, head):
        return (repository.name, commit) in self.clean_base_merges

    def reviews(self, pr):
        return list(self.reviews_of.get(pr.label, []))

    def dismiss_review(self, pr, review, message):
        self.dismissals.append((pr.label, review.id, message))
        self.reviews_of[pr.label] = [
            replace(known, state="DISMISSED") if known.id == review.id else known
            for known in self.reviews_of[pr.label]
        ]


def sync(
    github, repository=NODES_HUB, branch=SET_NAME, head_repository=None, pull_request=""
):
    event = merge_set.parse_event(
        repository.name,
        branch,
        head_repository or repository.full_name,
        str(pull_request),
    )
    merge_set.sync(github, event, RUN_URL)


class SyncAlone(unittest.TestCase):
    def test_a_pull_request_alone_gets_a_green_gate_and_no_comment(self):
        github = FakeGitHub(self)
        nodes = github.open_pull_request(NODES_HUB)
        sync(github)
        self.assertEqual(github.gates(nodes), [merge_set.alone_gate(SET_NAME)])
        self.assertEqual(github.comments, [])

    def test_a_second_sync_writes_nothing_new(self):
        github = FakeGitHub(self)
        nodes = github.open_pull_request(NODES_HUB)
        sync(github)
        sync(github)
        self.assertEqual(len(github.gates(nodes)), 1)

    def test_a_pull_request_left_alone_by_its_set_says_so(self):
        github = FakeGitHub(self)
        nodes = github.open_pull_request(NODES_HUB)
        old = github.dashboard_comment(nodes, f"{merge_set.DASHBOARD_MARKER}\nold set")
        sync(github)
        self.assertEqual(
            old.body,
            merge_set.render_alone_dashboard(set_state(member(NODES_HUB, nodes)), {}),
        )
        self.assertEqual(github.gates(nodes)[-1], merge_set.alone_gate(SET_NAME))

    def test_a_box_ticked_on_a_pull_request_now_alone_merges_nothing(self):
        github = FakeGitHub(self)
        nodes = github.open_pull_request(NODES_HUB)
        old = github.dashboard_comment(
            nodes,
            f"{merge_set.DASHBOARD_MARKER}\n"
            + merge_set.box_line(Action.MERGE, "Merge"),
        )
        github.tick(old, Action.MERGE)
        sync(github)
        self.assertEqual(github.merged, [])
        self.assertEqual(
            old.body,
            merge_set.render_alone_dashboard(set_state(member(NODES_HUB, nodes)), {}),
        )

    def test_the_last_pull_request_left_by_a_merge_on_its_own_is_alone(self):
        github = FakeGitHub(self)
        nodes = github.open_pull_request(NODES_HUB, 88)
        launchers = github.open_pull_request(LAUNCHERS_HUB, 132)
        sync(github)
        launchers = github.merge_on_its_own(launchers)
        sync(github, repository=LAUNCHERS_HUB, pull_request=132)
        self.assertEqual(github.gates(nodes)[-1], merge_set.alone_gate(SET_NAME))
        alone = (
            f"{merge_set.DASHBOARD_MARKER}\n### Set `{SET_NAME}`\n\n"
            f"No other repository has a change on the branch `{SET_NAME}` left to "
            f"merge, so [nodes-hub#88]({nodes.url}) is alone: its own merge button "
            "merges it.\n\n"
            f"Merged from the set: [launchers-hub#132]({launchers.url}).\n"
        )
        for pr in (nodes, launchers):
            with self.subTest(pr=pr.label):
                self.assertEqual(github.dashboard_body(pr), alone)

    def test_a_pull_request_from_a_fork_is_not_part_of_a_set(self):
        github = FakeGitHub(self)
        fork = github.open_pull_request(NODES_HUB, 5, from_fork=True)
        sync(github, head_repository="someone/nodes-hub", pull_request=5)
        self.assertEqual(
            github.gates(fork),
            [Gate("success", "From a fork, so not part of a set", None)],
        )

    def test_a_pull_request_from_an_integration_branch_is_not_part_of_a_set(self):
        github = FakeGitHub(self)
        release = github.open_pull_request(
            PEPPY, 5, head_branch="dev", base_branch="main"
        )
        sync(github, repository=PEPPY, branch="dev", pull_request=5)
        self.assertEqual(
            github.gates(release),
            [Gate("success", "From dev, so not part of a set", None)],
        )

    def test_an_event_of_no_set_and_no_pull_request_does_nothing(self):
        github = FakeGitHub(self)
        github.open_pull_request(CONTRACTS_HUB)
        sync(github, repository=CONTRACTS_HUB, branch="main")
        self.assertEqual(github.statuses_of, {})
        self.assertEqual(github.syncs_started, [])


# What a merge of pull request 369 changed on `main`.
WALDO_CHANGED = BaseChanges(("waldo",), (BaseCommit("c" * 40, 369),))


class BaseChangeTexts(unittest.TestCase):
    def setUp(self):
        self.nodes = pull_request(NODES_HUB, 368)

    def test_the_blocker_names_the_project_and_the_pull_request_of_the_base(self):
        self.assertEqual(
            merge_set.base_changes_text(self.nodes, WALDO_CHANGED),
            "`main` changed `waldo` in "
            "[#369](https://github.com/Peppy-bot/nodes-hub/pull/369) after "
            "nodes-hub#368 last took it in, so the CI of nodes-hub#368 is out of "
            "date: re-run it.",
        )

    def test_a_commit_that_merged_no_pull_request_is_named_by_its_id(self):
        changes = BaseChanges(("waldo",), (BaseCommit("c" * 40, None),))
        self.assertIn(
            f"in [ccccccc](https://github.com/Peppy-bot/nodes-hub/commit/{'c' * 40}) ",
            merge_set.base_changes_text(self.nodes, changes),
        )

    def test_a_long_list_names_the_first_items_and_counts_the_rest(self):
        changes = BaseChanges(
            tuple(f"node_{index}" for index in range(6)),
            tuple(BaseCommit("c" * 40, number) for number in range(1, 9)),
        )
        text = merge_set.base_changes_text(self.nodes, changes)
        self.assertIn("`node_4` and 1 more project in ", text)
        self.assertIn("/pull/5) and 3 more commits after ", text)

    def test_a_base_that_the_bot_could_not_compare_says_so(self):
        self.assertIn(
            "the bot could not tell which projects they change",
            merge_set.base_changes_text(self.nodes, merge_set.UNKNOWN_BASE_CHANGES),
        )

    def test_the_name_of_a_project_gives_no_markup_to_a_comment(self):
        name = "a`\n- [x] <!-- merge-set:merge -->"
        text = merge_set.base_changes_text(self.nodes, BaseChanges((name,), ()))
        self.assertEqual(merge_set.ticked_actions(text), [])
        self.assertNotIn("\n", text)

    def test_the_status_names_the_project_and_the_pull_request_of_the_base(self):
        self.assertEqual(
            merge_set.out_of_date_gate(self.nodes, WALDO_CHANGED, "url"),
            Gate(
                "pending",
                "CI out of date: merge main into the branch, since main changed "
                "waldo (#369)",
                "url",
            ),
        )
        self.assertEqual(
            merge_set.out_of_date_gate(
                self.nodes, merge_set.UNKNOWN_BASE_CHANGES, None
            ).description,
            "CI out of date: merge main into the branch, since main holds commits "
            "that it lacks",
        )

    def test_the_files_of_a_merge_hold_what_each_side_added_and_no_side_deleted(self):
        self.assertEqual(
            merge_set.merged_files(
                merge_base=["both", "gone_from_base", "gone_from_head"],
                base=["both", "gone_from_head", "new_in_base", "new_in_both"],
                head=["both", "gone_from_base", "new_in_both", "new_in_head"],
            ),
            ["both", "new_in_base", "new_in_both", "new_in_head"],
        )


class SyncAloneBaseChanges(unittest.TestCase):
    """A pull request that is alone, after `main` changed its project."""

    def setUp(self):
        self.github = FakeGitHub(self)
        self.nodes = self.github.open_pull_request(NODES_HUB, 368)
        self.github.base_changes_of[self.nodes.label] = [WALDO_CHANGED]

    def test_its_gate_is_pending_and_its_dashboard_says_why(self):
        sync(self.github)
        (comment,) = self.github.comments_on(self.nodes)
        self.assertEqual(
            self.github.gates(self.nodes),
            [merge_set.out_of_date_gate(self.nodes, WALDO_CHANGED, comment.url)],
        )
        self.assertIn(
            "this pull request is alone: its own merge button merges it once its CI "
            "is up to date.",
            comment.body,
        )
        self.assertIn(
            f"- {merge_set.base_changes_text(self.nodes, WALDO_CHANGED)}\n",
            comment.body,
        )
        self.assertIn("- [ ] <!-- merge-set:rerun -->", comment.body)
        self.assertNotIn("merge-set:merge ", comment.body)

    def test_a_merge_into_main_takes_its_green_gate_away(self):
        self.github.base_changes_of[self.nodes.label] = [None, WALDO_CHANGED]
        sync(self.github)
        self.assertEqual(self.github.gates(self.nodes)[-1].state, "success")
        self.assertEqual(self.github.comments, [])
        sync(self.github)
        self.assertEqual(self.github.gates(self.nodes)[-1].state, "pending")

    def test_a_second_sync_writes_nothing_new(self):
        sync(self.github)
        sync(self.github)
        self.assertEqual(len(self.github.gates(self.nodes)), 1)
        self.assertEqual(len(self.github.comments), 1)

    def tick_rerun(self, login="alice"):
        sync(self.github)
        self.github.updates[self.nodes.label] = merge_set.BranchUpdate("a" * 40, False)
        (comment,) = self.github.comments_on(self.nodes)
        self.github.tick(comment, Action.RERUN, login)
        sync(self.github)

    def test_the_re_run_merges_main_and_the_new_head_is_ready(self):
        self.tick_rerun()
        self.assertEqual(self.github.update_requests, [self.nodes.label])
        (report_text,) = self.github.reports_on(self.nodes)
        self.assertIn("Merged `main` into nodes-hub#368 at `aaaaaaa`", report_text)
        updated = self.github.pull_request(NODES_HUB, 368)
        self.assertEqual(self.github.gates(updated), [merge_set.alone_gate(SET_NAME)])
        self.assertEqual(
            self.github.dashboard_body(updated),
            merge_set.render_alone_dashboard(set_state(member(NODES_HUB, updated)), {}),
        )

    def test_another_user_gets_no_re_run(self):
        self.tick_rerun(login="mallory")
        self.assertEqual(self.github.update_requests, [])
        self.assertEqual(self.github.gates(self.nodes)[-1].state, "pending")
        (refusal,) = self.github.reports_on(self.nodes)
        self.assertTrue(refusal.startswith("@mallory, the bot did not re-run"))

    def test_the_other_pull_request_of_its_branch_keeps_its_green_gate(self):
        """The branch has a second pull request, into a branch that is not the
        integration branch, which the re-run leaves alone."""
        stacked = self.github.open_pull_request(NODES_HUB, 370, base_branch="other")
        self.tick_rerun()
        self.assertEqual(self.github.update_requests, [self.nodes.label])
        self.assertIsNone(self.github.dashboard(stacked))

    def test_a_pull_request_from_a_fork_gets_the_status_alone(self):
        fork = self.github.open_pull_request(NODES_HUB, 5, from_fork=True)
        self.github.base_changes_of[fork.label] = [WALDO_CHANGED]
        sync(self.github, head_repository="someone/nodes-hub", pull_request=5)
        self.assertEqual(
            self.github.gates(fork),
            [merge_set.out_of_date_gate(fork, WALDO_CHANGED, None)],
        )
        self.assertEqual(self.github.comments, [])

    def test_a_merged_private_member_stays_hidden_on_the_public_dashboard(self):
        private = self.github.open_pull_request(PRIVATE_NODES_HUB, 77)
        sync(self.github)
        self.github.merge_on_its_own(private)
        sync(self.github)
        body = self.github.dashboard_body(self.nodes)
        self.assertNotIn("private-nodes-hub", body)
        self.assertIn(merge_set.base_changes_text(self.nodes, WALDO_CHANGED), body)
        self.assertIn("- [ ] <!-- merge-set:rerun -->", body)

    def test_a_private_member_left_alone_stays_hidden_on_the_public_dashboard(self):
        private = self.github.open_pull_request(PRIVATE_NODES_HUB, 77)
        sync(self.github)
        self.github.base_changes_of[private.label] = [WALDO_CHANGED]
        self.github.merge_on_its_own(self.nodes)
        sync(self.github)
        body = self.github.dashboard_body(self.nodes)
        self.assertIn("once its CI is up to date.", body)
        self.assertNotIn("private-nodes-hub", body)
        self.assertNotIn("waldo", body)
        self.assertIn("`waldo`", self.github.dashboard_body(private))


class SyncBaseChangesOfASet(unittest.TestCase):
    def setUp(self):
        self.github = FakeGitHub(self)
        self.nodes = self.github.open_pull_request(NODES_HUB, 368)
        self.mcp = self.github.open_pull_request(CONTRACTS_HUB, 88)
        self.github.base_changes_of[self.nodes.label] = [WALDO_CHANGED]

    def tick(self, action):
        (comment,) = [
            comment
            for comment in self.github.comments_on(self.mcp)
            if comment.body.startswith(merge_set.DASHBOARD_MARKER)
        ]
        self.github.tick(comment, action)
        sync(self.github)

    def test_every_dashboard_names_the_change_and_offers_the_re_run(self):
        sync(self.github)
        for pr in (self.nodes, self.mcp):
            with self.subTest(pr=pr.label):
                body = self.github.dashboard_body(pr)
                self.assertIn(
                    f"- {merge_set.base_changes_text(self.nodes, WALDO_CHANGED)}\n", body
                )
                self.assertIn("| CI out of date |", body)
                self.assertIn("with Claude (1 pull request)", body)

    def test_the_set_does_not_merge(self):
        sync(self.github)
        self.tick(Action.MERGE)
        self.assertEqual(self.github.merged, [])
        self.assertIn("`main` changed `waldo`", self.github.reports_on(self.mcp)[0])

    def test_an_admin_does_not_merge_it_either(self):
        sync(self.github)
        self.github.make_admin("alice")
        self.tick(Action.MERGE)
        self.assertEqual(self.github.merged, [])

    def test_the_re_run_makes_the_set_ready(self):
        sync(self.github)
        self.github.updates[self.nodes.label] = merge_set.BranchUpdate("a" * 40, False)
        self.github.check_runs_of[(NODES_HUB.name, "a" * 40)] = [
            CheckRun(2, "test", 15368, True, "success")
        ]
        self.tick(Action.RERUN)
        self.assertEqual(self.github.update_requests, [self.nodes.label])
        self.assertIn("**Ready to merge.**", self.github.dashboard_body(self.mcp))

    def test_a_base_that_moves_right_before_the_merge_stops_it(self):
        """The bot reads the reports of the set, then `main` moves, and the
        check before the first merge finds the change."""
        self.github.base_changes_of[self.nodes.label] = [None]
        sync(self.github)
        self.github.base_changes_of[self.nodes.label] = [None, WALDO_CHANGED]
        self.tick(Action.MERGE)
        self.assertEqual(self.github.merged, [])
        self.assertIn("`main` changed `waldo`", self.github.reports_on(self.mcp)[0])
        for pr in (self.nodes, self.mcp):
            self.assertEqual(self.github.gates(pr)[-1].state, "pending")


class SyncOfAMovedBase(unittest.TestCase):
    def test_a_push_to_main_starts_a_sync_for_each_open_pull_request_into_it(self):
        github = FakeGitHub(self)
        github.open_pull_request(NODES_HUB, 1, head_branch="feat/a")
        github.open_pull_request(NODES_HUB, 2, head_branch="feat/b", from_fork=True)
        github.open_pull_request(NODES_HUB, 3, head_branch="feat/c", base_branch="feat/a")
        github.merge_on_its_own(
            github.open_pull_request(NODES_HUB, 4, head_branch="feat/d")
        )
        github.open_pull_request(CONTRACTS_HUB, 5)
        sync(github, branch="main")
        self.assertEqual(
            github.syncs_started,
            [
                ("nodes-hub", merge_set.RelaySubject(1, "feat/a", NODES_HUB.full_name)),
                ("nodes-hub", merge_set.RelaySubject(2, "feat/b", "someone/fork")),
            ],
        )
        self.assertEqual(github.statuses_of, {})

    def test_a_sync_that_does_not_start_keeps_no_other_from_its_own(self):
        for error in (
            ApiError("POST /secret", 502, "secret"),
            merge_set.MergeSetError("secret"),
            TimeoutError("secret"),
        ):
            with (
                self.subTest(error=type(error).__name__),
                patch("sys.stdout", io.StringIO()) as log,
            ):
                github = FakeGitHub(self)
                for number, branch in ((1, "feat/a"), (2, "feat/b"), (3, "feat/c")):
                    github.open_pull_request(NODES_HUB, number, head_branch=branch)
                github.sync_errors["feat/a"] = error
                with self.assertRaisesRegex(merge_set.MergeSetError, "1 syncs of"):
                    sync(github, branch="main")
                self.assertEqual(
                    [subject.branch for _, subject in github.syncs_started],
                    ["feat/b", "feat/c"],
                )
                self.assertTrue(log.getvalue().startswith("::warning::Could not start"))
                self.assertNotIn("secret", log.getvalue())

    def test_the_branch_main_of_a_fork_moves_no_base(self):
        github = FakeGitHub(self)
        github.open_pull_request(NODES_HUB, 1)
        fork = github.open_pull_request(NODES_HUB, 2, head_branch="main", from_fork=True)
        sync(github, branch="main", head_repository="someone/nodes-hub", pull_request=2)
        self.assertEqual(github.syncs_started, [])
        self.assertEqual(github.gates(fork)[-1].state, "success")


class SyncSet(unittest.TestCase):
    def setUp(self):
        self.github = FakeGitHub(self)
        self.peppy = self.github.open_pull_request(PEPPY, 512)
        self.nodes = self.github.open_pull_request(NODES_HUB, 88)

    def test_each_pull_request_of_a_set_gets_a_dashboard_and_a_pending_gate(self):
        sync(self.github)
        for pr in (self.peppy, self.nodes):
            with self.subTest(pr=pr.label):
                body = self.github.dashboard_body(pr)
                self.assertIn("**Ready to merge.**", body)
                (comment,) = self.github.comments_on(pr)
                self.assertEqual(
                    self.github.gates(pr),
                    [merge_set.member_gate(SET_NAME, comment.url)],
                )

    def test_a_second_sync_of_an_unchanged_set_writes_nothing(self):
        sync(self.github)
        bodies = [comment.body for comment in self.github.comments]
        sync(self.github)
        self.assertEqual([comment.body for comment in self.github.comments], bodies)
        self.assertEqual(len(self.github.gates(self.nodes)), 1)

    def test_a_pull_request_that_joins_a_set_loses_its_green_gate(self):
        self.github.pulls["peppy"].clear()
        del self.github.heads[("peppy", SET_NAME)]
        sync(self.github)
        self.assertEqual(self.github.gates(self.nodes)[-1].state, "success")
        self.github.open_pull_request(PEPPY, 512)
        sync(self.github, repository=PEPPY)
        self.assertEqual(self.github.gates(self.nodes)[-1].state, "pending")

    def test_the_dashboard_follows_what_blocks_the_set(self):
        self.github.decisions[self.nodes.label] = ReviewDecision.REVIEW_REQUIRED
        sync(self.github)
        self.assertIn(
            "nodes-hub#88 needs an approving review.",
            self.github.dashboard_body(self.peppy),
        )
        del self.github.decisions[self.nodes.label]
        sync(self.github)
        self.assertIn("**Ready to merge.**", self.github.dashboard_body(self.peppy))

    def test_the_dashboard_follows_the_ci_of_each_pull_request(self):
        self.github.ci_runs[self.peppy.label] = None
        running = ci_run_of(NODES_HUB, CheckState.RUNNING)
        self.github.ci_runs[self.nodes.label] = running
        sync(self.github)
        body = self.github.dashboard_body(self.nodes)
        self.assertIn(f"| `{self.peppy.head_commit[:7]}` | not started |", body)
        self.assertIn(
            f"| `{self.nodes.head_commit[:7]}` | [running]({running.url}) |", body
        )
        # The start of the peppy run and the end of the nodes-hub run each
        # start a sync, which writes every dashboard of the set again.
        self.github.ci_runs[self.peppy.label] = ci_run_of(PEPPY, CheckState.RUNNING)
        self.github.ci_runs[self.nodes.label] = replace(
            running, state=CheckState.FAILED
        )
        sync(self.github, repository=PEPPY)
        for pr in (self.peppy, self.nodes):
            with self.subTest(pr=pr.label):
                body = self.github.dashboard_body(pr)
                self.assertIn(
                    f"| `{self.peppy.head_commit[:7]}` "
                    f"| [running]({run_url(PEPPY, 10)}) |",
                    body,
                )
                self.assertIn(
                    f"| `{self.nodes.head_commit[:7]}` | [failed]({running.url}) |",
                    body,
                )

    def test_a_pull_request_behind_its_base_blocks_only_where_the_ruleset_is_strict(
        self,
    ):
        self.github.behind.add(self.nodes.label)
        sync(self.github)
        self.assertIn("**Ready to merge.**", self.github.dashboard_body(self.peppy))
        self.github.rules["nodes-hub"] = replace(RULES, strict=True)
        sync(self.github)
        self.assertIn(
            "nodes-hub#88 is behind `main`, and the ruleset of that branch requires it "
            "up to date: update the branch.",
            self.github.dashboard_body(self.peppy),
        )

    def test_the_bot_waits_while_github_computes_whether_a_pull_request_merges(self):
        self.github.merge_states[self.nodes.label] = [
            (None, "unknown"),
            (True, "blocked"),
        ]
        sync(self.github)
        self.assertEqual(self.github.sleeps, [merge_set.MERGE_STATE_INTERVAL_SECONDS])
        self.assertIn("**Ready to merge.**", self.github.dashboard_body(self.nodes))

    def test_a_dashboard_edited_during_the_run_is_left_for_the_next_sync(self):
        sync(self.github)
        self.github.decisions[self.nodes.label] = ReviewDecision.REVIEW_REQUIRED
        (comment,) = self.github.comments_on(self.peppy)
        ticked = comment.body.replace("- [ ]", "- [x]")
        self.github.edits_during_the_run[comment.id] = ticked
        sync(self.github)
        self.assertEqual(comment.body, ticked)


class SyncMerge(unittest.TestCase):
    def setUp(self):
        self.github = FakeGitHub(self)
        self.peppy = self.github.open_pull_request(PEPPY, 512)
        self.nodes = self.github.open_pull_request(NODES_HUB, 88)
        self.contracts = self.github.open_pull_request(CONTRACTS_HUB, 9)
        sync(self.github)

    def tick_merge(self, pr=None, login="alice"):
        (comment,) = self.github.comments_on(pr or self.nodes)
        self.github.tick(comment, Action.MERGE, login)
        sync(self.github)

    def test_a_ready_set_merges_in_order_with_a_report_on_each_pull_request(self):
        self.tick_merge()
        self.assertEqual(
            [label for label, _ in self.github.merged],
            ["peppy#512", "nodes-hub#88", "contracts-hub#9"],
        )
        self.assertIn(
            "Merged together with the set `feat/gripper-force`: Peppy-bot/nodes-hub#88, "
            "Peppy-bot/contracts-hub#9.",
            self.github.merged[0][1].message,
        )
        for pr in (self.peppy, self.nodes, self.contracts):
            with self.subTest(pr=pr.label):
                (report_text,) = self.github.reports_on(pr)
                self.assertTrue(
                    report_text.startswith(
                        "The set `feat/gripper-force` merged, as @alice asked:"
                    )
                )
                self.assertIn(
                    "Merged together: peppy#512, nodes-hub#88, contracts-hub#9.",
                    self.github.dashboard_body(pr),
                )
                self.assertEqual(
                    self.github.gates(pr)[-1],
                    merge_set.merging_gate(SET_NAME, "alice", RUN_URL),
                )

    def test_a_blocked_set_does_not_merge_and_the_box_is_cleared(self):
        self.github.check_runs_of[("contracts-hub", self.contracts.head_commit)] = [
            CheckRun(2, "test", 15368, False, None)
        ]
        self.tick_merge()
        self.assertEqual(self.github.merged, [])
        (refusal,) = self.github.reports_on(self.nodes)
        self.assertIn(
            "@alice, the set `feat/gripper-force` did not merge, because:", refusal
        )
        self.assertIn(
            "The required check `test` of contracts-hub#9 is running.", refusal
        )
        self.assertEqual(
            merge_set.ticked_actions(self.github.dashboard_body(self.nodes)), []
        )
        for pr in (self.peppy, self.nodes, self.contracts):
            self.assertEqual(self.github.gates(pr)[-1].state, "pending")

    def assert_refused(self, refusal_text):
        """The bot merged nothing, answered `refusal_text` on the pull request
        whose box was ticked, cleared the box and kept every gate blocked."""
        self.assertEqual(self.github.merged, [])
        (refusal,) = self.github.reports_on(self.nodes)
        self.assertEqual(refusal, refusal_text)
        self.assertEqual(
            merge_set.ticked_actions(self.github.dashboard_body(self.nodes)), []
        )
        for pr in (self.peppy, self.nodes, self.contracts):
            self.assertEqual(self.github.gates(pr)[-1].state, "pending")

    def test_an_author_without_write_access_to_a_repository_of_the_set_is_refused(
        self,
    ):
        self.github.permissions[("contracts-hub", "alice")] = "read"
        self.tick_merge(login="alice")
        self.assert_refused(
            "@alice, the bot did not merge the set for you: you have no write "
            f"access to contracts-hub. It does that only for {merge_set.WHO_MAY_ASK}.\n"
        )

    def test_a_user_with_write_access_who_opened_no_pull_request_is_refused(self):
        self.tick_merge(login="mallory")
        self.assert_refused(
            "@mallory, the bot did not merge the set for you: you did not open "
            "peppy#512, nodes-hub#88, contracts-hub#9. It does that only for "
            f"{merge_set.WHO_MAY_ASK}.\n"
        )

    def test_a_user_who_opened_no_pull_request_and_lacks_write_access_is_refused(
        self,
    ):
        self.github.permissions[("contracts-hub", "mallory")] = "read"
        self.tick_merge(login="mallory")
        self.assert_refused(
            "@mallory, the bot did not merge the set for you: you did not open "
            "peppy#512, nodes-hub#88, contracts-hub#9, and you have no write "
            f"access to contracts-hub. It does that only for {merge_set.WHO_MAY_ASK}.\n"
        )

    def test_the_author_of_some_pull_requests_of_the_set_alone_is_refused(self):
        self.contracts = self.github.set_author(self.contracts, "bob")
        self.tick_merge(login="alice")
        self.assert_refused(
            "@alice, the bot did not merge the set for you: you did not open "
            f"contracts-hub#9. It does that only for {merge_set.WHO_MAY_ASK}.\n"
        )

    def test_a_set_opened_by_two_users_merges_for_an_admin_alone(self):
        self.contracts = self.github.set_author(self.contracts, "bob")
        (on_peppy,) = self.github.comments_on(self.peppy)
        self.github.tick(on_peppy, Action.MERGE, "bob")
        self.tick_merge(login="alice")
        self.assertEqual(self.github.merged, [])
        (refusal,) = self.github.reports_on(self.peppy)
        self.assertIn("@bob, the bot did not merge the set for you", refusal)
        self.assertIn("@alice, the bot did not merge the set for you", refusal)
        self.github.make_admin("carol")
        self.tick_merge(login="carol")
        self.assertEqual(
            [label for label, _ in self.github.merged],
            ["peppy#512", "nodes-hub#88", "contracts-hub#9"],
        )

    def test_an_admin_merges_a_set_another_user_opened(self):
        self.github.make_admin("bob")
        self.tick_merge(login="bob")
        self.assertEqual(len(self.github.merged), 3)
        (report_text,) = self.github.reports_on(self.contracts)
        self.assertIn("merged, as @bob asked", report_text)

    def test_an_admin_of_some_repositories_who_opened_no_pull_request_is_refused(
        self,
    ):
        self.github.make_admin("bob", (PEPPY, NODES_HUB))
        self.tick_merge(login="bob")
        self.assert_refused(
            "@bob, the bot did not merge the set for you: you did not open "
            "peppy#512, nodes-hub#88, contracts-hub#9. It does that only for "
            f"{merge_set.WHO_MAY_ASK}.\n"
        )

    def test_a_refused_user_who_ticks_with_the_author_is_refused_and_not_named(
        self,
    ):
        (on_peppy,) = self.github.comments_on(self.peppy)
        self.github.tick(on_peppy, Action.MERGE, "mallory")
        self.tick_merge(login="alice")
        self.assertEqual(
            [label for label, _ in self.github.merged],
            ["peppy#512", "nodes-hub#88", "contracts-hub#9"],
        )
        refusal, report_text = self.github.reports_on(self.peppy)
        self.assertEqual(
            refusal,
            "@mallory, the bot did not merge the set for you: you did not open "
            "peppy#512, nodes-hub#88, contracts-hub#9. It does that only for "
            f"{merge_set.WHO_MAY_ASK}.\n",
        )
        self.assertTrue(
            report_text.startswith(
                "The set `feat/gripper-force` merged, as @alice asked:\n"
            )
        )
        for pr in (self.peppy, self.nodes, self.contracts):
            with self.subTest(pr=pr.label):
                self.assertEqual(
                    self.github.gates(pr)[-1],
                    merge_set.merging_gate(SET_NAME, "alice", RUN_URL),
                )

    def test_a_refused_user_who_ticks_with_the_author_is_not_named_in_a_refusal(
        self,
    ):
        self.github.check_runs_of[("contracts-hub", self.contracts.head_commit)] = [
            CheckRun(2, "test", 15368, False, None)
        ]
        (on_peppy,) = self.github.comments_on(self.peppy)
        self.github.tick(on_peppy, Action.MERGE, "mallory")
        self.tick_merge(login="alice")
        self.assertEqual(self.github.merged, [])
        (access_refusal,) = self.github.reports_on(self.peppy)
        self.assertTrue(access_refusal.startswith("@mallory, the bot did not merge"))
        (refusal,) = self.github.reports_on(self.nodes)
        self.assertTrue(
            refusal.startswith(
                "@alice, the set `feat/gripper-force` did not merge, because:"
            )
        )

    def test_a_box_no_user_ticked_is_cleared_without_a_merge(self):
        (comment,) = self.github.comments_on(self.nodes)
        self.github.tick(comment, Action.MERGE)
        comment.editor = None
        sync(self.github)
        self.assertEqual(self.github.merged, [])
        self.assertEqual(self.github.reports_on(self.nodes), [])
        self.assertEqual(merge_set.ticked_actions(comment.body), [])

    def test_an_admin_waiver_does_not_cover_another_unverified_rule(self):
        self.github.make_admin("alice")
        self.leave_unapproved(self.contracts)
        self.github.rules["contracts-hub"] = merge_set.parse_branch_rules(
            [
                {
                    "type": "pull_request",
                    "ruleset_id": APPROVAL_RULESET,
                    "parameters": {"required_approving_review_count": 1},
                },
                {"type": "required_deployments", "ruleset_id": 123},
            ]
        )
        self.tick_merge()
        self.assertEqual(self.github.merged, [])
        self.assertIn("required_deployments", self.github.reports_on(self.nodes)[0])

    def test_a_disallowed_method_on_the_last_pull_stops_the_whole_set(self):
        self.github.rules["contracts-hub"] = merge_set.parse_branch_rules(
            [
                {
                    "type": "pull_request",
                    "ruleset_id": 1,
                    "parameters": {"allowed_merge_methods": ["squash"]},
                }
            ]
        )
        self.tick_merge()
        self.assertEqual(self.github.merged, [])
        self.assertIn(
            "contracts-hub#9 does not allow", self.github.reports_on(self.nodes)[0]
        )

    def test_an_unconfirmed_gate_blocks_an_admin_before_the_first_merge(self):
        self.github.make_admin("alice")
        self.leave_unapproved(self.contracts)
        post = self.github.post_gate

        def delayed(pr, gate):
            if pr != self.contracts or gate.state != "success":
                post(pr, gate)

        with patch.object(self.github, "post_gate", delayed):
            self.tick_merge()
        self.assertEqual(self.github.merged, [])
        self.assertIn(
            "status of contracts-hub#9 does not confirm",
            self.github.reports_on(self.nodes)[0],
        )
        self.assertEqual(self.github.gate(self.peppy).state, "pending")

    def test_a_new_required_check_failure_is_not_hidden_by_an_admin_waiver(self):
        self.github.make_admin("alice")
        self.leave_unapproved(self.contracts)

        def fail_check():
            self.github.check_runs_of[("contracts-hub", self.contracts.head_commit)] = [
                CheckRun(2, "test", 15368, True, "failure")
            ]

        with patch.object(self.github, "refresh_protection", fail_check):
            self.tick_merge()
        self.assertEqual(self.github.merged, [])
        self.assertIn(
            "required check `test` of contracts-hub#9 failed",
            self.github.reports_on(self.nodes)[0],
        )

    def test_a_branch_joining_the_set_stops_every_merge(self):
        with patch.object(
            self.github,
            "refresh_protection",
            lambda: self.github.open_pull_request(PLATFORM, 17),
        ):
            self.tick_merge()
        self.assertEqual(self.github.merged, [])
        self.assertIn("Set membership", self.github.reports_on(self.nodes)[0])

    def test_an_approval_with_no_known_bypass_must_not_be_waived(self):
        self.github.make_admin("alice")
        self.leave_unapproved(self.contracts)
        self.github.rules["contracts-hub"] = replace(RULES, approval_rulesets=())
        self.tick_merge()
        self.assertEqual(self.github.merged, [])
        self.assertIn("cannot verify the bypass", self.github.reports_on(self.nodes)[0])

    def test_a_moved_base_stops_the_set_before_any_merge(self):
        def advance_base():
            self.github.pulls["contracts-hub"][0] = replace(
                self.contracts, base_commit="c" * 40
            )

        with patch.object(self.github, "refresh_protection", advance_base):
            self.tick_merge()
        self.assertEqual(self.github.merged, [])
        self.assertIn(
            "changed during the checks", self.github.reports_on(self.nodes)[0]
        )

    def test_a_gate_write_that_loses_its_response_restores_every_opened_gate(self):
        post = self.github.post_gate

        def lost_response(pr, gate):
            post(pr, gate)
            if pr == self.nodes and gate.state == "success":
                raise ApiError("POST gate", None, "timeout")

        with (
            patch.object(self.github, "post_gate", lost_response),
            self.assertRaises(ApiError),
        ):
            self.tick_merge()
        self.assertEqual(self.github.merged, [])
        for pr in (self.peppy, self.nodes, self.contracts):
            self.assertEqual(self.github.gate(pr).state, "pending")

        self.assertIn(RUN_URL, self.github.reports_on(self.nodes)[0])

    def test_a_failure_after_consuming_multiple_requests_notifies_each_requester(self):
        self.github.make_admin("bob")
        for pr, login in [(self.peppy, "alice"), (self.nodes, "bob")]:
            self.github.tick(self.github.comments_on(pr)[0], Action.MERGE, login)
        with (
            patch.object(
                merge_set, "read_reports", side_effect=ApiError("GET", 503, "offline")
            ),
            self.assertRaisesRegex(ApiError, "offline"),
        ):
            sync(self.github)
        for pr in (self.peppy, self.nodes):
            (report,) = self.github.reports_on(pr)
            self.assertIn(RUN_URL, report)
            self.assertIn("stopped with an error", report)
        sync(self.github)
        self.assertEqual(self.github.merged, [])

    def test_a_notification_failure_keeps_the_original_error(self):
        with (
            patch.object(
                self.github,
                "refresh_protection",
                side_effect=ApiError("GET", 503, "offline"),
            ),
            patch.object(
                self.github,
                "create_comment",
                side_effect=ApiError("POST", 403, "unavailable"),
            ),
            self.assertRaisesRegex(ApiError, "offline"),
        ):
            self.tick_merge()
        self.assertEqual(self.github.merged, [])

    def test_a_cleanup_error_does_not_leave_later_gates_green(self):
        post = self.github.post_gate

        def fail_first(pr, gate):
            if pr == self.peppy and gate.state == "pending":
                raise ApiError("POST gate", 503, "offline")
            post(pr, gate)

        self.github.merge_states[self.contracts.label] = [(True, "blocked")]
        with (
            patch.object(self.github, "post_gate", fail_first),
            self.assertRaisesRegex(MergeSetError, "restore.*peppy#512"),
        ):
            self.tick_merge()
        self.assertEqual(self.github.merged, [])
        for pr in (self.nodes, self.contracts):
            self.assertEqual(self.github.gate(pr).state, "pending")

    def test_late_merge_is_recorded_even_when_the_recheck_fails(self):
        merge = self.github.merge
        attempts = []

        def delayed(pr, message):
            attempts.append(pr)
            commit = merge(pr, message)
            if pr == self.nodes:
                raise MergeRefused("timeout", retryable=True)
            return commit

        with (
            patch.object(self.github, "merge", delayed),
            patch.object(
                self.github,
                "refresh_protection",
                side_effect=[None, TypeError("bad response"), None],
            ),
        ):
            self.tick_merge()
        self.assertEqual(attempts, [self.peppy, self.nodes, self.contracts])
        self.assertEqual(self.github.gate(self.nodes).state, "success")
        self.assertIn("nodes-hub#88 merged as", self.github.reports_on(self.peppy)[0])

    def test_withdrawn_merge_request_is_not_executed(self):
        comment = self.github.comments_on(self.nodes)[0]
        self.github.edits_during_the_run[comment.id] = comment.body
        self.tick_merge()
        self.assertEqual(self.github.merged, [])
        self.assertEqual(self.github.gate(self.peppy).state, "pending")

    def test_a_late_merge_does_not_hide_a_new_blocker_on_the_remaining_pull(self):
        merge = self.github.merge

        def delayed(pr, message):
            commit = merge(pr, message)
            if pr == self.nodes:
                self.github.decisions[self.contracts.label] = (
                    ReviewDecision.CHANGES_REQUESTED
                )
                raise MergeRefused("timeout", retryable=True)
            return commit

        with (
            patch.object(self.github, "merge", delayed),
            self.assertRaisesRegex(MergeSetError, "stopped at contracts-hub#9"),
        ):
            self.tick_merge()
        self.assertEqual(self.github.gate(self.nodes).state, "success")
        self.assertEqual(
            [label for label, _ in self.github.merged],
            [self.peppy.label, self.nodes.label],
        )
        report = self.github.reports_on(self.peppy)[0]
        self.assertIn("nodes-hub#88 merged as", report)
        self.assertIn("requested changes on contracts-hub#9", report)

    def test_a_failed_restore_does_not_lose_a_partial_report_or_replay_the_tick(self):
        post = self.github.post_gate

        def failed_restore(pr, gate):
            if pr == self.nodes and gate.state == "pending":
                raise ApiError("POST gate", 503, "offline")
            post(pr, gate)

        self.github.merge_refusals[self.nodes.label] = "Base branch was modified."
        with (
            patch.object(self.github, "post_gate", failed_restore),
            self.assertRaises(MergeSetError),
        ):
            self.tick_merge(pr=self.contracts)
        for pr in (self.peppy, self.nodes, self.contracts):
            report = self.github.reports_on(pr)[0]
            self.assertIn("peppy#512 merged as", report)
            self.assertIn("Base branch was modified.", report)
            self.assertIn("Failed to restore merge-set status on nodes-hub#88", report)
            self.assertNotIn("blocked again", report)
        self.assertEqual(
            merge_set.ticked_actions(self.github.dashboard_body(self.contracts)), []
        )
        self.github.merge_refusals.clear()
        sync(self.github)
        self.assertEqual([label for label, _ in self.github.merged], [self.peppy.label])

    def test_a_changed_pull_request_explains_the_blocker_on_the_dashboard(self):
        self.github.merge_states[self.contracts.label] = [(None, "changed")]
        sync(self.github)
        body = self.github.dashboard_body(self.contracts)
        self.assertIn("contracts-hub#9 changed during the merge checks", body)
        self.assertNotIn("has not yet computed", body)

    def test_transient_refusal_rechecks_the_remainder_without_replaying_a_merge(self):
        self.github.make_admin("alice")
        self.leave_unapproved(self.peppy, self.nodes, self.contracts)
        merge = self.github.merge
        attempts = []

        def transient(pr, message):
            attempts.append(pr)
            if pr == self.nodes and attempts.count(pr) == 1:
                raise MergeRefused("Protected branch update failed", retryable=True)
            return merge(pr, message)

        with patch.object(self.github, "merge", transient):
            self.tick_merge()
        self.assertEqual(attempts, [self.peppy, self.nodes, self.nodes, self.contracts])
        self.assertEqual(len(self.github.merged), 3)
        self.assertEqual(self.github.sleeps, [merge_set.MERGE_STATE_INTERVAL_SECONDS])

    def test_a_changed_review_stops_the_retry_and_blocks_the_remainder(self):
        merge = self.github.merge

        def transient(pr, message):
            if pr == self.nodes:
                self.github.decisions[self.contracts.label] = (
                    ReviewDecision.CHANGES_REQUESTED
                )
                raise MergeRefused("Protected branch update failed", retryable=True)
            return merge(pr, message)

        with (
            patch.object(self.github, "merge", transient),
            self.assertRaisesRegex(MergeSetError, "Retry stopped.*requested changes"),
        ):
            self.tick_merge()
        self.assertEqual([label for label, _ in self.github.merged], [self.peppy.label])
        for pr in (self.nodes, self.contracts):
            self.assertEqual(self.github.gate(pr).state, "pending")
            self.assertIn(
                "requested changes on contracts-hub#9", self.github.reports_on(pr)[0]
            )

    def test_a_persistent_rejection_fails_the_run_after_one_retry(self):
        with (
            patch.object(
                self.github,
                "merge",
                side_effect=MergeRefused("Rejected", retryable=True),
            ) as merge,
            self.assertRaisesRegex(MergeSetError, "stopped at peppy#512"),
        ):
            self.tick_merge()
        self.assertEqual(merge.call_count, 2)
        self.assertEqual(self.github.gate(self.peppy).state, "pending")
        self.assertEqual(
            merge_set.ticked_actions(self.github.dashboard_body(self.nodes)), []
        )

    def test_a_merge_that_github_refuses_part_way_stops_and_reports(self):
        self.github.merge_refusals[self.nodes.label] = "Base branch was modified."
        with self.assertRaisesRegex(merge_set.MergeSetError, "stopped at nodes-hub#88"):
            self.tick_merge()
        self.assertEqual([label for label, _ in self.github.merged], ["peppy#512"])
        (report_text,) = self.github.reports_on(self.contracts)
        self.assertIn(
            "- nodes-hub#88 did not merge: Base branch was modified.", report_text
        )
        self.assertIn("- contracts-hub#9 was not tried.", report_text)
        # The two that did not merge are blocked again, and the one that
        # merged stays in the set as merged.
        merged_row = (
            f"| peppy | [#512]({self.peppy.url}) | `{self.peppy.head_commit[:7]}` "
            "|  | merged |"
        )
        for pr in (self.nodes, self.contracts):
            with self.subTest(pr=pr.label):
                self.assertEqual(self.github.gates(pr)[-1].state, "pending")
                body = self.github.dashboard_body(pr)
                self.assertIn("| nodes-hub |", body)
                self.assertIn(merged_row, body)
                self.assertIn("Merge the 2 pull requests of this set together", body)
        self.assertEqual(
            self.github.dashboard_body(self.peppy),
            f"{merge_set.DASHBOARD_MARKER}\n### Set `{SET_NAME}`\n\n"
            "Merged together: peppy#512. Not merged: nodes-hub#88, contracts-hub#9.\n",
        )
        # The sync of the merge of peppy#512 writes the dashboard of the set
        # on it too.
        sync(self.github, repository=PEPPY, pull_request=512)
        self.assertEqual(
            self.github.dashboard_body(self.peppy),
            self.github.dashboard_body(self.nodes),
        )

    def test_a_merge_that_stops_blocks_the_rest_before_it_reads_the_set_again(self):
        self.github.merge_refusals[self.nodes.label] = "Base branch was modified."
        self.github.fail_reads_after_a_merge = True
        with self.assertRaises(ApiError):
            self.tick_merge()
        for pr in (self.nodes, self.contracts):
            with self.subTest(pr=pr.label):
                self.assertEqual(self.github.gates(pr)[-1].state, "pending")
                self.assertEqual(len(self.github.reports_on(pr)), 1)

    def test_the_pull_request_left_alone_by_a_partial_merge_merges_on_its_own(self):
        self.github.merge_refusals[self.contracts.label] = "Base branch was modified."
        with self.assertRaisesRegex(
            merge_set.MergeSetError, "stopped at contracts-hub#9"
        ):
            self.tick_merge()
        self.assertEqual(
            self.github.gates(self.contracts)[-1], merge_set.alone_gate(SET_NAME)
        )
        alone = (
            f"{merge_set.DASHBOARD_MARKER}\n### Set `{SET_NAME}`\n\n"
            f"No other repository has a change on the branch `{SET_NAME}` left to "
            f"merge, so [contracts-hub#9]({self.contracts.url}) is alone: its own "
            "merge button merges it.\n\n"
            f"Merged from the set: [peppy#512]({self.peppy.url}), "
            f"[nodes-hub#88]({self.nodes.url}).\n"
        )
        self.assertEqual(self.github.dashboard_body(self.contracts), alone)
        # The syncs of the merges write it on the pull requests that merged.
        sync(self.github, repository=PEPPY, pull_request=512)
        for pr in (self.peppy, self.nodes):
            with self.subTest(pr=pr.label):
                self.assertEqual(self.github.dashboard_body(pr), alone)

    def test_a_pull_request_github_does_not_merge_stops_the_set_before_any_merge(self):
        # A rule the bot does not read (a required deployment, say) blocks it.
        self.github.merge_states[self.contracts.label] = [(True, "blocked")]
        self.tick_merge()
        self.assertEqual(self.github.merged, [])
        self.assertEqual(
            self.github.sleeps,
            [merge_set.MERGE_STATE_INTERVAL_SECONDS]
            * (merge_set.MERGE_STATE_ATTEMPTS - 1),
        )
        (refusal,) = self.github.reports_on(self.nodes)
        self.assertIn(
            "GitHub does not merge contracts-hub#9 yet: its merge state is `blocked`.",
            refusal,
        )
        for pr in (self.peppy, self.nodes, self.contracts):
            self.assertEqual(self.github.gates(pr)[-1].state, "pending")

    def test_github_answering_from_before_the_green_gate_is_asked_again(self):
        self.github.merge_states[self.contracts.label] = [
            (True, "clean"),
            (True, "blocked"),
            (True, "clean"),
        ]
        self.tick_merge()
        self.assertEqual(len(self.github.merged), 3)

    def leave_unapproved(self, *pull_requests):
        # GitHub reports a pull request that lacks an approval as blocked.
        for pr in pull_requests:
            self.github.decisions[pr.label] = ReviewDecision.REVIEW_REQUIRED
            self.github.merge_states[pr.label] = [(True, "blocked")]

    def test_an_admin_merges_a_set_another_user_opened_that_lacks_approvals(self):
        self.leave_unapproved(self.nodes, self.contracts)
        self.github.make_admin("bob")
        self.tick_merge(login="bob")
        self.assertEqual(
            [label for label, _ in self.github.merged],
            ["peppy#512", "nodes-hub#88", "contracts-hub#9"],
        )
        (report_text,) = self.github.reports_on(self.peppy)
        self.assertIn("merged, as @bob asked", report_text)
        self.assertRegex(
            report_text, r"- nodes-hub#88 merged as `[0-9a-f]{7}` without an approval\."
        )

    def test_an_admin_merges_a_set_that_lacks_approvals(self):
        self.leave_unapproved(self.nodes, self.contracts)
        self.github.make_admin("alice")
        self.tick_merge()
        self.assertEqual(
            [label for label, _ in self.github.merged],
            ["peppy#512", "nodes-hub#88", "contracts-hub#9"],
        )
        # A pull request blocked for its approval alone is not asked again.
        self.assertEqual(self.github.sleeps, [])
        (report_text,) = self.github.reports_on(self.peppy)
        self.assertRegex(report_text, r"- peppy#512 merged as `[0-9a-f]{7}`\.\n")
        self.assertRegex(
            report_text, r"- nodes-hub#88 merged as `[0-9a-f]{7}` without an approval\."
        )
        self.assertRegex(
            report_text,
            r"- contracts-hub#9 merged as `[0-9a-f]{7}` without an approval\.",
        )

    def test_a_user_who_is_no_admin_does_not_merge_a_set_that_lacks_approvals(self):
        self.leave_unapproved(self.nodes)
        self.tick_merge()
        self.assertEqual(self.github.merged, [])
        (refusal,) = self.github.reports_on(self.nodes)
        self.assertIn("- nodes-hub#88 needs an approving review.", refusal)

    def test_an_admin_of_some_repositories_of_the_set_alone_is_no_admin_of_it(self):
        self.leave_unapproved(self.nodes)
        self.github.make_admin("alice", (PEPPY, NODES_HUB))
        self.tick_merge()
        self.assertEqual(self.github.merged, [])

    def test_an_admin_merges_nothing_of_a_set_whose_approval_the_app_cannot_bypass(
        self,
    ):
        # GitHub would merge peppy and refuse contracts-hub: the bot merges none.
        self.leave_unapproved(self.nodes, self.contracts)
        self.github.unbypassed.add(("contracts-hub", APPROVAL_RULESET))
        self.github.make_admin("alice")
        self.tick_merge()
        self.assertEqual(self.github.merged, [])
        (refusal,) = self.github.reports_on(self.nodes)
        self.assertIn(
            "- contracts-hub#9 needs an approving review. No admin merges it without "
            f"one: the merge-set App is not a bypass actor of the ruleset "
            f"`Ruleset {APPROVAL_RULESET}`.",
            refusal,
        )
        self.assertNotIn("nodes-hub#88", refusal)
        self.assertIn(
            "**What blocks the merge**", self.github.dashboard_body(self.nodes)
        )
        for pr in (self.peppy, self.nodes, self.contracts):
            self.assertEqual(self.github.gates(pr)[-1].state, "pending")

    def test_a_review_that_requests_changes_blocks_an_admin(self):
        self.github.decisions[self.nodes.label] = ReviewDecision.CHANGES_REQUESTED
        self.github.make_admin("alice")
        self.tick_merge()
        self.assertEqual(self.github.merged, [])
        (refusal,) = self.github.reports_on(self.nodes)
        self.assertIn("A reviewer requested changes on nodes-hub#88.", refusal)

    def test_an_admin_does_not_merge_an_approved_pull_request_github_blocks(self):
        # Another rule than the approval blocks it, which the admin does not waive.
        self.leave_unapproved(self.nodes)
        self.github.merge_states[self.contracts.label] = [(True, "blocked")]
        self.github.make_admin("alice")
        self.tick_merge()
        self.assertEqual(self.github.merged, [])
        (refusal,) = self.github.reports_on(self.nodes)
        self.assertIn("GitHub does not merge contracts-hub#9 yet", refusal)
        self.assertNotIn("nodes-hub#88", refusal)

    def test_two_users_who_tick_at_once_get_one_merge(self):
        self.github.make_admin("bob")
        (on_peppy,) = self.github.comments_on(self.peppy)
        self.github.tick(on_peppy, Action.MERGE, "bob")
        self.tick_merge(login="alice")
        self.assertEqual(len(self.github.merged), 3)
        (report_text,) = self.github.reports_on(self.contracts)
        self.assertIn("as @bob, @alice asked", report_text)


class SyncLibsAndPlatform(unittest.TestCase):
    """A set of public-peppy-libs, nodes-hub and platform: the hub run read
    nodes-hub at its head and the dev build of peppy `dev`, as peppy has no
    branch of the set. The libs open last, so the merge order is the bot's
    own."""

    def setUp(self):
        self.github = FakeGitHub(self)
        self.nodes = self.github.open_pull_request(NODES_HUB, 88)
        self.platform = self.github.open_pull_request(PLATFORM, 52)
        self.libs = self.github.open_pull_request(PUBLIC_PEPPY_LIBS, 160)
        tested = TestedSet(
            hubs={"nodes-hub": TestedRef("checkout", self.nodes.head_commit)},
            peppy=TestedRef("dev", commit(PEPPY, "dev")),
        )
        self.github.runs[self.nodes.label] = [
            recorded_run(NODES_HUB, 10, records=[JobRecord("check-index", tested)])
        ]
        sync(self.github)

    def test_the_set_is_ready_when_the_hub_runs_read_the_head_of_each_hub(self):
        for pr in (self.libs, self.nodes, self.platform):
            with self.subTest(pr=pr.label):
                body = self.github.dashboard_body(pr)
                self.assertIn("**Ready to merge.**", body)
                self.assertIn(f"| public-peppy-libs | [#160]({self.libs.url}) |", body)
                if pr == self.platform:
                    self.assertIn(f"| platform | [#52]({self.platform.url}) |", body)
                else:
                    self.assertNotIn("platform", body)
                    self.assertIn("1 private repository is part of this set.", body)
                    self.assertIn("Merge the 3 pull requests", body)
                self.assertNotIn("CI out of date", body)
                self.assertEqual(self.github.gates(pr)[-1].state, "pending")

    def test_the_set_merges_the_libs_before_the_hubs_and_squashes_platform_last(self):
        (comment,) = self.github.comments_on(self.platform)
        self.github.tick(comment, Action.MERGE, "alice")
        sync(self.github)
        self.assertEqual(
            [(label, merged.method) for label, merged in self.github.merged],
            [
                ("public-peppy-libs#160", MergeMethod.MERGE),
                ("nodes-hub#88", MergeMethod.MERGE),
                ("platform#52", MergeMethod.SQUASH),
            ],
        )


class MixedVisibility(unittest.TestCase):
    def setUp(self):
        self.github = FakeGitHub(self)
        self.public = self.github.open_pull_request(PEPPY, 7)
        self.private = self.github.open_pull_request(PLATFORM, 91)
        sync(self.github)

    def request(self, action, login="alice"):
        self.github.tick(self.github.comments_on(self.public)[0], action, login)
        sync(self.github)

    def assert_public(self):
        text = "".join(c.body for c in self.github.comments_on(self.public))
        for hidden in ("platform", "#91", self.private.head_commit[:7], "internal error"):
            self.assertNotIn(hidden, text)
        return text

    def test_a_private_blocker_counts_even_when_its_row_is_hidden(self):
        hub = self.github.open_pull_request(PRIVATE_NODES_HUB, 64, draft=True)
        self.github.decisions[self.private.label] = ReviewDecision.CHANGES_REQUESTED
        self.github.reviews_of[hub.label] = [
            review(1, hub.head_commit, author=REVIEWER, state="APPROVED")
        ]
        sync(self.github)
        self.request(Action.MERGE)
        self.assertEqual(self.github.merged, [])
        self.assertEqual(self.github.gate(self.public).state, "pending")
        text = self.assert_public()
        self.assertIn(self.public.url, text)
        self.assertIn("2 private repositories are part of this set.", text)
        self.assertIn("**Merge blocked.**", text)
        self.assertNotIn(hub.repository.name, text)
        self.assertNotIn(hub.head_commit[:7], text)
        private = self.github.dashboard_body(hub)
        self.assertIn(self.private.url, private)
        self.assertIn(run_url(PLATFORM, 10), private)
        self.assertIn(self.private.label, private)

    def test_a_private_branch_from_an_earlier_set_has_no_public_note(self):
        self.github.close_and_delete_the_branch(self.private, MERGED_BEFORE_THE_SET)
        self.github.heads[PLATFORM.name, SET_NAME] = self.private.head_commit
        self.github.open_pull_request(PUBLIC_PEPPY_LIBS, 17)
        sync(self.github)
        self.assertIn("### OpenCodeReview", self.assert_public())

    def test_a_private_merge_stays_hidden_when_one_pull_request_is_left(self):
        self.github.merge_on_its_own(self.private)
        sync(self.github)
        self.assertIn("own merge button", self.assert_public())
        self.assertIn(self.private.link, self.github.dashboard_body(self.private))
        self.assertEqual(self.github.gate(self.public).state, "success")

    def test_a_private_merge_failure_is_only_detailed_on_private_pull_requests(self):
        self.github.merge_refusals[self.private.label] = "internal error"
        with patch("sys.stdout", io.StringIO()) as log, self.assertRaises(MergeSetError):
            self.request(Action.MERGE)
        self.assertIn("merge stopped", self.assert_public())
        self.assertNotIn("internal error", log.getvalue())
        self.assertNotIn(self.private.label, log.getvalue())
        self.assertIn("internal error", self.github.reports_on(self.private)[0])

    def test_public_commits_and_merge_reports_omit_private_members(self):
        self.request(Action.MERGE)
        (_, public), (_, private) = self.github.merged
        self.assertNotIn(self.private.reference, public.message)
        self.assertIn(SET_NAME, public.message)
        self.assertIn(self.public.reference, private.message)
        self.assertIn("The set merged.", self.assert_public())
        self.assertIn(self.private.label, self.github.reports_on(self.private)[0])

    def test_an_access_refusal_and_a_failed_approval_reveal_no_private_details(self):
        self.github.add_team_member("peppy-core-devs", "bob")
        self.github.decisions[self.private.label] = ReviewDecision.REVIEW_REQUIRED
        self.github.approve_refusals[self.private.label] = "internal error"
        sync(self.github)
        self.request(Action.MERGE, "mallory")
        self.request(Action.APPROVE, "bob")
        text = self.assert_public()
        self.assertIn("Access denied", text)
        self.assertIn("approval request added 0 reviews", text)
        self.assertEqual(self.github.approved, [])

    def stale_private_run(self):
        hub = self.github.open_pull_request(PRIVATE_NODES_HUB, 64)
        tested = TestedSet(
            hubs={hub.repository.name: TestedRef("checkout", hub.head_commit)},
            peppy=TestedRef(SET_NAME, commit(PEPPY, "old")),
        )
        run = recorded_run(
            hub.repository, 84, records=[JobRecord("check-index", tested)]
        )
        self.github.runs[hub.label] = [run]
        sync(self.github)
        return hub, run

    def test_a_private_run_can_be_restarted_without_publishing_its_link(self):
        _, run = self.stale_private_run()
        self.request(Action.RERUN)
        self.assertIn("CI runs restarted: 1", self.assert_public())
        self.assertNotIn(run.url, self.github.reports_on(self.public)[0])

    def test_a_rerun_reports_skipped_and_pushed_heads_separately(self):
        hub, _ = self.stale_private_run()
        self.github.updates[hub.label] = merge_set.UpdateRefused("internal error")
        self.request(Action.RERUN)
        report = self.github.reports_on(self.public)[-1]
        self.assertIn("Failed or skipped updates and reruns: 1", report)
        self.github.updates[hub.label] = merge_set.BranchUpdate("b" * 40, False)
        self.request(Action.RERUN)
        report = self.github.reports_on(self.public)[-1]
        self.assertIn("Branches pushed for fresh CI: 1", report)
        self.assertIn("Failed or skipped updates and reruns: 0", report)
        self.assertNotIn(hub.repository.name, self.assert_public())


class WaivableChecks(unittest.TestCase):
    """The required checks of a report that an admin waives: those that have
    not passed and that only rulesets the App bypasses require."""

    def setUp(self):
        self.github = FakeGitHub(self)
        self.platform = self.github.open_pull_request(PLATFORM, 52)
        self.github.rules["platform"] = OCR_RULES
        self.state = set_state(member(PLATFORM, self.platform))

    def pass_ocr(self):
        self.github.statuses_of[("platform", self.platform.head_commit)] = [
            CommitStatus("open-code-review", "success", "", None, "github-actions[bot]")
        ]

    def read(self):
        return merge_set.read_report(self.github, self.state, self.platform)

    def test_a_check_that_only_a_bypassed_ruleset_requires_is_waivable(self):
        report_of = self.read()
        self.assertIn((OCR_CHECK, CheckState.MISSING), report_of.checks)
        self.assertEqual(report_of.waivable_checks, (OCR_CHECK,))
        self.assertEqual(self.github.bypasses_asked, [("platform", OCR_RULESET)])

    def test_the_bypass_is_not_asked_for_a_check_that_passed(self):
        self.pass_ocr()
        report_of = self.read()
        self.assertEqual(report_of.waivable_checks, ())
        self.assertEqual(self.github.bypasses_asked, [])

    def test_a_check_that_an_unbypassed_ruleset_also_requires_is_not_waivable(self):
        self.github.rules["platform"] = replace(
            OCR_RULES,
            required_checks={
                TEST_CHECK: (CI_RULESET,),
                OCR_CHECK: (OCR_RULESET, CI_RULESET),
            },
        )
        self.assertEqual(self.read().waivable_checks, ())

    def test_a_failed_check_of_the_ci_is_not_waivable(self):
        self.pass_ocr()
        self.github.check_runs_of[("platform", self.platform.head_commit)] = [
            CheckRun(2, "test", 15368, True, "failure")
        ]
        report_of = self.read()
        self.assertIn((TEST_CHECK, CheckState.FAILED), report_of.checks)
        self.assertEqual(report_of.waivable_checks, ())
        self.assertEqual(self.github.bypasses_asked, [("platform", CI_RULESET)])

    def test_only_the_bot_creators_of_a_check_that_names_an_app_are_looked_up(self):
        self.github.statuses_of[("platform", self.platform.head_commit)] = [
            CommitStatus("open-code-review", "success", "forged", None, "mallory"),
            CommitStatus("lint", "success", "", None, "linter[bot]"),
            CommitStatus(
                "open-code-review", "pending", "", None, "github-actions[bot]"
            ),
            CommitStatus(
                "open-code-review", "pending", "", None, "github-actions[bot]"
            ),
        ]
        report_of = self.read()
        self.assertIn((OCR_CHECK, CheckState.RUNNING), report_of.checks)
        self.assertEqual(self.github.apps_asked, ["github-actions"])

    def test_a_check_that_no_ruleset_names_is_not_waivable(self):
        self.github.rules["platform"] = replace(
            OCR_RULES, required_checks={TEST_CHECK: (CI_RULESET,), OCR_CHECK: ()}
        )
        self.assertEqual(self.read().waivable_checks, ())


class SyncMergeWithAWaivableCheck(unittest.TestCase):
    """A set of peppy and platform, whose `open-code-review` only a ruleset
    that the App bypasses requires and has not reported on platform#52.
    GitHub reports that pull request as blocked."""

    def setUp(self):
        self.github = FakeGitHub(self)
        self.peppy = self.github.open_pull_request(PEPPY, 512)
        self.platform = self.github.open_pull_request(PLATFORM, 52)
        self.github.rules["platform"] = OCR_RULES
        self.github.merge_states[self.platform.label] = [(True, "blocked")]
        sync(self.github)

    def tick_merge(self, login="alice"):
        (comment,) = self.github.comments_on(self.platform)
        self.github.tick(comment, Action.MERGE, login)
        sync(self.github)

    def test_the_dashboard_says_the_set_is_ready_for_an_admin(self):
        body = self.github.dashboard_body(self.platform)
        self.assertIn("**Ready to merge for an admin.**", body)
        self.assertIn(
            "- The required check `open-code-review` of platform#52 has not "
            "reported yet.",
            body,
        )

    def test_an_admin_merges_the_set_without_the_check(self):
        self.github.make_admin("alice")
        self.tick_merge()
        self.assertEqual(
            [label for label, _ in self.github.merged], ["peppy#512", "platform#52"]
        )
        # A pull request blocked for a waived check alone is not asked again.
        self.assertEqual(self.github.sleeps, [])
        (report_text,) = self.github.reports_on(self.platform)
        self.assertRegex(report_text, r"- peppy#512 merged as `[0-9a-f]{7}`\.\n")
        self.assertRegex(
            report_text,
            r"- platform#52 merged as `[0-9a-f]{7}` without the required check "
            r"`open-code-review`\.",
        )

    def test_an_admin_merges_a_pull_request_that_lacks_an_approval_and_the_check(
        self,
    ):
        self.github.decisions[self.platform.label] = ReviewDecision.REVIEW_REQUIRED
        self.github.make_admin("alice")
        self.tick_merge()
        self.assertEqual(
            [label for label, _ in self.github.merged], ["peppy#512", "platform#52"]
        )
        (report_text,) = self.github.reports_on(self.platform)
        self.assertRegex(
            report_text,
            r"- platform#52 merged as `[0-9a-f]{7}` without an approval and the "
            r"required check `open-code-review`\.",
        )

    def test_a_user_who_is_no_admin_does_not_merge_the_set(self):
        self.tick_merge()
        self.assertEqual(self.github.merged, [])
        (refusal,) = self.github.reports_on(self.platform)
        self.assertIn(
            "- The required check `open-code-review` of platform#52 has not "
            "reported yet.",
            refusal,
        )
        for pr in (self.peppy, self.platform):
            self.assertEqual(self.github.gates(pr)[-1].state, "pending")

    def post_ocr(self, creator):
        self.github.statuses_of[("platform", self.platform.head_commit)] = [
            CommitStatus("open-code-review", "success", "", None, creator)
        ]
        self.github.merge_states[self.platform.label] = [(True, "clean")]

    def test_a_user_who_is_no_admin_does_not_merge_with_a_forged_status(self):
        self.post_ocr("mallory")
        self.tick_merge()
        self.assertEqual(self.github.merged, [])
        (refusal,) = self.github.reports_on(self.platform)
        self.assertIn(
            "- The required check `open-code-review` of platform#52 has not "
            "reported yet.",
            refusal,
        )

    def test_a_user_who_is_no_admin_merges_once_the_app_reports_the_check(self):
        self.post_ocr("github-actions[bot]")
        self.tick_merge()
        self.assertEqual(
            [label for label, _ in self.github.merged], ["peppy#512", "platform#52"]
        )

    def test_an_admin_does_not_merge_when_an_unbypassed_ruleset_requires_the_check(
        self,
    ):
        self.github.rules["platform"] = replace(
            OCR_RULES,
            required_checks={
                TEST_CHECK: (CI_RULESET,),
                OCR_CHECK: (OCR_RULESET, CI_RULESET),
            },
        )
        self.github.make_admin("alice")
        self.tick_merge()
        self.assertEqual(self.github.merged, [])
        (refusal,) = self.github.reports_on(self.platform)
        self.assertIn(
            "- The required check `open-code-review` of platform#52 has not "
            "reported yet.",
            refusal,
        )

    def test_an_admin_does_not_merge_when_a_check_of_the_ci_failed(self):
        self.github.check_runs_of[("platform", self.platform.head_commit)] = [
            CheckRun(2, "test", 15368, True, "failure")
        ]
        self.github.make_admin("alice")
        self.tick_merge()
        self.assertEqual(self.github.merged, [])
        (refusal,) = self.github.reports_on(self.platform)
        self.assertIn("The required check `test` of platform#52 failed.", refusal)
        self.assertNotIn("open-code-review", refusal)


class SyncMergedOnItsOwn(unittest.TestCase):
    """peppy#512, nodes-hub#88 and launchers-hub#132 form a set, and
    launchers-hub#132 merges on its own, by its merge button. GitHub deletes
    its branch."""

    def setUp(self):
        self.github = FakeGitHub(self)
        self.peppy = self.github.open_pull_request(PEPPY, 512)
        self.nodes = self.github.open_pull_request(NODES_HUB, 88)
        self.launchers = self.github.open_pull_request(LAUNCHERS_HUB, 132)
        sync(self.github)
        self.launchers = self.github.merge_on_its_own(self.launchers)
        sync(self.github, repository=LAUNCHERS_HUB, pull_request=132)

    def tick_merge(self, pr):
        (comment,) = self.github.comments_on(pr)
        self.github.tick(comment, Action.MERGE)
        sync(self.github, repository=pr.repository, pull_request=pr.number)

    def test_it_stays_in_every_dashboard_of_the_set_as_merged(self):
        body = self.github.dashboard_body(self.nodes)
        self.assertIn(
            f"| launchers-hub | [#132]({self.launchers.url}) "
            f"| `{self.launchers.head_commit[:7]}` |  | merged |",
            body,
        )
        self.assertIn("**Ready to merge.**", body)
        self.assertIn("Merge the 2 pull requests of this set together", body)
        for pr in (self.peppy, self.launchers):
            with self.subTest(pr=pr.label):
                self.assertEqual(self.github.dashboard_body(pr), body)
        for pr in (self.peppy, self.nodes):
            with self.subTest(pr=pr.label):
                self.assertEqual(self.github.gates(pr)[-1].state, "pending")
        # The head that merged gets no gate after the merge.
        self.assertEqual(len(self.github.gates(self.launchers)), 1)

    def test_the_rest_of_the_set_merges_and_names_it(self):
        self.tick_merge(self.nodes)
        self.assertEqual(
            [label for label, _ in self.github.merged], ["peppy#512", "nodes-hub#88"]
        )
        merged = (
            f"{merge_set.DASHBOARD_MARKER}\n### Set `{SET_NAME}`\n\n"
            "Merged together: peppy#512, nodes-hub#88. Merged before them: "
            "launchers-hub#132.\n"
        )
        for pr in (self.peppy, self.nodes, self.launchers):
            with self.subTest(pr=pr.label):
                self.assertEqual(self.github.dashboard_body(pr), merged)
                (report_text,) = self.github.reports_on(pr)
                self.assertTrue(
                    report_text.startswith(
                        f"The set `{SET_NAME}` merged, as @alice asked:"
                    )
                )
        # The set has no open pull request left, so the next sync writes
        # nothing.
        sync(self.github)
        self.assertEqual(self.github.dashboard_body(self.launchers), merged)

    def test_a_box_ticked_on_the_pull_request_that_merged_merges_the_rest(self):
        self.tick_merge(self.launchers)
        self.assertEqual(
            [label for label, _ in self.github.merged], ["peppy#512", "nodes-hub#88"]
        )
        (report_text,) = self.github.reports_on(self.launchers)
        self.assertIn("- nodes-hub#88 merged as", report_text)

    def test_a_hub_run_that_ran_an_older_commit_of_it_is_out_of_date(self):
        old = TestedRef(SET_NAME, commit(LAUNCHERS_HUB, "old"))
        tested = TestedSet(
            hubs={
                "nodes-hub": TestedRef("checkout", self.nodes.head_commit),
                "launchers-hub": old,
            },
            peppy=TestedRef(SET_NAME, self.peppy.head_commit),
        )
        self.github.runs[self.nodes.label] = [
            recorded_run(NODES_HUB, 10, records=[JobRecord("check-index", tested)])
        ]
        sync(self.github)
        body = self.github.dashboard_body(self.nodes)
        self.assertIn(
            f"launchers-hub at `{SET_NAME}` `{old.commit[:7]}`, and its branch of "
            f"the set merged at `{self.launchers.head_commit[:7]}`: re-run it.",
            body,
        )
        self.assertIn("| CI out of date |", body)
        self.assertIn(
            "Re-run the out-of-date CI of this set and automatically fix conflicts with Claude (1 pull request)",
            body,
        )
        # The re-run reads main, which holds the merge of launchers-hub#132.
        main = TestedRef("main", commit(LAUNCHERS_HUB, "main"))
        self.github.held.add(("launchers-hub", main.commit, self.launchers.head_commit))
        rerun = replace(tested, hubs={**tested.hubs, "launchers-hub": main})
        self.github.runs[self.nodes.label] = [
            recorded_run(NODES_HUB, 10, records=[JobRecord("check-index", rerun)])
        ]
        sync(self.github)
        self.assertIn("**Ready to merge.**", self.github.dashboard_body(self.nodes))


class SyncApprove(unittest.TestCase):
    def setUp(self):
        self.github = FakeGitHub(self)
        self.peppy = self.github.open_pull_request(PEPPY, 512, author="alice")
        self.nodes = self.github.open_pull_request(NODES_HUB, 88, author="alice")
        self.github.decisions[self.peppy.label] = ReviewDecision.REVIEW_REQUIRED
        self.github.decisions[self.nodes.label] = ReviewDecision.REVIEW_REQUIRED
        sync(self.github)

    def test_a_core_dev_approves_all_unapproved_pull_requests_with_one_tick(self):
        self.github.add_team_member("peppy-core-devs", "bob")
        dashboard = self.github.comments_on(self.peppy)[0]
        self.github.tick(dashboard, Action.APPROVE, login="bob")
        sync(self.github)

        expected_body = f"Approved for the set `{SET_NAME}`, as @bob asked."
        self.assertEqual(
            self.github.approved,
            [
                (self.peppy.label, self.peppy.head_commit, expected_body),
                (self.nodes.label, self.nodes.head_commit, expected_body),
            ],
        )
        self.assertEqual(
            self.github.reports_on(self.peppy),
            [
                f"@bob, the approval of the set `{SET_NAME}`:\n\n"
                f"- peppy#512 approved at `{self.peppy.head_commit[:7]}`, as @bob asked.\n"
                f"- nodes-hub#88 approved at `{self.nodes.head_commit[:7]}`, as @bob asked.\n"
            ],
        )
        self.assertIn("**Ready to merge.**", self.github.dashboard_body(self.peppy))
        self.assertNotIn("merge-set:approve", self.github.dashboard_body(self.peppy))

    def test_a_super_admin_approves_remaining_pull_requests_after_approving_one_natively(
        self,
    ):
        self.github.add_team_member("peppy-super-admin", "carol")
        self.github.decisions[self.peppy.label] = ReviewDecision.APPROVED
        sync(self.github)
        dashboard = self.github.comments_on(self.peppy)[0]
        self.github.tick(dashboard, Action.APPROVE, login="carol")
        sync(self.github)

        self.assertEqual(
            self.github.approved,
            [
                (
                    self.nodes.label,
                    self.nodes.head_commit,
                    f"Approved for the set `{SET_NAME}`, as @carol asked.",
                )
            ],
        )
        self.assertEqual(
            self.github.reports_on(self.peppy),
            [
                f"@carol, the approval of the set `{SET_NAME}`:\n\n"
                "- peppy#512 is already approved.\n"
                f"- nodes-hub#88 approved at `{self.nodes.head_commit[:7]}`, as @carol asked.\n"
            ],
        )

    def test_a_user_outside_the_approval_teams_is_refused(self):
        dashboard = self.github.comments_on(self.peppy)[0]
        self.github.tick(dashboard, Action.APPROVE, login="alice")
        sync(self.github)

        self.assertEqual(self.github.approved, [])
        self.assertEqual(
            self.github.reports_on(self.peppy),
            [
                "@alice, the bot did not approve the pull requests of the set for you: "
                f"you are not {merge_set.WHO_MAY_APPROVE}.\n"
            ],
        )
        self.assertIn("merge-set:approve", self.github.dashboard_body(self.peppy))

    def test_a_core_dev_cannot_self_approve_their_own_pull_request(self):
        self.github.add_team_member("peppy-core-devs", "bob")
        self.peppy = self.github.set_author(self.peppy, "bob")
        dashboard = self.github.comments_on(self.peppy)[0]
        self.github.tick(dashboard, Action.APPROVE, login="bob")
        sync(self.github)

        self.assertEqual(
            self.github.approved,
            [
                (
                    self.nodes.label,
                    self.nodes.head_commit,
                    f"Approved for the set `{SET_NAME}`, as @bob asked.",
                )
            ],
        )
        self.assertIn(
            "- peppy#512 was not approved: @bob opened it.",
            self.github.reports_on(self.peppy)[0],
        )
        self.assertIn(
            f"- nodes-hub#88 approved at `{self.nodes.head_commit[:7]}`, as @bob asked.",
            self.github.reports_on(self.peppy)[0],
        )

    def test_two_approvers_let_the_non_author_approve_the_other_approvers_pull_request(
        self,
    ):
        self.github.add_team_member("peppy-core-devs", "bob")
        self.github.add_team_member("peppy-super-admin", "carol")
        self.peppy = self.github.set_author(self.peppy, "bob")
        self.github.tick(self.github.comments_on(self.peppy)[0], Action.APPROVE, "bob")
        self.github.tick(
            self.github.comments_on(self.nodes)[0], Action.APPROVE, "carol"
        )
        sync(self.github)

        self.assertEqual(
            self.github.approved,
            [
                (
                    self.peppy.label,
                    self.peppy.head_commit,
                    f"Approved for the set `{SET_NAME}`, as @carol asked.",
                ),
                (
                    self.nodes.label,
                    self.nodes.head_commit,
                    f"Approved for the set `{SET_NAME}`, as @bob, @carol asked.",
                ),
            ],
        )

    def test_a_refused_user_does_not_block_an_allowed_approver_in_the_same_sync(self):
        self.github.add_team_member("peppy-core-devs", "bob")
        self.github.tick(
            self.github.comments_on(self.peppy)[0], Action.APPROVE, "alice"
        )
        self.github.tick(self.github.comments_on(self.nodes)[0], Action.APPROVE, "bob")
        sync(self.github)

        self.assertEqual(len(self.github.approved), 2)
        self.assertIn("did not approve", self.github.reports_on(self.peppy)[0])
        self.assertIn("@bob, the approval of the set", self.github.reports_on(self.nodes)[0])

    def test_drafts_wrong_bases_changes_requested_and_existing_bot_approvals_are_skipped(
        self,
    ):
        self.github.add_team_member("peppy-core-devs", "bob")
        contracts = self.github.open_pull_request(
            CONTRACTS_HUB, 9, author="alice", draft=True
        )
        launchers = self.github.open_pull_request(
            LAUNCHERS_HUB, 11, author="alice", base_branch="other"
        )
        platform = self.github.open_pull_request(PLATFORM, 52, author="alice")
        self.github.decisions[contracts.label] = ReviewDecision.REVIEW_REQUIRED
        self.github.decisions[launchers.label] = ReviewDecision.REVIEW_REQUIRED
        self.github.decisions[platform.label] = ReviewDecision.CHANGES_REQUESTED
        self.github.reviews_of[self.nodes.label] = [
            review(1, self.nodes.head_commit, author=REVIEWER, state="APPROVED")
        ]
        sync(self.github)
        dashboard = self.github.comments_on(platform)[0]
        self.github.tick(dashboard, Action.APPROVE, login="bob")
        sync(self.github)

        self.assertEqual([item[0] for item in self.github.approved], [self.peppy.label])
        report_text = self.github.reports_on(platform)[0]
        self.assertIn("- contracts-hub#9 was not approved: it is a draft.", report_text)
        self.assertIn(
            "- launchers-hub#11 was not approved: it targets `other`, not `main`.",
            report_text,
        )
        self.assertIn(
            "- nodes-hub#88 already has a bot approval and changes a file with a code owner",
            report_text,
        )
        self.assertIn(
            "- platform#52 was not approved: a reviewer requested changes on it.",
            report_text,
        )

    def test_a_pull_request_with_a_code_owner_reports_that_it_still_needs_that_owner(
        self,
    ):
        self.github.add_team_member("peppy-core-devs", "bob")
        self.github.codeowner_pulls.add(self.nodes.label)
        dashboard = self.github.comments_on(self.peppy)[0]
        self.github.tick(dashboard, Action.APPROVE, login="bob")
        sync(self.github)

        report_text = self.github.reports_on(self.peppy)[0]
        self.assertIn(
            f"- nodes-hub#88 approved at `{self.nodes.head_commit[:7]}`, as @bob asked "
            "(changes a file with a code owner, so it also needs the approval of that owner).",
            report_text,
        )
        self.assertNotIn("merge-set:approve", self.github.dashboard_body(self.peppy))

    def test_an_api_error_on_one_pull_request_is_reported_and_other_pull_requests_still_approve(
        self,
    ):
        self.github.add_team_member("peppy-core-devs", "bob")
        self.github.approve_refusals[self.peppy.label] = "Commit is not part of the pull request"
        dashboard = self.github.comments_on(self.peppy)[0]
        self.github.tick(dashboard, Action.APPROVE, login="bob")
        sync(self.github)

        self.assertEqual([item[0] for item in self.github.approved], [self.nodes.label])
        report_text = self.github.reports_on(self.peppy)[0]
        self.assertIn(
            "- peppy#512 was not approved: Commit is not part of the pull request",
            report_text,
        )
        self.assertIn(
            f"- nodes-hub#88 approved at `{self.nodes.head_commit[:7]}`, as @bob asked.",
            report_text,
        )

    def test_a_merge_set_approval_stays_when_a_new_commit_is_pushed(self):
        self.github.add_team_member("peppy-core-devs", "bob")
        dashboard = self.github.comments_on(self.peppy)[0]
        self.github.tick(dashboard, Action.APPROVE, login="bob")
        sync(self.github)

        # Simulate pushing a new commit (not a clean base merge) to nodes-hub#88.
        new_head = commit(NODES_HUB, "pushed-after-approve")
        self.github.heads[(NODES_HUB.name, SET_NAME)] = new_head
        pulls = self.github.pulls[NODES_HUB.name]
        pulls[pulls.index(self.nodes)] = replace(self.nodes, head_commit=new_head)
        self.github.check_runs_of[(NODES_HUB.name, new_head)] = [
            CheckRun(2, "test", 15368, True, "success")
        ]
        self.github.reviews_of[self.nodes.label].append(
            review(2, self.nodes.head_commit, author=REVIEWER, state="APPROVED")
        )
        sync(self.github)

        # The reviewer's stale approval is dismissed, while merge-set's approval stays.
        self.assertEqual(len(self.github.dismissals), 1)
        self.assertEqual(self.github.dismissals[0][1], 2)
        bot_reviews = [
            r for r in self.github.reviews_of[self.nodes.label] if r.author == BOT
        ]
        self.assertEqual([r.state for r in bot_reviews], ["APPROVED"])

    def test_approve_and_merge_ticked_together_approves_then_merges_the_set(self):
        self.github.add_team_member("peppy-core-devs", "bob")
        self.github.tick(self.github.comments_on(self.peppy)[0], Action.APPROVE, "bob")
        self.github.tick(
            self.github.comments_on(self.nodes)[0], Action.MERGE, "alice"
        )
        sync(self.github)

        self.assertEqual(len(self.github.approved), 2)
        self.assertEqual(
            [label for label, _ in self.github.merged],
            [self.peppy.label, self.nodes.label],
        )

    def test_rerun_approve_and_merge_together_still_stops_merge_on_stale_ci(self):
        self.github.add_team_member("peppy-core-devs", "bob")
        stale_run = recorded_run(
            NODES_HUB,
            records=(JobRecord("test", tested_set(peppy=TestedRef(SET_NAME, commit(PEPPY, "old")))),),
        )
        self.github.runs[self.nodes.label] = [stale_run]
        sync(self.github)
        dashboard = self.github.comments_on(self.peppy)[0]
        self.github.tick(dashboard, Action.APPROVE, "bob")
        nodes_dashboard = self.github.comments_on(self.nodes)[0]
        self.github.tick(nodes_dashboard, Action.RERUN, "alice")
        self.github.tick(nodes_dashboard, Action.MERGE, "alice")
        sync(self.github)

        self.assertEqual(self.github.reruns, [(NODES_HUB.name, stale_run.id)])
        self.assertEqual(len(self.github.approved), 2)
        self.assertEqual(self.github.merged, [])
        self.assertIn("did not merge", self.github.reports_on(self.nodes)[-1])

    def test_a_branch_without_a_pull_request_and_not_required_reviews_are_reported(self):
        self.github.add_team_member("peppy-core-devs", "bob")
        self.github.heads[(CONTRACTS_HUB.name, SET_NAME)] = commit(CONTRACTS_HUB)
        self.github.decisions[self.peppy.label] = ReviewDecision.NOT_REQUIRED
        sync(self.github)
        dashboard = self.github.comments_on(self.peppy)[0]
        self.github.tick(dashboard, Action.APPROVE, login="bob")
        sync(self.github)

        self.assertEqual([item[0] for item in self.github.approved], [self.nodes.label])
        report_text = self.github.reports_on(self.peppy)[0]
        self.assertIn("- peppy#512 needs no approval.", report_text)
        self.assertIn("contracts-hub has a change on the branch", report_text)


class SyncRerun(unittest.TestCase):
    def setUp(self):
        self.github = FakeGitHub(self)
        self.peppy = self.github.open_pull_request(PEPPY, 512)
        self.nodes = self.github.open_pull_request(NODES_HUB, 88)
        old_peppy = TestedSet(
            hubs={"nodes-hub": TestedRef("checkout", self.nodes.head_commit)},
            peppy=TestedRef(SET_NAME, commit(PEPPY, "old")),
        )
        self.stale_run = recorded_run(
            NODES_HUB, 10, records=[JobRecord("check-index", old_peppy)]
        )
        self.running_run = recorded_run(
            NODES_HUB, 11, completed=False, records=[JobRecord("discover", old_peppy)]
        )
        self.github.runs[self.nodes.label] = [self.stale_run, self.running_run]
        sync(self.github)

    def tick_rerun(self, login="alice"):
        (comment,) = self.github.comments_on(self.peppy)
        self.github.tick(comment, Action.RERUN, login)
        sync(self.github)

    def test_a_user_who_opened_no_pull_request_of_the_set_gets_no_re_run(self):
        self.tick_rerun(login="mallory")
        self.assertEqual(self.github.update_requests, [])
        self.assertEqual(self.github.reruns, [])
        (refusal,) = self.github.reports_on(self.peppy)
        self.assertEqual(
            refusal,
            "@mallory, the bot did not re-run the CI of the set for you: you did "
            "not open peppy#512, nodes-hub#88. It does that only for "
            f"{merge_set.WHO_MAY_ASK}.\n",
        )
        self.assertIn(
            "- [ ] <!-- merge-set:rerun -->", self.github.dashboard_body(self.peppy)
        )

    def test_an_admin_re_runs_the_ci_of_a_set_another_user_opened(self):
        self.github.make_admin("bob", (PEPPY, NODES_HUB))
        self.tick_rerun(login="bob")
        self.assertEqual(self.github.reruns, [("nodes-hub", 10)])

    def test_a_refused_user_who_ticks_with_the_author_is_refused_and_not_named(
        self,
    ):
        (on_nodes,) = self.github.comments_on(self.nodes)
        self.github.tick(on_nodes, Action.RERUN, "mallory")
        self.tick_rerun(login="alice")
        self.assertEqual(self.github.reruns, [("nodes-hub", 10)])
        (report_text,) = self.github.reports_on(self.peppy)
        self.assertTrue(
            report_text.startswith(
                "@alice, the out-of-date CI of the set `feat/gripper-force`:"
            )
        )
        (refusal,) = self.github.reports_on(self.nodes)
        self.assertTrue(
            refusal.startswith(
                "@mallory, the bot did not re-run the CI of the set for you"
            )
        )

    def test_the_dashboard_names_the_stale_runs_and_offers_the_re_run(self):
        body = self.github.dashboard_body(self.peppy)
        self.assertIn(
            f"The job `check-index` of [Tests #10]({self.stale_run.url}) of nodes-hub#88 ran "
            f"with peppy at `{SET_NAME}` `{commit(PEPPY, 'old')[:7]}`",
            body,
        )
        self.assertIn(
            f"| `{self.nodes.head_commit[:7]}` | [passed]({run_url(NODES_HUB, 10)}) "
            "| CI out of date |",
            body,
        )
        self.assertIn(
            "Re-run the out-of-date CI of this set and automatically fix conflicts with Claude (1 pull request)",
            body,
        )

    def test_a_branch_that_merged_its_base_alone_since_the_runs_needs_no_re_run(
        self,
    ):
        self.github.clean_base_merges.add(("peppy", commit(PEPPY, "old")))
        sync(self.github)
        body = self.github.dashboard_body(self.peppy)
        self.assertIn("**Ready to merge.**", body)
        self.assertIn(merge_set.CURRENT_RUNS, body)
        self.assertNotIn("merge-set:rerun", body)

    def test_one_update_per_stale_pr_starts_ci_on_the_new_head(self):
        self.github.open_pull_request(CONTRACTS_HUB)
        self.github.updates[self.nodes.label] = merge_set.BranchUpdate("a" * 40, False)
        self.tick_rerun()
        self.assertEqual(self.github.update_requests, [self.nodes.label])
        self.assertEqual(self.github.reruns, [])
        self.assertEqual(self.github.merged, [])
        (report,) = self.github.reports_on(self.peppy)
        self.assertIn("Merged `main` into nodes-hub#88 at `aaaaaaa`", report)
        self.assertNotIn("Claude", report)
        self.assertIn("aaaaaaa", self.github.dashboard_body(self.peppy))

    def test_conflict_resolution_dismisses_stale_approval_and_defers_other_actions(
        self,
    ):
        self.github.updates[self.nodes.label] = merge_set.BranchUpdate("b" * 40, True)
        self.github.reviews_of[self.nodes.label] = [review(23, self.nodes.head_commit)]
        self.github.decisions[self.peppy.label] = ReviewDecision.REVIEW_REQUIRED
        self.github.add_team_member("peppy-core-devs", "bob")
        sync(self.github)
        self.github.tick(self.github.comments_on(self.nodes)[0], Action.APPROVE, "bob")
        self.github.tick(self.github.comments_on(self.peppy)[0], Action.MERGE)
        self.tick_rerun()
        self.assertEqual(self.github.approved, [])
        self.assertEqual(self.github.merged, [])
        self.assertEqual(self.github.dismissals[0][:2], (self.nodes.label, 23))
        self.assertIn(
            "Claude resolved conflicts", self.github.reports_on(self.peppy)[0]
        )
        self.assertIn("did not approve", self.github.reports_on(self.nodes)[0])
        self.assertIn("did not merge", self.github.reports_on(self.peppy)[1])

    def test_a_failed_update_leaves_other_prs_to_rerun_and_keeps_git_output_private(
        self,
    ):
        other = self.github.open_pull_request(CONTRACTS_HUB)
        self.github.runs[other.label] = [
            replace(self.stale_run, repository=CONTRACTS_HUB)
        ]
        self.github.updates[self.nodes.label] = merge_set.GitError("private data")
        self.tick_rerun()
        self.assertCountEqual(
            self.github.update_requests, [self.nodes.label, other.label]
        )
        self.assertEqual(self.github.reruns, [(CONTRACTS_HUB.name, 10)])
        (report,) = self.github.reports_on(self.peppy)
        self.assertIn("Could not update nodes-hub#88", report)
        self.assertNotIn("private data", report)

    def test_an_unresolved_conflict_skips_the_stale_run(self):
        self.github.updates[self.nodes.label] = merge_set.UpdateRefused("Unresolved.")
        self.tick_rerun()
        self.assertEqual(self.github.reruns, [])
        self.assertIn(
            "nodes-hub#88 skipped. Unresolved.", self.github.reports_on(self.peppy)[0]
        )

    def test_the_finished_stale_runs_are_re_run(self):
        self.tick_rerun()
        self.assertEqual(self.github.reruns, [("nodes-hub", 10)])
        (report_text,) = self.github.reports_on(self.peppy)
        self.assertIn(
            f"Re-run now:\n- [Tests #10]({self.stale_run.url}) of nodes-hub",
            report_text,
        )
        self.assertIn("Still running, so not re-run", report_text)
        self.assertIn(
            f"- [Tests #11]({self.running_run.url}) of nodes-hub", report_text
        )

    def test_nothing_is_re_run_when_nothing_is_out_of_date(self):
        (comment,) = self.github.comments_on(self.peppy)
        self.github.tick(comment, Action.RERUN)
        self.github.runs[self.nodes.label] = []
        sync(self.github)
        self.assertEqual(self.github.update_requests, [])
        self.assertEqual(self.github.reruns, [])
        (report_text,) = self.github.reports_on(self.peppy)
        self.assertIn(
            "no CI of the set `feat/gripper-force` is out of date", report_text
        )
        self.assertNotIn("merge-set:rerun", self.github.dashboard_body(self.peppy))


class SyncDepartedBranch(unittest.TestCase):
    """The set of peppy#512, nodes-hub#88 and launchers-hub#143. The run of
    nodes-hub#88 ran with the head of every branch of the set. Then
    launchers-hub#143 closes without a merge, and its branch is deleted."""

    def setUp(self):
        self.github = FakeGitHub(self)
        self.peppy = self.github.open_pull_request(PEPPY, 512)
        self.nodes = self.github.open_pull_request(NODES_HUB, 88)
        launchers = self.github.open_pull_request(LAUNCHERS_HUB, 143)
        self.launchers_at_the_branch = TestedRef(SET_NAME, launchers.head_commit)
        self.run = self.nodes_run(self.launchers_at_the_branch)
        sync(self.github)
        self.assertIn("**Ready to merge.**", self.github.dashboard_body(self.peppy))
        self.github.close_and_delete_the_branch(launchers)
        sync(self.github, LAUNCHERS_HUB, pull_request=143)

    def nodes_run(self, launchers):
        """The one run of nodes-hub#88, which ran launchers-hub as
        `launchers`."""
        tested = TestedSet(
            hubs={
                "nodes-hub": TestedRef("checkout", self.nodes.head_commit),
                "launchers-hub": launchers,
            },
            peppy=TestedRef(SET_NAME, self.peppy.head_commit),
        )
        run = recorded_run(NODES_HUB, 10, records=[JobRecord("check-index", tested)])
        self.github.runs[self.nodes.label] = [run]
        return run

    def tick(self, action):
        (comment,) = self.github.comments_on(self.peppy)
        self.github.tick(comment, action)
        sync(self.github)

    def test_the_dashboard_names_the_run_out_of_date_and_offers_its_re_run(self):
        body = self.github.dashboard_body(self.peppy)
        self.assertIn(
            f"The job `check-index` of [Tests #10]({self.run.url}) of nodes-hub#88 "
            f"ran with launchers-hub at `{SET_NAME}` "
            f"`{self.launchers_at_the_branch.commit[:7]}`, whose branch is no "
            "longer in the set: re-run it.",
            body,
        )
        self.assertIn(
            f"| `{self.nodes.head_commit[:7]}` | [passed]({run_url(NODES_HUB, 10)}) "
            "| CI out of date |",
            body,
        )
        self.assertIn(
            "Re-run the out-of-date CI of this set and automatically fix conflicts with Claude (1 pull request)",
            body,
        )
        self.assertIn("Merge the 2 pull requests of this set together", body)

    def test_the_re_run_re_runs_it(self):
        self.tick(Action.RERUN)
        self.assertEqual(self.github.reruns, [("nodes-hub", 10)])
        (report_text,) = self.github.reports_on(self.peppy)
        self.assertIn(
            f"Re-run now:\n- [Tests #10]({self.run.url}) of nodes-hub", report_text
        )

    def test_the_merge_waits_for_the_re_run(self):
        self.tick(Action.MERGE)
        self.assertEqual(self.github.merged, [])
        (refusal,) = self.github.reports_on(self.peppy)
        self.assertIn("whose branch is no longer in the set: re-run it.", refusal)

    def test_a_re_run_that_reads_the_base_in_place_of_the_branch_is_fresh(self):
        self.nodes_run(TestedRef("main", commit(LAUNCHERS_HUB, "main")))
        sync(self.github)
        body = self.github.dashboard_body(self.peppy)
        self.assertIn("**Ready to merge.**", body)
        self.assertNotIn("merge-set:rerun", body)


class SyncHonez(unittest.TestCase):
    """honez#21, peppy#512 and nodes-hub#88 share the branch of the set: a
    change of the transport, of its callers in peppy, and of a hub that runs
    them."""

    def setUp(self):
        self.github = FakeGitHub(self)
        self.honez = self.github.open_pull_request(HONEZ, 21)
        self.peppy = self.github.open_pull_request(PEPPY, 512)
        self.nodes = self.github.open_pull_request(NODES_HUB, 88)
        self.record(self.honez.head_commit)
        sync(self.github, repository=HONEZ)

    def record(self, honez_commit):
        """The run of peppy built with honez's branch of the set at
        `honez_commit`, and the hub job ran the dev build of that run."""
        honez = TestedRef(SET_NAME, honez_commit)
        self.peppy_run = recorded_run(
            PEPPY, 30, records=[JobRecord("changes", tested_set(honez=honez))]
        )
        self.nodes_run = recorded_run(
            NODES_HUB,
            40,
            records=[
                JobRecord(
                    "check-index",
                    tested_set(
                        hubs={
                            "nodes-hub": TestedRef("checkout", self.nodes.head_commit)
                        },
                        peppy=TestedRef(SET_NAME, self.peppy.head_commit),
                        honez=honez,
                    ),
                )
            ],
        )
        self.github.runs[self.peppy.label] = [self.peppy_run]
        self.github.runs[self.nodes.label] = [self.nodes_run]

    def tick(self, action, pr=None, login="alice"):
        (comment,) = [
            comment
            for comment in self.github.comments_on(pr or self.peppy)
            if comment.body.startswith(merge_set.DASHBOARD_MARKER)
        ]
        self.github.tick(comment, action, login)
        sync(self.github, repository=PEPPY)

    def push_to_honez(self):
        """A new commit of honez's branch of the set, and the pull request
        of honez at it."""
        pushed = commit(HONEZ, "pushed")
        pulls = self.github.pulls["honez"]
        moved = replace(self.honez, head_commit=pushed)
        pulls[pulls.index(self.honez)] = moved
        self.github.heads[("honez", SET_NAME)] = pushed
        self.github.check_runs_of[("honez", pushed)] = [
            CheckRun(1, "test", 15368, True, "success")
        ]
        self.honez = moved
        sync(self.github, repository=HONEZ)

    def test_a_paired_change_is_one_set_in_the_dashboards_of_honez_and_peppy(self):
        for pr in (self.honez, self.peppy, self.nodes):
            with self.subTest(pr=pr.label):
                body = self.github.dashboard_body(pr)
                self.assertIn("**Ready to merge.**", body)
                self.assertIn(f"| honez | [#21]({self.honez.url}) |", body)
                self.assertIn(f"| peppy | [#512]({self.peppy.url}) |", body)
                self.assertIn("Merge the 3 pull requests of this set together", body)
                (comment,) = self.github.comments_on(pr)
                self.assertEqual(
                    self.github.gates(pr),
                    [merge_set.member_gate(SET_NAME, comment.url)],
                )

    def test_the_dashboard_lists_honez_first(self):
        body = self.github.dashboard_body(self.peppy)
        self.assertLess(body.index("| honez |"), body.index("| peppy |"))
        self.assertLess(body.index("| peppy |"), body.index("| nodes-hub |"))

    def test_a_new_commit_of_honez_makes_the_ci_of_peppy_and_of_the_hub_out_of_date(
        self,
    ):
        built_with = self.honez.head_commit
        self.push_to_honez()
        body = self.github.dashboard_body(self.honez)
        self.assertIn(
            f"The job `changes` of [Tests #30]({self.peppy_run.url}) of peppy#512 "
            f"ran with honez at `{SET_NAME}` `{built_with[:7]}`, and its branch of "
            f"the set is now at `{self.honez.head_commit[:7]}`: re-run it.",
            body,
        )
        self.assertIn(
            f"The job `check-index` of [Tests #40]({self.nodes_run.url}) of "
            f"nodes-hub#88 ran with honez at `{SET_NAME}` `{built_with[:7]}`",
            body,
        )
        self.assertIn(
            f"| `{self.peppy.head_commit[:7]}` | [passed]({run_url(PEPPY, 10)}) "
            "| CI out of date |",
            body,
        )
        self.assertIn(
            f"| `{self.nodes.head_commit[:7]}` | [passed]({run_url(NODES_HUB, 10)}) "
            "| CI out of date |",
            body,
        )
        self.assertIn("(2 pull requests)", body)

    def test_a_clean_merge_of_main_into_the_branch_of_honez_offers_the_re_run(self):
        self.github.clean_base_merges.add(("honez", self.honez.head_commit))
        self.push_to_honez()
        body = self.github.dashboard_body(self.peppy)
        self.assertIn("ran with honez at", body)
        self.assertIn("- [ ] <!-- merge-set:rerun -->", body)
        self.tick(Action.RERUN)
        self.assertEqual(self.github.reruns, [("peppy", 30), ("nodes-hub", 40)])

    def test_out_of_date_ci_stops_the_merge_of_the_set(self):
        self.push_to_honez()
        self.tick(Action.MERGE)
        self.assertEqual(self.github.merged, [])
        (refusal,) = self.github.reports_on(self.peppy)
        self.assertIn("ran with honez at", refusal)

    def test_the_re_run_re_runs_the_run_of_peppy_before_the_run_of_the_hub(self):
        # The run of peppy builds with the new head of honez, and the hub job
        # of the re-run waits for its dev build (resolve.py of hub-ci-peppy).
        self.push_to_honez()
        self.tick(Action.RERUN)
        self.assertEqual(self.github.reruns, [("peppy", 30), ("nodes-hub", 40)])

    def test_runs_that_built_with_the_new_head_of_honez_make_the_set_ready(self):
        self.push_to_honez()
        self.record(self.honez.head_commit)
        sync(self.github, repository=PEPPY)
        self.assertIn("**Ready to merge.**", self.github.dashboard_body(self.peppy))

    def test_the_set_merges_honez_before_peppy_and_the_hub(self):
        self.tick(Action.MERGE)
        self.assertEqual(
            [label for label, _ in self.github.merged],
            ["honez#21", "peppy#512", "nodes-hub#88"],
        )
        self.assertIn(
            "Merged together with the set `feat/gripper-force`: Peppy-bot/peppy#512, "
            "Peppy-bot/nodes-hub#88.",
            self.github.merged[0][1].message,
        )
        self.assertIs(self.github.merged[0][1].method, MergeMethod.MERGE)

    def test_a_failed_check_of_honez_stops_the_set_before_any_merge(self):
        self.github.check_runs_of[("honez", self.honez.head_commit)] = [
            CheckRun(2, "test", 15368, True, "failure")
        ]
        self.tick(Action.MERGE)
        self.assertEqual(self.github.merged, [])
        (refusal,) = self.github.reports_on(self.peppy)
        self.assertIn("The required check `test` of honez#21 failed.", refusal)
        for pr in (self.honez, self.peppy, self.nodes):
            self.assertEqual(self.github.gates(pr)[-1].state, "pending")

    def test_a_conflict_of_honez_stops_the_set_before_any_merge(self):
        self.github.merge_states[self.honez.label] = [(False, "dirty")]
        self.tick(Action.MERGE)
        self.assertEqual(self.github.merged, [])
        (refusal,) = self.github.reports_on(self.peppy)
        self.assertIn("honez#21 has conflicts with `main`: resolve them.", refusal)

    def test_a_conflict_of_peppy_stops_the_set_before_honez_merges(self):
        self.github.merge_states[self.peppy.label] = [(False, "dirty")]
        self.tick(Action.MERGE)
        self.assertEqual(self.github.merged, [])

    def test_a_merge_that_stops_at_peppy_resumes_once_the_branch_of_honez_is_gone(
        self,
    ):
        self.github.merge_refusals[self.peppy.label] = "Bad Gateway"
        with patch("sys.stdout", io.StringIO()), self.assertRaises(MergeSetError):
            self.tick(Action.MERGE)
        self.assertEqual([label for label, _ in self.github.merged], ["honez#21"])
        # GitHub deleted the branch of honez, and no run started since: the
        # runs of peppy and of the hub built with the head that merged.
        self.assertNotIn(("honez", SET_NAME), self.github.heads)
        del self.github.merge_refusals[self.peppy.label]
        sync(self.github, repository=PEPPY)
        body = self.github.dashboard_body(self.peppy)
        self.assertIn(f"| honez | [#21]({self.honez.url}) ", body)
        self.assertIn("| merged |", body)
        self.assertIn("**Ready to merge.**", body)
        self.assertIn("Merge the 2 pull requests of this set together", body)
        self.tick(Action.MERGE)
        self.assertEqual(
            [label for label, _ in self.github.merged],
            ["honez#21", "peppy#512", "nodes-hub#88"],
        )

    def test_a_run_of_peppy_after_the_merge_of_honez_builds_with_what_merged(self):
        merged = self.github.merge_on_its_own(self.honez)
        # A run that starts once the branch is gone builds with the head that
        # merged, under the name of the branch of the set.
        self.record(merged.head_commit)
        sync(self.github, repository=PEPPY)
        self.assertIn("**Ready to merge.**", self.github.dashboard_body(self.peppy))

    def test_the_branch_of_honez_that_left_the_set_makes_the_runs_out_of_date(self):
        self.github.close_and_delete_the_branch(self.honez)
        sync(self.github, repository=HONEZ)
        body = self.github.dashboard_body(self.peppy)
        self.assertNotIn("| honez |", body)
        self.assertIn(
            f"ran with honez at `{SET_NAME}` `{self.honez.head_commit[:7]}`, whose "
            "branch is no longer in the set: re-run it.",
            body,
        )


class SyncHonezAlone(unittest.TestCase):
    def test_a_pull_request_of_honez_alone_keeps_its_own_merge_button(self):
        github = FakeGitHub(self)
        honez = github.open_pull_request(HONEZ, 21)
        sync(github, repository=HONEZ)
        self.assertEqual(github.gates(honez), [merge_set.alone_gate(SET_NAME)])
        self.assertEqual(github.comments, [])

    def test_a_pull_request_of_honez_from_a_fork_is_in_no_set(self):
        # peppy has a branch of the same name: the fork is no part of its set.
        github = FakeGitHub(self)
        fork = github.open_pull_request(HONEZ, 21, from_fork=True)
        del github.heads[("honez", SET_NAME)]
        peppy = github.open_pull_request(PEPPY, 512)
        sync(
            github,
            repository=HONEZ,
            head_repository="someone/honez",
            pull_request=fork.number,
        )
        self.assertEqual(
            github.gates(fork),
            [Gate("success", "From a fork, so not part of a set", None)],
        )
        sync(github, repository=PEPPY)
        self.assertEqual(github.gates(peppy), [merge_set.alone_gate(SET_NAME)])
        self.assertEqual(github.comments, [])

    def test_a_pull_request_of_peppy_without_a_branch_of_honez_is_alone(self):
        github = FakeGitHub(self)
        peppy = github.open_pull_request(PEPPY, 512)
        github.runs[peppy.label] = [
            recorded_run(
                PEPPY, records=[JobRecord("changes", tested_set(honez=LOCKED_HONEZ))]
            )
        ]
        sync(github, repository=PEPPY)
        self.assertEqual(github.gates(peppy), [merge_set.alone_gate(SET_NAME)])


class SyncHonezWithAPrivateHub(unittest.TestCase):
    """honez#21 and peppy#512 are public, and private-nodes-hub#64 is not."""

    def setUp(self):
        self.github = FakeGitHub(self)
        self.honez = self.github.open_pull_request(HONEZ, 21)
        self.peppy = self.github.open_pull_request(PEPPY, 512)
        self.private = self.github.open_pull_request(PRIVATE_NODES_HUB, 64)
        sync(self.github, repository=HONEZ)

    def test_the_dashboard_of_honez_lists_the_public_members_alone(self):
        for pr in (self.honez, self.peppy):
            with self.subTest(pr=pr.label):
                body = self.github.dashboard_body(pr)
                self.assertIn("| honez |", body)
                self.assertIn("| peppy |", body)
                self.assertIn("1 private repository is part of this set.", body)
                for hidden in (
                    "private-nodes-hub",
                    "#64",
                    self.private.head_commit[:7],
                ):
                    self.assertNotIn(hidden, body)

    def test_the_dashboard_of_the_private_hub_lists_every_member(self):
        body = self.github.dashboard_body(self.private)
        for row in ("| honez |", "| peppy |", "| private-nodes-hub |"):
            self.assertIn(row, body)

    def test_the_merge_commit_of_honez_names_no_private_pull_request(self):
        (comment,) = self.github.comments_on(self.honez)
        self.github.tick(comment, Action.MERGE)
        sync(self.github, repository=HONEZ)
        (_, honez), (_, peppy), (_, private) = self.github.merged
        for public in (honez, peppy):
            self.assertNotIn(self.private.reference, public.message)
        self.assertIn(self.honez.reference, private.message)
        text = "".join(c.body for c in self.github.comments_on(self.honez))
        self.assertNotIn("private-nodes-hub", text)
        self.assertIn("The set merged.", text)


class SyncReviewerApprovals(unittest.TestCase):
    def setUp(self):
        self.github = FakeGitHub(self)
        self.peppy = self.github.open_pull_request(PEPPY, 512)
        self.nodes = self.github.open_pull_request(NODES_HUB, 88)

    def test_a_new_head_dismisses_the_approval_of_the_reviewer_before_its_gate(self):
        old = commit(NODES_HUB, "old")
        self.github.reviews_of[self.nodes.label] = [review(2, old)]
        writes = []
        post_gate, dismiss_review = self.github.post_gate, self.github.dismiss_review

        def record_gate(pr, gate):
            writes.append(("gate", pr.label))
            post_gate(pr, gate)

        def record_dismissal(pr, review_of_pr, message):
            writes.append(("dismissal", pr.label))
            dismiss_review(pr, review_of_pr, message)

        self.github.post_gate = record_gate
        self.github.dismiss_review = record_dismissal
        sync(self.github)
        self.assertEqual(writes[0], ("dismissal", "nodes-hub#88"))
        self.assertEqual(
            self.github.dismissals,
            [
                (
                    "nodes-hub#88",
                    2,
                    f"The head of nodes-hub#88 moved to `{self.nodes.head_commit[:7]}`, "
                    "which the OpenCodeReview review did not read. The reviewer "
                    "approves the pull request again when a review of that head "
                    "leaves no finding of the set open.",
                )
            ],
        )
        self.assertEqual(
            self.github.reviews_of[self.nodes.label],
            [review(2, old, state="DISMISSED")],
        )

    def test_a_head_that_merged_its_base_alone_keeps_the_approval(self):
        old = commit(NODES_HUB, "old")
        self.github.reviews_of[self.nodes.label] = [review(2, old)]
        self.github.clean_base_merges.add(("nodes-hub", old))
        sync(self.github)
        self.assertEqual(self.github.dismissals, [])

    def test_an_approval_of_the_head_stays(self):
        self.github.reviews_of[self.nodes.label] = [review(2, self.nodes.head_commit)]
        sync(self.github)
        self.assertEqual(self.github.dismissals, [])

    def test_the_approval_of_a_person_is_never_dismissed(self):
        self.github.reviews_of[self.nodes.label] = [
            review(2, commit(NODES_HUB, "old"), author="bob")
        ]
        sync(self.github)
        self.assertEqual(self.github.dismissals, [])


class SyncReviewerApprovalsAlone(unittest.TestCase):
    def setUp(self):
        self.github = FakeGitHub(self)
        self.nodes = self.github.open_pull_request(NODES_HUB, 88)

    def test_the_approval_of_a_moved_head_is_dismissed_before_its_green_gate(self):
        self.github.reviews_of[self.nodes.label] = [review(2, commit(NODES_HUB, "old"))]
        gates_at_dismissal = []
        dismiss_review = self.github.dismiss_review

        def record_dismissal(pr, review_of_pr, message):
            gates_at_dismissal.append(self.github.gates(pr))
            dismiss_review(pr, review_of_pr, message)

        self.github.dismiss_review = record_dismissal
        sync(self.github)
        self.assertEqual(gates_at_dismissal, [[]])
        self.assertEqual(
            self.github.gates(self.nodes), [merge_set.alone_gate(SET_NAME)]
        )


class SyncReviewerApprovalsInNoSet(unittest.TestCase):
    """The reviewer reviews a pull request that is in no set alone, and can
    approve it."""

    def setUp(self):
        self.github = FakeGitHub(self)

    def sync_with_the_gates_at_each_dismissal(self, pr, **event):
        """Sync the event of the pull request, and return its gates at the
        time of each dismissal."""
        gates_at_dismissal = []
        dismiss_review = self.github.dismiss_review

        def record_dismissal(pr, review_of_pr, message):
            gates_at_dismissal.append(self.github.gates(pr))
            dismiss_review(pr, review_of_pr, message)

        self.github.dismiss_review = record_dismissal
        sync(self.github, pull_request=pr.number, **event)
        return gates_at_dismissal

    def test_the_approval_of_a_moved_head_of_a_fork_is_dismissed_before_its_gate(
        self,
    ):
        fork = self.github.open_pull_request(NODES_HUB, 5, from_fork=True)
        self.github.reviews_of[fork.label] = [
            review(1, commit(NODES_HUB, "old")),
            review(2, commit(NODES_HUB, "old"), author="bob"),
        ]
        gates_at_dismissal = self.sync_with_the_gates_at_each_dismissal(
            fork, head_repository="someone/nodes-hub"
        )
        self.assertEqual(gates_at_dismissal, [[]])
        self.assertEqual(
            [(label, review_id) for label, review_id, _ in self.github.dismissals],
            [("nodes-hub#5", 1)],
        )
        self.assertEqual(
            self.github.gates(fork),
            [Gate("success", "From a fork, so not part of a set", None)],
        )

    def test_the_approval_of_a_moved_head_of_a_branch_of_no_set_is_dismissed(self):
        # No set is named after `dev`, the integration branch of peppy.
        from_dev = self.github.open_pull_request(NODES_HUB, 5, head_branch="dev")
        self.github.reviews_of[from_dev.label] = [review(1, commit(NODES_HUB, "old"))]
        gates_at_dismissal = self.sync_with_the_gates_at_each_dismissal(
            from_dev, branch="dev"
        )
        self.assertEqual(gates_at_dismissal, [[]])
        self.assertEqual(
            self.github.gates(from_dev),
            [Gate("success", "From dev, so not part of a set", None)],
        )

    def test_an_approval_of_the_head_or_of_a_merge_of_its_base_alone_stays(self):
        fork = self.github.open_pull_request(NODES_HUB, 5, from_fork=True)
        merged_base = commit(NODES_HUB, "before the merge of main")
        self.github.clean_base_merges.add(("nodes-hub", merged_base))
        self.github.reviews_of[fork.label] = [
            review(1, merged_base),
            review(2, fork.head_commit),
        ]
        sync(self.github, head_repository="someone/nodes-hub", pull_request=5)
        self.assertEqual(self.github.dismissals, [])

    def test_a_closed_pull_request_keeps_its_approvals(self):
        fork = self.github.open_pull_request(NODES_HUB, 5, from_fork=True)
        closed = replace(fork, is_open=False)
        self.github.pulls["nodes-hub"] = [closed]
        self.github.reviews_of[closed.label] = [review(1, commit(NODES_HUB, "old"))]
        sync(self.github, head_repository="someone/nodes-hub", pull_request=5)
        self.assertEqual(self.github.dismissals, [])
        self.assertEqual(self.github.gates(closed), [])


class SyncReviewSection(unittest.TestCase):
    def setUp(self):
        self.github = FakeGitHub(self)
        self.peppy = self.github.open_pull_request(PEPPY, 512)
        self.nodes = self.github.open_pull_request(NODES_HUB, 88)

    def approve_both_at_their_heads(self):
        self.github.reviews_of[self.peppy.label] = [review(1, self.peppy.head_commit)]
        self.github.reviews_of[self.nodes.label] = [review(2, self.nodes.head_commit)]

    def test_each_dashboard_of_the_set_shows_the_approvals_of_the_reviewer(self):
        self.github.reviews_of[self.nodes.label] = [review(2, self.nodes.head_commit)]
        sync(self.github)
        section = "\n".join(
            merge_set.review_section(
                set_approvals(
                    approval_of(self.peppy),
                    approval_of(
                        self.nodes,
                        approved_at=self.nodes.head_commit,
                        decision=ReviewDecision.APPROVED,
                    ),
                )
            )
        )
        for pr in (self.peppy, self.nodes):
            with self.subTest(pr=pr.label):
                self.assertTrue(
                    self.github.dashboard_body(pr).endswith(f"\n\n{section}\n")
                )

    def test_a_new_approval_of_the_reviewer_changes_each_dashboard(self):
        sync(self.github)
        self.assertTrue(
            self.github.dashboard_body(self.peppy).endswith(
                f"`{REVIEWER}` approved no pull request of this set.\n"
            )
        )
        self.approve_both_at_their_heads()
        sync(self.github)
        for pr in (self.peppy, self.nodes):
            with self.subTest(pr=pr.label):
                self.assertIn(
                    f"Approved by `{REVIEWER}`: {self.peppy.link}",
                    self.github.dashboard_body(pr),
                )

    def test_the_approvals_of_the_reviewer_make_the_set_ready_with_no_person(self):
        self.approve_both_at_their_heads()
        sync(self.github)
        body = self.github.dashboard_body(self.nodes)
        self.assertIn("**Ready to merge.**", body)
        self.assertTrue(
            body.endswith(
                f"Approved by `{REVIEWER}`: {self.peppy.link} at "
                f"`{self.peppy.head_commit[:7]}`, {self.nodes.link} at "
                f"`{self.nodes.head_commit[:7]}`.\n"
            )
        )
        (comment,) = self.github.comments_on(self.nodes)
        self.github.tick(comment, Action.MERGE)
        sync(self.github)
        self.assertEqual(
            [label for label, _ in self.github.merged], ["peppy#512", "nodes-hub#88"]
        )

    def test_an_approval_that_the_sync_dismissed_is_not_shown(self):
        self.approve_both_at_their_heads()
        self.github.reviews_of[self.nodes.label] = [review(2, commit(NODES_HUB, "old"))]
        sync(self.github)
        self.assertTrue(
            self.github.dashboard_body(self.nodes).endswith(
                f"Approved by `{REVIEWER}`: {self.peppy.link} at "
                f"`{self.peppy.head_commit[:7]}`. Not approved: {self.nodes.link}.\n"
            )
        )

    def test_an_approval_kept_through_a_merge_of_the_base_shows_its_commit(self):
        old = commit(NODES_HUB, "old")
        self.github.reviews_of[self.nodes.label] = [review(2, old)]
        self.github.clean_base_merges.add(("nodes-hub", old))
        sync(self.github)
        self.assertIn(
            f"{self.nodes.link} at `{old[:7]}`", self.github.dashboard_body(self.nodes)
        )

    def test_the_approval_of_a_person_is_no_approval_of_the_reviewer(self):
        self.github.reviews_of[self.nodes.label] = [
            review(2, self.nodes.head_commit, author="bob")
        ]
        sync(self.github)
        self.assertTrue(
            self.github.dashboard_body(self.nodes).endswith(
                f"`{REVIEWER}` approved no pull request of this set.\n"
            )
        )

    def test_an_approval_github_does_not_count_names_the_code_owner(self):
        self.approve_both_at_their_heads()
        self.github.decisions[self.peppy.label] = ReviewDecision.REVIEW_REQUIRED
        sync(self.github)
        body = self.github.dashboard_body(self.nodes)
        self.assertTrue(
            body.endswith(
                "- peppy#512 changes a file with a code owner, so it also needs the "
                "approval of that owner.\n"
            )
        )
        self.assertIn("peppy#512 needs an approving review.", body)


class SyncReviewSectionAlone(unittest.TestCase):
    def setUp(self):
        self.github = FakeGitHub(self)
        self.nodes = self.github.open_pull_request(NODES_HUB, 88)
        self.github.reviews_of[self.nodes.label] = [review(2, self.nodes.head_commit)]

    def test_a_pull_request_alone_that_the_reviewer_approved_gets_no_dashboard(
        self,
    ):
        sync(self.github)
        self.assertEqual(self.github.comments, [])
        self.assertEqual(
            self.github.gates(self.nodes), [merge_set.alone_gate(SET_NAME)]
        )

    def test_the_dashboard_kept_from_the_set_shows_no_approval(self):
        old = self.github.dashboard_comment(
            self.nodes, f"{merge_set.DASHBOARD_MARKER}\nold set"
        )
        sync(self.github)
        self.assertEqual(
            old.body,
            merge_set.render_alone_dashboard(set_state(member(NODES_HUB, self.nodes)), {}),
        )


class FakeApi:
    """GitHubApi with the answer of each call from a table: (method, path) to
    a response, or to an ApiError to raise."""

    def __init__(self, answers, downloads=None):
        self.token = "token"
        self.answers = answers
        self.downloads = downloads or {}
        self.calls = []

    def request(self, method, path, query=None, body=None):
        self.calls.append((method, path, query, body))
        answer = self.answers[(method, path)]
        if isinstance(answer, Exception):
            raise answer
        return answer

    def pages(self, path, query=None, key=None):
        response = self.request("GET", path, query)
        return response if key is None else response[key]

    def graphql(self, query, variables):
        self.calls.append(("GRAPHQL", query, variables))
        return self.answers[("GRAPHQL", json.dumps(variables, sort_keys=True))]

    def download(self, url):
        return self.downloads[url]


class FakeGit:
    """GitMerges with the answer of each merge from a table: (merge base,
    ours, theirs, head) to whether it is clean, or to a GitError to raise. A
    second table gives the changes of a base: (merge base, base, head) to
    them, or to an error to raise."""

    def __init__(self, answers, base_changes=None):
        self.answers = answers
        self.changes = base_changes or {}
        self.calls = []

    def base_changes(self, repository, merge_base, base, head):
        self.calls.append((repository, merge_base, base, head))
        answer = self.changes[(merge_base, base, head)]
        if isinstance(answer, Exception):
            raise answer
        return answer

    def is_clean_merge(self, repository, merge_base, ours, theirs, head):
        self.calls.append((repository, merge_base, ours, theirs, head))
        answer = self.answers[(merge_base, ours, theirs, head)]
        if isinstance(answer, Exception):
            raise answer
        return answer


def gateway_of(api, git=None):
    """A GitHubGateway on `api`, with a git that answers no merge unless the
    case gives one."""
    return merge_set.GitHubGateway(api, BOT, git or FakeGit({}))


def comparison_item(merge_base, behind_by=0, base="b" * 40):
    return {
        "base_commit": {"sha": base},
        "behind_by": behind_by,
        "merge_base_commit": {"sha": merge_base},
    }


def not_found(path):
    return ApiError(f"GET {path}", 404, "Not Found")


class Gateway(unittest.TestCase):
    def test_no_update_of_forks_closed_prs_integration_branches_or_other_targets(self):
        gateway = gateway_of(FakeApi({}))
        pr = pull_request(NODES_HUB)
        for change in (
            {"from_fork": True},
            {"is_open": False},
            {"head_branch": "main"},
            {"base_branch": "other"},
        ):
            with (
                self.subTest(change=change),
                self.assertRaises(merge_set.UpdateRefused),
            ):
                gateway.update_branch(replace(pr, **change))

    def test_an_up_to_date_head_needs_no_push(self):
        item = rest_pull_request_item()
        pr = merge_set.parse_pull_request(NODES_HUB, item)
        prefix = "/repos/Peppy-bot/nodes-hub"
        api = FakeApi(
            {
                ("GET", f"{prefix}/git/ref/heads/main"): {
                    "ref": "refs/heads/main",
                    "object": {"sha": "base"},
                },
                ("GET", f"{prefix}/pulls/12"): item,
                ("GET", f"{prefix}/compare/base...{pr.head_commit}"): comparison_item(
                    "base"
                ),
            }
        )
        self.assertIsNone(gateway_of(api).update_branch(pr))

    def test_a_branch_head_is_read_by_its_exact_name(self):
        path = f"/repos/Peppy-bot/nodes-hub/git/ref/heads/{SET_NAME}"
        exact = {"ref": f"refs/heads/{SET_NAME}", "object": {"sha": commit(NODES_HUB)}}
        for answer, expected in (
            (exact, commit(NODES_HUB)),
            (not_found(path), None),
            ([{"ref": f"refs/heads/{SET_NAME}-2", "object": {"sha": "x"}}], None),
        ):
            with self.subTest(answer=answer):
                gateway = gateway_of(FakeApi({("GET", path): answer}))
                self.assertEqual(gateway.branch_head(NODES_HUB, SET_NAME), expected)

    def test_the_repository_must_allow_the_configured_merge_method(self):
        settings = {
            "mergeCommitAllowed": False,
            "squashMergeAllowed": True,
            "isArchived": False,
        }
        api = FakeApi(
            {
                ("GRAPHQL", json.dumps({"name": repo.name, "owner": "Peppy-bot"})): {
                    "repository": settings
                }
                for repo in (NODES_HUB, PLATFORM)
            }
        )
        gateway = gateway_of(api)
        self.assertFalse(gateway.allows_merge_method(NODES_HUB))
        self.assertTrue(gateway.allows_merge_method(PLATFORM))
        settings["isArchived"] = True
        self.assertFalse(gateway.allows_merge_method(PLATFORM))

    def test_a_protection_failure_preserves_details_and_retries_only_generic_refusals(
        self,
    ):
        path = "/repos/Peppy-bot/nodes-hub/pulls/88"
        for status, details, retry in [
            (405, [], True),
            (405, [{"message": "Check test is pending."}], False),
            (403, [], False),
        ]:
            response = {"message": "Protected branch update failed", "errors": details}
            error = merge_set.urllib.error.HTTPError(
                path,
                status,
                "refused",
                {"X-GitHub-Request-Id": "R:123"},
                io.BytesIO(json.dumps(response).encode()),
            )
            gateway = gateway_of(merge_set.GitHubApi("token"))
            with (
                self.subTest(status=status, details=details),
                patch.object(
                    merge_set.urllib.request,
                    "urlopen",
                    side_effect=[error, io.BytesIO(b'{"merged":false}')],
                ),
                self.assertRaises(MergeRefused) as failure,
            ):
                gateway.merge(
                    pull_request(NODES_HUB, 88),
                    MergeCommit(MergeMethod.MERGE, None, "message"),
                )
            self.assertIs(failure.exception.retryable, retry)
            reason = str(failure.exception)
            self.assertIn(f"HTTP {status}", reason)
            self.assertIn("R:123", reason)
            self.assertIn(
                "Check test is pending." if details else "rules for main", reason
            )

    def test_an_uncertain_result_never_triggers_a_second_merge(self):
        path = "/repos/Peppy-bot/nodes-hub/pulls/88"
        for answer in (
            ApiError("GET", 502, "gateway failure"),
            {**rest_pull_request_item(), "merged": True, "head": {"sha": "other"}},
        ):
            api = FakeApi(
                {
                    ("PUT", path + "/merge"): ApiError("PUT", 504, "timeout", "R:124"),
                    ("GET", path): answer,
                }
            )
            with (
                self.subTest(answer=answer),
                self.assertRaises(MergeRefused) as failure,
            ):
                gateway_of(api).merge(
                    pull_request(NODES_HUB, 88),
                    MergeCommit(MergeMethod.MERGE, None, "message"),
                )
            self.assertFalse(failure.exception.retryable)
            self.assertIn("timeout (HTTP 504)", str(failure.exception))
            self.assertIn("R:124", str(failure.exception))

    def test_a_merge_github_refuses_is_checked_against_the_pull_request(self):
        path = "/repos/Peppy-bot/nodes-hub/pulls/88"
        refused = ApiError(
            f"PUT {path}/merge", 405, "Required status check is expected."
        )
        for pull, expected in (
            (
                {
                    **rest_pull_request_item(),
                    "merged": True,
                    "merge_commit_sha": "m" * 40,
                },
                "m" * 40,
            ),
            ({"merged": False}, None),
        ):
            with self.subTest(pull=pull):
                api = FakeApi({("PUT", f"{path}/merge"): refused, ("GET", path): pull})
                gateway = gateway_of(api)
                merge_commit = MergeCommit(MergeMethod.MERGE, None, "message")
                if expected is None:
                    with self.assertRaises(MergeRefused) as refusal:
                        gateway.merge(pull_request(NODES_HUB, 88), merge_commit)
                    self.assertEqual(
                        str(refusal.exception),
                        "Required status check is expected. (HTTP 405)",
                    )
                else:
                    self.assertEqual(
                        gateway.merge(pull_request(NODES_HUB, 88), merge_commit),
                        expected,
                    )

    def test_the_calls_about_a_pull_request_name_its_paths(self):
        pr = pull_request(NODES_HUB, 88)
        pull_path = "/repos/Peppy-bot/nodes-hub/pulls/88"
        comments_path = "/repos/Peppy-bot/nodes-hub/issues/88/comments"
        repo = {"full_name": "Peppy-bot/nodes-hub"}
        item = {
            "number": 88,
            "html_url": pr.url,
            "title": pr.title,
            "user": {"login": pr.author},
            "state": "open",
            "created_at": "2026-10-26T20:32:00Z",
            "head": {"sha": pr.head_commit, "ref": SET_NAME, "repo": repo},
            "base": {"ref": "main", "sha": pr.base_commit, "repo": repo},
            "mergeable": True,
            "mergeable_state": "clean",
        }
        api = FakeApi(
            {("GET", pull_path): item, ("POST", comments_path): {"html_url": "c9"}}
        )
        gateway = gateway_of(api)
        self.assertEqual(gateway.pull_request(NODES_HUB, 88), pr)
        self.assertEqual(gateway.merge_state(pr), (True, "clean"))
        self.assertEqual(gateway.create_comment(pr, "a report"), "c9")
        self.assertEqual(
            [call[:2] for call in api.calls],
            [("GET", pull_path), ("GET", pull_path), ("POST", comments_path)],
        )

    def test_a_merge_asks_for_the_head_commit_it_checked(self):
        path = "/repos/Peppy-bot/nodes-hub/pulls/88/merge"
        api = FakeApi({("PUT", path): {"sha": "m" * 40}})
        gateway_of(api).merge(
            pull_request(NODES_HUB, 88), MergeCommit(MergeMethod.MERGE, None, "message")
        )
        self.assertEqual(
            api.calls[0][3],
            {
                "merge_method": "merge",
                "sha": commit(NODES_HUB),
                "commit_message": "message",
            },
        )

    def test_a_squash_asks_for_the_title_of_its_commit(self):
        path = "/repos/Peppy-bot/platform/pulls/52/merge"
        api = FakeApi({("PUT", path): {"sha": "s" * 40}})
        gateway_of(api).merge(
            pull_request(PLATFORM, 52),
            MergeCommit(MergeMethod.SQUASH, "Change platform (#52)", "message"),
        )
        self.assertEqual(
            api.calls[0][3],
            {
                "merge_method": "squash",
                "sha": commit(PLATFORM),
                "commit_message": "message",
                "commit_title": "Change platform (#52)",
            },
        )

    def test_the_runs_of_a_hub_pull_request_carry_the_records_of_their_latest_jobs(
        self,
    ):
        pr = pull_request(NODES_HUB, 88)
        runs_path = "/repos/Peppy-bot/nodes-hub/actions/runs"
        tested = set_record_text(
            {"nodes-hub": {"ref": "checkout", "commit": pr.head_commit}}
        )
        api = FakeApi(
            {
                ("GET", runs_path): {
                    "workflow_runs": [
                        {
                            "id": 5,
                            "workflow_id": 1,
                            "name": "Tests",
                            "run_number": 3,
                            "html_url": "u5",
                            "status": "completed",
                        },
                        {
                            "id": 7,
                            "workflow_id": 1,
                            "name": "Tests",
                            "run_number": 4,
                            "html_url": "u7",
                            "status": "in_progress",
                        },
                    ]
                },
                ("GET", f"{runs_path}/7/jobs"): {
                    "jobs": [
                        {"id": 70, "name": "check-index"},
                        {"id": 71, "name": "gate"},
                        {"id": 72, "name": "discover"},
                    ]
                },
                ("GET", f"{runs_path}/7/artifacts"): {
                    "artifacts": [
                        {
                            "name": "hub-ci-set-70",
                            "expired": False,
                            "archive_download_url": "a70",
                        },
                        {
                            "name": "hub-ci-set-72",
                            "expired": True,
                            "archive_download_url": "a72",
                        },
                    ]
                },
            },
            downloads={"a70": record_bundle(tested)},
        )
        (run,) = gateway_of(api).recorded_runs(pr, merge_set.HUB_RUN_RECORDS)
        self.assertEqual((run.id, run.name, run.completed), (7, "Tests #4", False))
        self.assertEqual(
            run.records,
            (
                JobRecord("check-index", merge_set.parse_tested_set(tested)),
                JobRecord("discover", None),
            ),
        )
        self.assertEqual(
            api.calls[0][2], {"head_sha": pr.head_commit, "event": "pull_request"}
        )

    def test_the_run_of_a_peppy_pull_request_carries_the_honez_record_of_its_first_job(
        self,
    ):
        pr = pull_request(PEPPY, 512)
        runs_path = "/repos/Peppy-bot/peppy/actions/runs"
        record = resolve.HonezRecord(
            resolve.HonezSource(SET_NAME, commit(HONEZ)), commit(HONEZ)
        )
        api = FakeApi(
            {
                ("GET", runs_path): {
                    "workflow_runs": [
                        {
                            "id": 7,
                            "workflow_id": 1,
                            "name": "Tests",
                            "run_number": 4,
                            "html_url": "u7",
                            "status": "completed",
                        }
                    ]
                },
                # `changes` ran again in the second attempt of the run, and
                # `lint` in the first alone.
                ("GET", f"{runs_path}/7/jobs"): {
                    "jobs": [
                        {"id": 80, "name": "changes"},
                        {"id": 71, "name": "lint"},
                    ]
                },
                ("GET", f"{runs_path}/7/artifacts"): {
                    "artifacts": [
                        {
                            "name": "peppy-ci-honez-70",
                            "expired": False,
                            "archive_download_url": "a70",
                        },
                        {
                            "name": "peppy-dev-x86_64-unknown-linux-gnu",
                            "expired": False,
                            "archive_download_url": "dev",
                        },
                        {
                            "name": "peppy-ci-honez-80",
                            "expired": False,
                            "archive_download_url": "a80",
                        },
                    ]
                },
            },
            downloads={
                "a80": record_bundle(
                    json.dumps(resolve.honez_record_document(record)),
                    name=resolve.HONEZ_RECORD_FILE,
                )
            },
        )
        (run,) = gateway_of(api).recorded_runs(pr, merge_set.PEPPY_RUN_RECORDS)
        self.assertEqual(
            run.records,
            (
                JobRecord(
                    "changes", tested_set(honez=TestedRef(SET_NAME, commit(HONEZ)))
                ),
            ),
        )

    def test_the_ci_of_a_pull_request_is_the_newest_run_of_the_ci_workflow(self):
        workflows_path = "/repos/Peppy-bot/nodes-hub/actions/workflows"
        runs_path = "/repos/Peppy-bot/nodes-hub/actions/runs"
        api = FakeApi(
            {
                ("GET", workflows_path): {
                    "workflows": [
                        {"id": OTHER_WORKFLOW_ID, "name": "Merge set events"},
                        {"id": CI_WORKFLOW_ID, "name": "Tests"},
                    ]
                },
                ("GET", runs_path): {
                    "workflow_runs": [
                        run_item(5, conclusion="failure"),
                        run_item(7, status="in_progress", conclusion=None),
                        run_item(9, workflow_id=OTHER_WORKFLOW_ID),
                    ]
                },
            }
        )
        gateway = gateway_of(api)
        pr = pull_request(NODES_HUB, 88)
        self.assertEqual(gateway.ci_run(pr), merge_set.CiRun("u7", CheckState.RUNNING))
        self.assertIn(
            ("GET", runs_path, {"head_sha": pr.head_commit, "event": "pull_request"}),
            [call[:3] for call in api.calls],
        )
        # The workflows of a repository are read once for the whole sync.
        gateway.ci_run(pull_request(NODES_HUB, 89))
        self.assertEqual(
            sorted(call[1] for call in api.calls),
            [runs_path, runs_path, workflows_path],
        )

    def test_a_pull_request_is_behind_when_its_base_has_commits_it_lacks(self):
        pr = pull_request(NODES_HUB, 88)
        path = f"/repos/Peppy-bot/nodes-hub/compare/main...{pr.head_commit}"
        for behind_by, expected in ((0, False), (3, True)):
            with self.subTest(behind_by=behind_by):
                api = FakeApi({("GET", path): comparison_item("m" * 40, behind_by)})
                self.assertEqual(gateway_of(api).is_behind(pr), expected)
                self.assertEqual(api.calls[0][2], {"per_page": 1})

    def base_changes_case(self, answer, behind_by=2, repository=NODES_HUB):
        """A pull request whose head lacks `behind_by` commits of `main`, and
        a git that gives `answer` for the changes of its base."""
        self.changed = pull_request(repository, 368)
        head = self.changed.head_commit
        path = f"/repos/{repository.full_name}/compare/main...{head}"
        self.api = FakeApi(
            {("GET", path): comparison_item("f" * 40, behind_by, base="e" * 40)}
        )
        self.git = FakeGit({}, {("f" * 40, "e" * 40, head): answer})
        return gateway_of(self.api, self.git)

    def test_the_changes_of_a_base_are_compared_once_for_each_base_and_head(self):
        gateway = self.base_changes_case(WALDO_CHANGED)
        for _ in range(2):
            self.assertEqual(gateway.base_changes(self.changed), WALDO_CHANGED)
        self.assertEqual(len(self.git.calls), 1)
        # Each call reads the head of `main` again.
        self.assertEqual(len(self.api.calls), 2)

    def test_a_base_that_moves_during_a_sync_is_compared_again(self):
        gateway = self.base_changes_case(None)
        self.assertIsNone(gateway.base_changes(self.changed))
        head = self.changed.head_commit
        ((method, path, _, _),) = self.api.calls
        self.api.answers[(method, path)] = comparison_item("f" * 40, 3, base="d" * 40)
        self.git.changes[("f" * 40, "d" * 40, head)] = WALDO_CHANGED
        self.assertEqual(gateway.base_changes(self.changed), WALDO_CHANGED)

    def test_a_head_that_holds_its_base_needs_no_comparison(self):
        gateway = self.base_changes_case(WALDO_CHANGED, behind_by=0)
        self.assertIsNone(gateway.base_changes(self.changed))
        self.assertEqual(self.git.calls, [])

    def test_only_a_pull_request_into_main_of_a_hub_that_tests_by_project_is_compared(
        self,
    ):
        for pr in (
            pull_request(PEPPY),
            pull_request(CONTRACTS_HUB),
            pull_request(NODES_HUB, base_branch="other"),
        ):
            with self.subTest(pr=pr):
                self.assertIsNone(gateway_of(FakeApi({})).base_changes(pr))

    def test_a_base_that_the_bot_cannot_compare_counts_as_a_common_project(self):
        for error in (
            merge_set.GitError("secret path"),
            merge_set.ProjectReachError("secret path"),
            UnicodeDecodeError("utf-8", b"\xff", 0, 1, "secret path"),
        ):
            for repository, shown in ((NODES_HUB, True), (PRIVATE_NODES_HUB, False)):
                with (
                    self.subTest(error=type(error).__name__, repository=repository.name),
                    patch("sys.stdout", io.StringIO()) as log,
                ):
                    gateway = self.base_changes_case(error, repository=repository)
                    self.assertEqual(
                        gateway.base_changes(self.changed),
                        merge_set.UNKNOWN_BASE_CHANGES,
                    )
                    self.assertTrue(log.getvalue().startswith("::warning::"))
                    self.assertEqual("secret path" in log.getvalue(), shown)

    def test_the_open_pull_requests_into_the_base_start_their_syncs(self):
        dispatches = "/repos/Peppy-bot/peppy/actions/workflows/merge-set.yml/dispatches"
        api = FakeApi(
            {
                ("GET", "/repos/Peppy-bot/nodes-hub/pulls"): [pull_request_item()],
                ("POST", dispatches): {"html_url": RELAY_RUN_URL},
            }
        )
        gateway = gateway_of(api)
        (subject,) = gateway.open_pull_requests_into_the_base(NODES_HUB)
        self.assertEqual(subject, PULL_REQUEST_SUBJECT)
        self.assertEqual(api.calls[0][2], {"state": "open", "base": "main"})
        gateway.start_sync(NODES_HUB, subject)
        self.assertEqual(api.calls[1][3], Relay.DISPATCH[3])

    def clean_base_merge_case(self, tested_answer=None, git_answer=True):
        """A branch of nodes-hub that a job ran at `tested`, forked from `main`
        at `fork`, and whose head holds `main` at `base`. GitHub answers the
        comparison of `base` with `tested` with `tested_answer`, else with
        `fork`, and git answers the merge with `git_answer`."""
        self.tested, self.head = commit(NODES_HUB, "tested"), commit(NODES_HUB)
        self.base, self.fork = commit(NODES_HUB, "main"), commit(NODES_HUB, "fork")
        compare = "/repos/Peppy-bot/nodes-hub/compare"
        self.api = FakeApi(
            {
                ("GET", f"{compare}/main...{self.head}"): comparison_item(self.base),
                ("GET", f"{compare}/{self.base}...{self.tested}"): (
                    tested_answer or comparison_item(self.fork)
                ),
            }
        )
        self.git = FakeGit({(self.fork, self.tested, self.base, self.head): git_answer})
        self.mismatch = merge_set.Mismatch(
            NODES_HUB, TestedRef(SET_NAME, self.tested), self.head, False
        )
        return gateway_of(self.api, self.git)

    def test_git_merges_the_tested_commit_with_the_base_the_head_holds(self):
        for clean in (True, False):
            with self.subTest(clean=clean):
                gateway = self.clean_base_merge_case(git_answer=clean)
                self.assertEqual(gateway.is_clean_base_merge(self.mismatch), clean)
                self.assertEqual(
                    self.git.calls,
                    [(NODES_HUB, self.fork, self.tested, self.base, self.head)],
                )
                # The jobs that ran the same commit are answered at once.
                self.assertEqual(gateway.is_clean_base_merge(self.mismatch), clean)
                self.assertEqual(len(self.git.calls), 1)
                self.assertEqual(len(self.api.calls), 2)

    def test_a_tested_commit_github_does_not_know_is_no_clean_base_merge(self):
        path = f"/repos/Peppy-bot/nodes-hub/compare/{commit(NODES_HUB, 'main')}..."
        gateway = self.clean_base_merge_case(not_found(path))
        self.assertFalse(gateway.is_clean_base_merge(self.mismatch))
        self.assertEqual(self.git.calls, [])

    def test_another_failure_of_github_stops_the_sync(self):
        failure = ApiError("GET compare", 502, "Bad Gateway")
        gateway = self.clean_base_merge_case(failure)
        with self.assertRaises(ApiError):
            gateway.is_clean_base_merge(self.mismatch)

    def test_a_merge_git_cannot_check_is_no_clean_base_merge_and_warns(self):
        gateway = self.clean_base_merge_case(
            git_answer=merge_set.GitError("`git fetch` failed: not our ref")
        )
        with patch("sys.stdout", io.StringIO()) as log:
            self.assertFalse(gateway.is_clean_base_merge(self.mismatch))
        self.assertTrue(log.getvalue().startswith("::warning::"))
        self.assertIn(f"nodes-hub at {self.tested[:7]}", log.getvalue())
        self.assertIn("not our ref", log.getvalue())

    def test_a_commit_holds_an_ancestor_of_which_it_lacks_no_commit(self):
        ancestor, head = commit(LAUNCHERS_HUB), commit(LAUNCHERS_HUB, "main")
        path = f"/repos/Peppy-bot/launchers-hub/compare/{ancestor}...{head}"
        for answer, expected in (
            (comparison_item(ancestor, behind_by=0), True),
            (comparison_item(ancestor, behind_by=2), False),
            (not_found(path), False),
        ):
            with self.subTest(answer=answer):
                api = FakeApi({("GET", path): answer})
                gateway = gateway_of(api)
                self.assertEqual(gateway.holds(LAUNCHERS_HUB, head, ancestor), expected)
                # The jobs that ran the same commit are answered at once.
                self.assertEqual(gateway.holds(LAUNCHERS_HUB, head, ancestor), expected)
                self.assertEqual(len(api.calls), 1)

    def test_another_failure_to_compare_two_commits_stops_the_sync(self):
        ancestor, head = commit(LAUNCHERS_HUB), commit(LAUNCHERS_HUB, "main")
        path = f"/repos/Peppy-bot/launchers-hub/compare/{ancestor}...{head}"
        api = FakeApi({("GET", path): ApiError(f"GET {path}", 502, "Bad Gateway")})
        with self.assertRaises(ApiError):
            gateway_of(api).holds(LAUNCHERS_HUB, head, ancestor)

    def test_a_user_who_is_no_collaborator_has_no_permission(self):
        path = "/repos/Peppy-bot/nodes-hub/collaborators/mallory/permission"
        api = FakeApi({("GET", path): not_found(path)})
        gateway = gateway_of(api)
        self.assertEqual(gateway.permission(NODES_HUB, "mallory"), "none")
        self.assertEqual(gateway.permission(NODES_HUB, "mallory"), "none")
        self.assertEqual(len(api.calls), 1)

    def test_the_permission_of_a_collaborator_is_read_once(self):
        path = "/repos/Peppy-bot/nodes-hub/collaborators/alice/permission"
        api = FakeApi({("GET", path): {"permission": "admin"}})
        gateway = gateway_of(api)
        self.assertEqual(gateway.permission(NODES_HUB, "alice"), "admin")
        self.assertEqual(gateway.permission(NODES_HUB, "alice"), "admin")
        self.assertEqual(len(api.calls), 1)

    def test_another_failure_to_read_a_permission_stops_the_sync(self):
        path = "/repos/Peppy-bot/nodes-hub/collaborators/alice/permission"
        api = FakeApi({("GET", path): ApiError(f"GET {path}", 502, "Bad Gateway")})
        with self.assertRaises(ApiError):
            gateway_of(api).permission(NODES_HUB, "alice")

    def test_the_app_of_a_slug_is_read_once(self):
        for answer, expected in (
            ({"id": 15368, "slug": "github-actions"}, 15368),
            (not_found("/apps/github-actions"), None),
        ):
            with self.subTest(answer=answer):
                api = FakeApi({("GET", "/apps/github-actions"): answer})
                gateway = gateway_of(api)
                self.assertEqual(gateway.app_id("github-actions"), expected)
                self.assertEqual(gateway.app_id("github-actions"), expected)
                self.assertEqual(len(api.calls), 1)

    def test_an_app_that_github_cannot_read_fails_the_sync(self):
        failure = ApiError("GET /apps/github-actions", 502, "Bad Gateway")
        gateway = gateway_of(FakeApi({("GET", "/apps/github-actions"): failure}))
        with self.assertRaises(ApiError):
            gateway.app_id("github-actions")

    def test_the_app_bypasses_a_ruleset_that_names_it_as_a_bypass_actor(self):
        path = f"/repos/Peppy-bot/nodes-hub/rulesets/{APPROVAL_RULESET}"
        for ruleset, bypassed in (
            ({"current_user_can_bypass": "always"}, True),
            ({"current_user_can_bypass": "pull_requests_only"}, True),
            ({"current_user_can_bypass": "exempt"}, True),
            ({"current_user_can_bypass": "never"}, False),
            ({}, False),
        ):
            with self.subTest(ruleset=ruleset):
                api = FakeApi(
                    {("GET", path): {"name": "Protect main and dev", **ruleset}}
                )
                gateway = gateway_of(api)
                expected = merge_set.RulesetBypass("Protect main and dev", bypassed)
                self.assertEqual(
                    gateway.ruleset_bypass(NODES_HUB, APPROVAL_RULESET), expected
                )
                self.assertEqual(
                    gateway.ruleset_bypass(NODES_HUB, APPROVAL_RULESET), expected
                )
                self.assertEqual(len(api.calls), 1)

    def test_the_dashboard_is_the_comment_of_the_bot_with_the_marker(self):
        pr = pull_request(NODES_HUB, 88)
        path = "/repos/Peppy-bot/nodes-hub/issues/88/comments"
        comment = {
            "user": {"login": BOT},
            "id": 3,
            "node_id": "n3",
            "html_url": "c3",
            "body": f"{merge_set.DASHBOARD_MARKER}\nset",
        }
        api = FakeApi(
            {
                ("GET", path): [
                    {**comment, "id": 1, "user": {"login": "mallory"}},
                    {**comment, "id": 2, "body": "a report"},
                    comment,
                ]
            }
        )
        dashboard = gateway_of(api).dashboard(pr)
        self.assertEqual(
            (dashboard.id, dashboard.node_id, dashboard.url), (3, "n3", "c3")
        )

    def test_the_gate_carries_its_link_when_it_has_one(self):
        pr = pull_request(NODES_HUB, 88)
        path = f"/repos/Peppy-bot/nodes-hub/statuses/{pr.head_commit}"
        api = FakeApi({("POST", path): {}})
        gateway = gateway_of(api)
        gateway.post_gate(pr, merge_set.alone_gate(SET_NAME))
        gateway.post_gate(pr, merge_set.member_gate(SET_NAME, "https://c"))
        self.assertNotIn("target_url", api.calls[0][3])
        self.assertEqual(api.calls[1][3]["target_url"], "https://c")
        self.assertEqual(api.calls[1][3]["context"], "merge-set")

    def test_the_api_reads_every_page_of_a_list(self):
        api = merge_set.GitHubApi("token")
        pages = [list(range(100)), list(range(100, 130))]
        with patch.object(merge_set.GitHubApi, "request", side_effect=pages) as request:
            self.assertEqual(api.pages("/x", {"state": "all"}), list(range(130)))
        self.assertEqual(
            [call.args[2] for call in request.call_args_list],
            [
                {"state": "all", "per_page": 100, "page": 1},
                {"state": "all", "per_page": 100, "page": 2},
            ],
        )

    def test_a_refused_call_names_the_message_github_gave(self):
        error = merge_set.urllib.error.HTTPError(
            "https://api.github.com/x",
            405,
            "Method Not Allowed",
            {},
            io.BytesIO(b'{"message": "Pull Request is not mergeable"}'),
        )
        with (
            patch.object(merge_set.urllib.request, "urlopen", side_effect=error),
            self.assertRaises(ApiError) as refused,
        ):
            merge_set.GitHubApi("token").request("PUT", "/x")
        self.assertEqual(refused.exception.status, 405)
        self.assertEqual(refused.exception.message, "Pull Request is not mergeable")

    def test_a_refused_call_without_a_message_names_the_http_reason(self):
        class BrokenBody(io.BytesIO):
            def read(self, *arguments):
                raise http.client.IncompleteRead(b"{")

        for case, body in (
            ("no body", io.BytesIO(b"")),
            ("a list", io.BytesIO(b'["x"]')),
            ("a string", io.BytesIO(b'"x"')),
            ("not UTF-8", io.BytesIO(b"\xff")),
            ("a message that is no string", io.BytesIO(b'{"message": 3}')),
            ("a body that breaks off", BrokenBody()),
        ):
            error = merge_set.urllib.error.HTTPError(
                "https://api.github.com/x", 405, "Method Not Allowed", {}, body
            )
            with self.subTest(case=case):
                with (
                    patch.object(
                        merge_set.urllib.request, "urlopen", side_effect=error
                    ),
                    self.assertRaises(ApiError) as refused,
                ):
                    merge_set.GitHubApi("token").request("PUT", "/x")
                self.assertEqual(refused.exception.status, 405)
                self.assertEqual(refused.exception.message, "Method Not Allowed")

    def test_a_call_that_the_network_breaks_is_an_api_error(self):
        # urlopen wraps only the failures of sending the request in a
        # URLError: these come while it waits for the response or reads it.
        for failure in (
            TimeoutError("timed out"),
            ConnectionResetError(104, "Connection reset by peer"),
            http.client.RemoteDisconnected(
                "Remote end closed connection without response"
            ),
            http.client.IncompleteRead(b"{"),
        ):
            with self.subTest(failure=failure):
                with (
                    patch.object(
                        merge_set.urllib.request, "urlopen", side_effect=failure
                    ),
                    self.assertRaises(ApiError) as failed,
                ):
                    merge_set.GitHubApi("token").request("PUT", "/x")
                self.assertIsNone(failed.exception.status)
                self.assertEqual(failed.exception.message, str(failure))


class ReviewGateway(unittest.TestCase):
    def setUp(self):
        self.pr = pull_request(NODES_HUB, 88)
        self.path = "/repos/Peppy-bot/nodes-hub/pulls/88"

    def test_the_reviews_of_a_pull_request_are_read(self):
        api = FakeApi(
            {
                ("GET", f"{self.path}/reviews"): [
                    {
                        "id": 1,
                        "user": {"login": REVIEWER, "type": "Bot"},
                        "state": "APPROVED",
                        "commit_id": "c",
                        "submitted_at": "2026-10-27T12:00:00Z",
                    },
                    {
                        "id": 3,
                        "user": {"login": "bob", "type": "User"},
                        "state": "PENDING",
                        "commit_id": "c",
                    },
                    {"id": 4, "user": None, "state": "COMMENTED"},
                ]
            }
        )
        self.assertEqual(
            gateway_of(api).reviews(self.pr),
            [
                review(1, "c"),
                review(3, "c", author="bob", state="PENDING"),
                review(4, None, author=None, state="COMMENTED"),
            ],
        )

    def test_a_dismissal_names_the_review_and_gives_the_message(self):
        api = FakeApi({("PUT", f"{self.path}/reviews/5/dismissals"): {}})
        gateway_of(api).dismiss_review(self.pr, review(5, "c"), "Moved.")
        self.assertEqual(
            api.calls,
            [
                (
                    "PUT",
                    f"{self.path}/reviews/5/dismissals",
                    None,
                    {"message": "Moved.", "event": "DISMISS"},
                )
            ],
        )

    def test_an_approval_posts_an_approve_review_for_the_head_commit(self):
        api = FakeApi({("POST", f"{self.path}/reviews"): {"id": 9}})
        gateway_of(api).approve(self.pr, "Approved for the set.")
        self.assertEqual(
            api.calls,
            [
                (
                    "POST",
                    f"{self.path}/reviews",
                    None,
                    {
                        "commit_id": self.pr.head_commit,
                        "event": "APPROVE",
                        "body": "Approved for the set.",
                    },
                )
            ],
        )

    def test_team_membership_checks_active_state_caches_and_treats_404_as_false(self):
        api = FakeApi(
            {
                ("GET", "/orgs/Peppy-bot/teams/peppy-core-devs/memberships/bob"): {
                    "state": "active",
                    "role": "member",
                },
                ("GET", "/orgs/Peppy-bot/teams/peppy-core-devs/memberships/invited"): {
                    "state": "pending",
                    "role": "member",
                },
                (
                    "GET",
                    "/orgs/Peppy-bot/teams/peppy-core-devs/memberships/alice",
                ): not_found("not a member"),
                (
                    "GET",
                    "/orgs/Peppy-bot/teams/peppy-core-devs/memberships/broken",
                ): ApiError("GET membership", 403, "Resource not accessible"),
            }
        )
        gateway = gateway_of(api)
        self.assertTrue(gateway.is_team_member("peppy-core-devs", "bob"))
        # Cached regardless of case.
        self.assertTrue(gateway.is_team_member("Peppy-Core-Devs", "BOB"))
        self.assertFalse(gateway.is_team_member("peppy-core-devs", "invited"))
        self.assertFalse(gateway.is_team_member("peppy-core-devs", "alice"))
        with self.assertRaises(ApiError):
            gateway.is_team_member("peppy-core-devs", "broken")
        self.assertEqual(len(api.calls), 4)

    def test_a_clean_base_merge_of_an_approval_is_checked_once_a_sync(self):
        api = FakeApi({})
        gateway = gateway_of(api)
        calls = []

        def check(repository, tested, head):
            calls.append((repository, tested, head))
            return True

        gateway.check_clean_base_merge = check
        self.assertTrue(gateway.differs_by_clean_base_merge(NODES_HUB, "a", "b"))
        self.assertTrue(gateway.differs_by_clean_base_merge(NODES_HUB, "a", "b"))
        self.assertEqual(calls, [(NODES_HUB, "a", "b")])


class GitFixture:
    """A repository on disk that GitMerges fetches from as it fetches from
    GitHub, and a work tree that makes its commits."""

    LINES = "".join(f"line {number}\n" for number in range(1, 9))

    def __init__(self, directory):
        self.remote = Path(directory) / "remote.git"
        self.work = Path(directory) / "work"
        self.environment = {
            **os.environ,
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_AUTHOR_NAME": "Test",
            "GIT_AUTHOR_EMAIL": "test@example.com",
            "GIT_COMMITTER_NAME": "Test",
            "GIT_COMMITTER_EMAIL": "test@example.com",
        }
        self.git(directory, "init", "--quiet", "--bare", str(self.remote))
        # GitHub serves a fetch without the files and a fetch by commit.
        self.git(self.remote, "config", "uploadpack.allowFilter", "true")
        self.git(self.remote, "config", "uploadpack.allowAnySHA1InWant", "true")
        self.git(directory, "init", "--quiet", "--initial-branch=main", str(self.work))
        self.fork = self.commit("fork", shared=self.LINES, base_only="base\n")
        self.git(self.work, "checkout", "--quiet", "-b", SET_NAME)
        self.tested = self.commit(
            "the change of the branch",
            branch_only="branch\n",
            shared=self.LINES.replace("line 1\n", "branch 1\n"),
        )
        # The job ran the branch as it was pushed.
        self.push()

    def git(self, where, *arguments):
        return subprocess.run(
            ["git", "-C", str(where), *arguments],
            capture_output=True,
            text=True,
            env=self.environment,
            check=True,
        ).stdout.strip()

    def write(self, **files):
        for name, content in files.items():
            (self.work / name).write_text(content)

    def commit(self, message, **files):
        self.write(**files)
        self.git(self.work, "add", "--all")
        self.git(self.work, "commit", "--quiet", "--message", message)
        return self.git(self.work, "rev-parse", "HEAD")

    def commit_on_main(self, **files):
        """A commit of `main`, made while the branch is checked out."""
        self.git(self.work, "checkout", "--quiet", "main")
        base = self.commit("a change of main", **files)
        self.git(self.work, "checkout", "--quiet", SET_NAME)
        return base

    def merge_main(self, **edits):
        """Merge `main` into the branch. `edits` are written into the merge
        commit: the resolution of a conflict, or a change of the merge."""
        self.git(self.work, "merge", "--quiet", "--no-commit", "main")
        self.write(**edits)
        self.git(self.work, "add", "--all")
        self.git(self.work, "commit", "--quiet", "--no-edit")
        return self.git(self.work, "rev-parse", "HEAD")

    def merge_main_with_a_conflict(self, resolution):
        merge = subprocess.run(
            ["git", "-C", str(self.work), "merge", "--quiet", "main"],
            capture_output=True,
            env=self.environment,
            check=False,
        )
        if merge.returncode == 0:
            raise AssertionError("the merge of main has no conflict")
        self.write(shared=resolution)
        self.git(self.work, "add", "--all")
        self.git(self.work, "commit", "--quiet", "--no-edit")
        return self.git(self.work, "rev-parse", "HEAD")

    def push(self):
        self.git(self.work, "push", "--quiet", "--force", str(self.remote), "--all")

    def is_clean_merge(self, base, head):
        """What GitMerges answers for `head` and the commit the job ran, at
        the merge base GitHub would give."""
        self.push()
        merge_base = self.git(self.work, "merge-base", self.tested, base)
        git = merge_set.GitMerges("token", lambda repository: self.remote.as_uri())
        return git.is_clean_merge(NODES_HUB, merge_base, self.tested, base, head)


class GitMergesOnDisk(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.fixture = GitFixture(directory.name)

    def update(self, base, check_tips=lambda: None):
        self.fixture.push()
        git = merge_set.GitMerges("token", lambda repo: self.fixture.remote.as_uri())
        pr = pull_request(NODES_HUB, head_commit=self.fixture.tested)
        return git.merge_base_into_branch(pr, base, check_tips)

    def remote(self, *args):
        return self.fixture.git(self.fixture.remote, *args)

    def test_clean_push_keeps_the_feature_as_first_parent_and_never_runs_claude(self):
        base = self.fixture.commit_on_main(base_only="new base\n")
        with patch.object(resolve_conflicts, "Claude") as claude:
            update = self.update(base)
        claude.assert_not_called()
        self.assertFalse(update.used_claude)
        self.assertEqual(self.remote("rev-parse", SET_NAME), update.commit)
        self.assertEqual(self.remote("rev-parse", "main"), base)
        self.assertEqual(
            self.remote("show", "-s", "--format=%P", SET_NAME),
            f"{self.fixture.tested} {base}",
        )
        self.assertEqual(self.remote("show", f"{SET_NAME}:base_only"), "new base")
        self.assertEqual(self.remote("show", f"{SET_NAME}:branch_only"), "branch")

    def test_only_the_conflict_blocks_are_replaced_in_the_merge_tree(self):
        base = self.fixture.commit_on_main(
            shared=self.fixture.LINES.replace("line 1", "base 1").replace(
                "line 8", "base 8"
            ),
            branch_only="also added\n",
        )

        def answer(directory, prompt):
            self.assertEqual(list(directory.iterdir()), [])
            files = json.loads(prompt.removeprefix(resolve_conflicts.PROMPT))
            self.assertEqual([item["path"] for item in files], ["branch_only", "shared"])
            self.assertIn("branch 1", files[1]["text"])
            self.assertIn("base 1", files[1]["text"])
            return ["both additions\n", "resolved 1\n"]

        with patch.object(resolve_conflicts.Claude, "run", side_effect=answer):
            update = self.update(base)
        self.assertTrue(update.used_claude)
        self.assertEqual(
            self.remote("show", f"{SET_NAME}:shared"),
            self.fixture.LINES.replace("line 1", "resolved 1")
            .replace("line 8", "base 8")
            .strip(),
        )
        self.assertEqual(
            self.remote("show", f"{SET_NAME}:branch_only"), "both additions"
        )
        self.assertEqual(self.remote("rev-parse", "main"), base)

    def test_a_merge_too_large_for_claude_gives_the_reason_and_pushes_nothing(self):
        base = self.fixture.commit_on_main(shared="conflict\n")
        with (
            patch.dict(os.environ, {"CLAUDE_CODE_OAUTH_TOKEN": "claude"}),
            patch.object(resolve_conflicts, "CLAUDE_INPUT_LIMIT_BYTES", 1),
            self.assertRaisesRegex(
                merge_set.UpdateRefused,
                r"too large for Claude to read \(files: 1, conflicts: 1, ",
            ),
        ):
            self.update(base)
        self.assertEqual(self.remote("rev-parse", SET_NAME), self.fixture.tested)

    def test_a_modify_delete_conflict_is_left_for_a_person(self):
        f = self.fixture
        f.git(f.work, "checkout", "--quiet", "main")
        f.git(f.work, "rm", "shared")
        base = f.commit("remove shared")
        f.git(f.work, "checkout", "--quiet", SET_NAME)
        with (
            patch.object(resolve_conflicts, "Claude") as claude,
            self.assertRaises(merge_set.UpdateRefused),
        ):
            self.update(base)
        claude.assert_not_called()
        self.assertEqual(self.remote("rev-parse", SET_NAME), f.tested)

    def test_a_concurrent_push_is_never_overwritten(self):
        base = self.fixture.commit_on_main(shared="conflict\n")
        newer = self.fixture.commit("other update", branch_only="changed\n")
        with (
            patch.object(resolve_conflicts.Claude, "run", return_value=["merged\n"]),
            self.assertRaises(merge_set.GitError),
        ):
            self.update(base)
        self.assertEqual(self.remote("rev-parse", SET_NAME), newer)

    def test_a_retarget_during_resolution_stops_the_push(self):
        f = self.fixture
        base = f.commit_on_main(shared="conflict\n")
        f.push()
        item = rest_pull_request_item()
        item["head"]["sha"] = f.tested
        pr = merge_set.parse_pull_request(NODES_HUB, item)
        prefix = "/repos/Peppy-bot/nodes-hub"
        api = FakeApi(
            {
                ("GET", f"{prefix}/git/ref/heads/main"): {
                    "ref": "refs/heads/main",
                    "object": {"sha": base},
                },
                ("GET", f"{prefix}/pulls/12"): item,
                ("GET", f"{prefix}/compare/{base}...{pr.head_commit}"): comparison_item(
                    f.fork, 1
                ),
            }
        )
        git = merge_set.GitMerges("token", lambda repo: f.remote.as_uri())

        def retarget(directory, prompt):
            item["base"]["ref"] = "elsewhere"
            return ["merged\n"]

        with (
            patch.object(resolve_conflicts.Claude, "run", side_effect=retarget),
            self.assertRaises(merge_set.UpdateRefused),
        ):
            gateway_of(api, git).update_branch(pr)
        self.assertEqual(self.remote("rev-parse", SET_NAME), f.tested)

    def test_an_incomplete_resolution_never_becomes_a_commit(self):
        base = self.fixture.commit_on_main(shared="conflict\n")
        with (
            patch.object(resolve_conflicts.Claude, "run", return_value=[]),
            self.assertRaises(merge_set.UpdateRefused),
        ):
            self.update(base)
        self.assertEqual(self.remote("rev-parse", SET_NAME), self.fixture.tested)

    def test_a_merge_of_the_base_that_touches_no_file_of_the_branch_is_clean(self):
        base = self.fixture.commit_on_main(base_only="base 2\n")
        head = self.fixture.merge_main()
        self.assertTrue(self.fixture.is_clean_merge(base, head))

    def test_a_merge_git_makes_in_a_file_both_sides_changed_is_clean(self):
        base = self.fixture.commit_on_main(
            shared=GitFixture.LINES.replace("line 8\n", "main 8\n")
        )
        head = self.fixture.merge_main()
        self.assertTrue(self.fixture.is_clean_merge(base, head))

    def test_a_conflict_resolved_by_hand_is_no_clean_merge(self):
        base = self.fixture.commit_on_main(
            shared=GitFixture.LINES.replace("line 1\n", "main 1\n")
        )
        head = self.fixture.merge_main_with_a_conflict(
            GitFixture.LINES.replace("line 1\n", "branch and main 1\n")
        )
        self.assertFalse(self.fixture.is_clean_merge(base, head))

    def test_a_change_made_in_the_merge_commit_is_no_clean_merge(self):
        base = self.fixture.commit_on_main(base_only="base 2\n")
        head = self.fixture.merge_main(branch_only="branch, changed in the merge\n")
        self.assertFalse(self.fixture.is_clean_merge(base, head))

    def test_a_commit_of_the_branch_after_the_merge_is_no_clean_merge(self):
        base = self.fixture.commit_on_main(base_only="base 2\n")
        self.fixture.merge_main()
        head = self.fixture.commit("a fix", branch_only="branch fixed\n")
        self.assertFalse(self.fixture.is_clean_merge(base, head))

    def test_a_clean_rebase_onto_the_base_holds_the_same_tree_as_its_merge(self):
        base = self.fixture.commit_on_main(base_only="base 2\n")
        self.fixture.git(self.fixture.work, "rebase", "--quiet", "main")
        head = self.fixture.git(self.fixture.work, "rev-parse", "HEAD")
        self.assertTrue(self.fixture.is_clean_merge(base, head))

    def test_a_commit_the_remote_does_not_hold_raises_a_git_error(self):
        base = self.fixture.commit_on_main(base_only="base 2\n")
        head = self.fixture.merge_main()
        # A commit that no push carried, as a branch that was force pushed.
        unpushed = commit(NODES_HUB, "unpushed")
        with self.assertRaises(merge_set.GitError) as failure:
            self.fixture.is_clean_merge(base, unpushed)
        self.assertIn("`git fetch", str(failure.exception))
        self.assertTrue(self.fixture.is_clean_merge(base, head))

    def test_the_token_goes_to_github_alone_and_the_host_configuration_nowhere(
        self,
    ):
        environment = merge_set.GitMerges("secret").environment
        self.assertEqual(
            environment["GIT_CONFIG_KEY_0"], "http.https://github.com/.extraHeader"
        )
        scheme, credentials = environment["GIT_CONFIG_VALUE_0"].split(": ")[1].split()
        self.assertEqual(scheme, "basic")
        self.assertEqual(
            base64.b64decode(credentials).decode(), "x-access-token:secret"
        )
        self.assertEqual(environment["GIT_CONFIG_GLOBAL"], os.devnull)
        self.assertEqual(environment["GIT_CONFIG_NOSYSTEM"], "1")
        self.assertEqual(environment["GIT_TERMINAL_PROMPT"], "0")
        self.assertEqual(
            merge_set.github_remote(NODES_HUB),
            "https://github.com/Peppy-bot/nodes-hub.git",
        )


# The environment that the Merge set workflow gives the sync for an event of
# pull request 7 of nodes-hub.
SYNC_ENVIRONMENT = {
    "MERGE_SET_BOT_LOGIN": BOT,
    "GITHUB_SERVER_URL": "https://github.com",
    "GITHUB_REPOSITORY": "Peppy-bot/peppy",
    "GITHUB_RUN_ID": "99",
    "MERGE_SET_TOKEN": "token",
}


# A PROJECT_REACH_SCRIPT for the cases on disk: each directory at the root is a
# project, a change under libs/ reaches each directory that holds a copy of the
# library, a Markdown file at the root reaches nothing, and any other file at
# the root reaches every project.
PROJECT_REACH_STAND_IN = """
import json, sys
request = json.load(sys.stdin)
files = [path.split("/") for path in request["files"]]
projects = {path[0] for path in files if len(path) > 1 and path[0] != ".github"}
def reach(changed):
    reached = set()
    for path in (path.split("/") for path in changed):
        if len(path) > 1:
            reached.add(path[0])
            if path[0] == "libs":
                reached |= {file[0] for file in files if file[1:2] == path[1:2]}
        elif not path[0].endswith(".md"):
            return projects
    return reached
json.dump([sorted(reach(changed)) for changed in request["changes"]], sys.stdout)
"""


class BaseChangesOnDisk(unittest.TestCase):
    """A hub that tests by project, and the branch of a pull request that
    forked from its `main`."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.fixture = GitFixture(directory.name)
        self.on("main")
        self.commit(
            {
                merge_set.PROJECT_REACH_SCRIPT: PROJECT_REACH_STAND_IN,
                "libs/shared_core/core.py": "1",
                "planner/plan.py": "1",
                "dispatcher/shared_core/core.py": "1",
                "dispatcher/dispatch.py": "1",
                "waldo/render.py": "1",
                "waldo/search.py": "1",
            }
        )
        self.on("-b", "feat/search")

    def on(self, *arguments):
        self.fixture.git(self.fixture.work, "checkout", "--quiet", *arguments)

    def commit(self, files, message="a change"):
        """Commit the files, by path; a file without content is deleted."""
        for path, content in files.items():
            file = self.fixture.work / path
            if content is None:
                file.unlink()
                continue
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text(content)
        return self.fixture.commit(message)

    def merge_into_main(self, number, files):
        """Merge a pull request into `main`, as GitHub does."""
        self.on("-b", f"merged-{number}", "main")
        self.commit(files)
        self.on("main")
        self.fixture.git(
            self.fixture.work, "merge", "--quiet", "--no-ff", f"merged-{number}",
            "--message", f"Merge pull request #{number} from Peppy-bot/merged-{number}",
        )
        merge = self.fixture.git(self.fixture.work, "rev-parse", "HEAD")
        self.on("feat/search")
        return BaseCommit(merge, number)

    def base_changes(self):
        work, git = self.fixture.work, self.fixture.git
        self.fixture.push()
        merges = merge_set.GitMerges("token", lambda repo: self.fixture.remote.as_uri())
        return merges.base_changes(
            NODES_HUB,
            git(work, "merge-base", "main", "feat/search"),
            git(work, "rev-parse", "main"),
            git(work, "rev-parse", "feat/search"),
        )

    def test_another_change_of_the_same_project_makes_the_ci_out_of_date(self):
        self.commit({"waldo/search.py": "2"})
        merge = self.merge_into_main(369, {"waldo/render.py": "2"})
        self.assertEqual(self.base_changes(), BaseChanges(("waldo",), (merge,)))

    def test_a_change_of_another_project_does_not(self):
        self.commit({"dispatcher/dispatch.py": "2"})
        self.merge_into_main(369, {"waldo/render.py": "2"})
        self.assertIsNone(self.base_changes())

    def test_a_change_of_a_library_reaches_the_node_that_holds_a_copy(self):
        self.commit({"dispatcher/dispatch.py": "2"})
        merge = self.merge_into_main(7, {"libs/shared_core/core.py": "2"})
        self.assertEqual(self.base_changes(), BaseChanges(("dispatcher",), (merge,)))

    def test_a_change_of_a_library_reaches_the_node_that_the_branch_gives_a_copy(self):
        self.commit({"planner/shared_core/core.py": "1"})
        merge = self.merge_into_main(7, {"libs/shared_core/core.py": "2"})
        self.assertEqual(self.base_changes(), BaseChanges(("planner",), (merge,)))

    def test_a_change_of_a_library_leaves_the_other_nodes_alone(self):
        self.commit({"waldo/search.py": "2"})
        self.merge_into_main(7, {"libs/shared_core/core.py": "2"})
        self.assertIsNone(self.base_changes())

    def test_a_change_of_metadata_does_not(self):
        self.commit({"waldo/search.py": "2"})
        self.merge_into_main(7, {"README.md": "2"})
        self.assertIsNone(self.base_changes())

    def test_a_pull_request_of_metadata_alone_is_never_out_of_date(self):
        self.commit({"README.md": "2"})
        self.merge_into_main(7, {"Makefile": "2", "waldo/render.py": "2"})
        self.assertIsNone(self.base_changes())

    def test_a_change_of_every_project_reaches_the_projects_of_the_pull_request(self):
        self.commit({"waldo/search.py": "2"})
        merge = self.merge_into_main(7, {"Makefile": "2"})
        self.assertEqual(self.base_changes(), BaseChanges(("waldo",), (merge,)))

    def test_only_the_commits_that_reach_the_project_are_named_newest_first(self):
        self.commit({"waldo/search.py": "2"})
        older = self.merge_into_main(1, {"waldo/render.py": "2"})
        self.merge_into_main(2, {"planner/plan.py": "2"})
        self.on("main")
        pushed = BaseCommit(self.commit({"waldo/render.py": "3"}), None)
        self.on("feat/search")
        self.assertEqual(self.base_changes(), BaseChanges(("waldo",), (pushed, older)))

    def test_only_the_commits_after_the_newest_merge_of_main_count(self):
        self.commit({"waldo/search.py": "2"})
        self.merge_into_main(1, {"waldo/render.py": "2"})
        self.fixture.git(
            self.fixture.work, "merge", "--quiet", "--no-edit", "main"
        )
        self.merge_into_main(2, {"planner/plan.py": "2"})
        self.assertIsNone(self.base_changes())
        newer = self.merge_into_main(3, {"waldo/render.py": "3"})
        self.assertEqual(self.base_changes(), BaseChanges(("waldo",), (newer,)))

    def test_a_change_that_main_took_back_does_not(self):
        self.commit({"waldo/search.py": "2"})
        self.merge_into_main(1, {"waldo/render.py": "2"})
        self.merge_into_main(2, {"waldo/render.py": "1"})
        self.assertIsNone(self.base_changes())

    def test_a_deleted_file_counts_for_its_project(self):
        self.commit({"waldo/search.py": "2"})
        merge = self.merge_into_main(1, {"waldo/render.py": None})
        self.assertEqual(self.base_changes(), BaseChanges(("waldo",), (merge,)))

    def test_the_definition_of_the_pull_request_never_runs(self):
        self.commit(
            {
                "waldo/search.py": "2",
                merge_set.PROJECT_REACH_SCRIPT: "raise SystemExit('ran')",
            }
        )
        merge = self.merge_into_main(1, {"waldo/render.py": "2"})
        self.assertEqual(self.base_changes(), BaseChanges(("waldo",), (merge,)))

    def test_a_base_without_a_definition_that_answers_raises_an_error(self):
        self.commit({"waldo/search.py": "2"})
        self.merge_into_main(
            1, {merge_set.PROJECT_REACH_SCRIPT: "raise SystemExit('broken')"}
        )
        with self.assertRaisesRegex(merge_set.ProjectReachError, "broken"):
            self.base_changes()
        self.merge_into_main(2, {merge_set.PROJECT_REACH_SCRIPT: None})
        with self.assertRaises(merge_set.GitError):
            self.base_changes()


class ProjectReachScript(unittest.TestCase):
    def test_the_script_gets_no_variable_of_the_sync(self):
        script = (
            "import json, os; "
            "print(json.dumps([sorted(os.environ.keys() - {'LC_CTYPE'})]))"
        )
        with patch.dict(os.environ, {"MERGE_SET_TOKEN": "secret"}):
            self.assertEqual(merge_set.projects_reached(script, [], [[]]), [[]])

    def test_an_answer_of_another_form_is_refused(self):
        for answer in ("", "{}", "[]", "[1]", "[[1]]", '[["waldo"], []]'):
            with (
                self.subTest(answer=answer),
                self.assertRaises(merge_set.ProjectReachError),
            ):
                merge_set.parse_projects_reached(answer, change_count=1)

    def test_a_script_that_does_not_end_is_stopped(self):
        expired = subprocess.TimeoutExpired("python3", 60)
        with (
            patch.object(merge_set.subprocess, "run", side_effect=expired),
            self.assertRaisesRegex(merge_set.ProjectReachError, "did not end"),
        ):
            merge_set.projects_reached("", [], [])


class Commands(unittest.TestCase):
    def setUp(self):
        directory = self.enterContext(tempfile.TemporaryDirectory())
        event_path = Path(directory) / "event.json"
        inputs = merge_set.dispatch_inputs(NODES_HUB, PULL_REQUEST_SUBJECT)
        event_path.write_text(json.dumps({"inputs": inputs}))
        self.environment = {**SYNC_ENVIRONMENT, "GITHUB_EVENT_PATH": str(event_path)}

    def test_the_sync_runs_as_the_bot_for_the_event_of_its_environment(self):
        with patch.object(merge_set, "sync") as sync:
            merge_set.run_sync(self.environment)
        gateway, event, run_url = sync.call_args.args
        self.assertEqual(gateway.bot_login, BOT)
        self.assertEqual(gateway.api.token, "token")
        self.assertEqual(
            event,
            merge_set.parse_event("nodes-hub", SET_NAME, "Peppy-bot/nodes-hub", "7"),
        )
        self.assertEqual(run_url, RUN_URL)

    def test_the_sync_reads_the_variables_of_its_workflow_in_order(self):
        names = [
            "GITHUB_EVENT_PATH",
            "MERGE_SET_BOT_LOGIN",
            "GITHUB_SERVER_URL",
            "GITHUB_REPOSITORY",
            "GITHUB_RUN_ID",
            "MERGE_SET_TOKEN",
        ]
        for index, name in enumerate(names):
            # This variable and every later one are missing.
            environment = {**self.environment, **dict.fromkeys(names[index:], "")}
            with self.subTest(name=name), patch.object(merge_set, "sync") as sync:
                with self.assertRaises(MergeSetError) as refused:
                    merge_set.run_sync(environment)
                self.assertTrue(str(refused.exception).startswith(f"{name} is not set"))
                sync.assert_not_called()

    def test_the_repositories_command_names_them_in_the_step_output(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "output"
            output.touch()
            with patch.dict(os.environ, {"GITHUB_OUTPUT": str(output)}):
                self.assertEqual(merge_set.main(["repositories"]), 0)
            self.assertEqual(
                output.read_text(), f"repositories={merge_set.repository_list()}\n"
            )

    def test_a_sync_error_fails_the_public_run_without_printing_the_response(self):
        with (
            patch.dict(os.environ, self.environment),
            patch.object(
                merge_set, "sync", side_effect=ApiError("GET private", 500, "internal", "R:123")
            ),
            patch("sys.stdout", io.StringIO()) as log,
        ):
            self.assertEqual(merge_set.main(["sync"]), 1)
        self.assertEqual(
            log.getvalue(),
            "::error::Merge set failed (ApiError, HTTP 500, GitHub request ID R:123).\n",
        )

    def test_a_malformed_event_reports_its_location_without_the_missing_key(self):
        def bad_response(*args):
            raise KeyError("internal")

        with (
            patch.dict(os.environ, self.environment),
            patch.object(merge_set, "sync", bad_response),
            patch("sys.stdout", io.StringIO()) as log,
        ):
            self.assertEqual(merge_set.main(["sync"]), 1)
        self.assertRegex(log.getvalue(), r"KeyError, test_merge_set\.py:\d+")
        self.assertNotIn("internal", log.getvalue())


def workflow_lines(name):
    return [line.strip() for line in (WORKFLOWS / name).read_text().splitlines()]


def assert_ends_within_its_slim_runner(test, workflow):
    """An ubuntu-slim job stops after 15 minutes."""
    lines = workflow_lines(workflow)
    test.assertIn("runs-on: ubuntu-slim", lines)
    timeouts = [line for line in lines if line.startswith("timeout-minutes:")]
    test.assertEqual(len(timeouts), lines.count("runs-on: ubuntu-slim"))
    for timeout in timeouts:
        test.assertLessEqual(int(timeout.split(":")[1]), 15)


class RepositoryFacts(unittest.TestCase):
    def test_the_sync_workflow_takes_the_inputs_the_relay_gives(self):
        text = (WORKFLOWS / merge_set.SYNC_WORKFLOW).read_text()
        inputs = merge_set.dispatch_inputs(PEPPY, merge_set.RelaySubject(1, "b", "r"))
        for name in inputs:
            with self.subTest(input=name):
                self.assertIn(f"\n      {name}:\n", text)

    def test_the_sync_workflow_gives_the_script_every_variable_it_reads(self):
        lines = workflow_lines(merge_set.SYNC_WORKFLOW)
        self.assertFalse(any("inputs." in line for line in lines))
        for line in (
            "MERGE_SET_TOKEN: ${{ steps.token.outputs.token }}",
            "CLAUDE_CODE_OAUTH_TOKEN: ${{ secrets.CLAUDE_CODE_OAUTH_TOKEN }}",
            "scripts",
            "MERGE_SET_BOT_LOGIN: ${{ steps.token.outputs.app-slug }}[bot]",
            "repositories: ${{ steps.repositories.outputs.repositories }}",
            "run: python3 .github/merge-set/merge_set.py repositories",
            "run: python3 .github/merge-set/merge_set.py sync",
        ):
            with self.subTest(line=line):
                self.assertIn(line, lines)

    def test_the_token_of_the_sync_has_the_permissions_the_bot_uses_and_no_other(
        self,
    ):
        permissions = [
            line
            for line in workflow_lines(merge_set.SYNC_WORKFLOW)
            if line.startswith("permission-")
        ]
        self.assertEqual(
            permissions,
            [
                "permission-actions: write",
                "permission-checks: read",
                "permission-contents: write",
                "permission-members: read",
                "permission-pull-requests: write",
                "permission-statuses: write",
                "permission-workflows: write",
            ],
        )

    def test_one_sync_runs_at_a_time_for_each_set_and_none_is_cancelled(self):
        lines = workflow_lines(merge_set.SYNC_WORKFLOW)
        self.assertIn("needs: queue", lines)
        self.assertIn("key: ${{ steps.queue.outputs.key }}", lines)
        self.assertIn("group: merge-set-${{ needs.queue.outputs.key }}", lines)
        self.assertIn("cancel-in-progress: false", lines)

    def queue_key(self, inputs):
        """The key that the queue job derives from the inputs of a sync."""
        workflow = (WORKFLOWS / merge_set.SYNC_WORKFLOW).read_text()
        queue = workflow.split("  sync:", 1)[0]
        self.assertIn("permissions: {}", queue)
        script = textwrap.dedent(queue.split("        run: |\n", 1)[1])
        with tempfile.TemporaryDirectory() as directory:
            event = Path(directory) / "event"
            output = Path(directory) / "output"
            event.write_text(json.dumps({"inputs": inputs}))
            run = subprocess.run(
                ["python3", "-c", script],
                env={**os.environ, "GITHUB_EVENT_PATH": str(event), "GITHUB_OUTPUT": str(output)},
                capture_output=True,
                check=True,
            )
            self.assertEqual((run.stdout, run.stderr), (b"", b""))
            value = output.read_text()
        self.assertRegex(value, r"^key=[a-f0-9]{64}\n$")
        return value

    def test_a_set_has_one_queue_and_each_other_subject_its_own(self):
        """The queue job derives its key without a checkout, so this case holds
        its rule equal to the one of the sync."""
        branches = (SET_NAME, f"{SET_NAME}-other", *resolve.BRANCHES_WITHOUT_SET_NAME)
        queues = {}
        for repository in (NODES_HUB, PRIVATE_NODES_HUB, PLATFORM):
            own = repository.full_name
            for branch in branches:
                for head_repository, number in (
                    (own, ""), (own.lower(), "7"), ("someone/fork", "8"), ("", "9"),
                ):
                    inputs = {
                        "repository": repository.name,
                        "branch": branch,
                        "head-repository": head_repository,
                        "pull-request": number,
                    }
                    event = merge_set.parse_event(
                        repository.name, branch, head_repository, number
                    )
                    subject = event.set_name or (repository.name, branch, number)
                    queues.setdefault(subject, set()).add(self.queue_key(inputs))
        for subject, keys in queues.items():
            with self.subTest(subject=subject):
                self.assertEqual(len(keys), 1)
        self.assertEqual(len(set.union(*queues.values())), len(queues))

    def test_the_key_of_the_app_is_in_the_environment_of_the_sync(self):
        text = (WORKFLOWS / merge_set.SYNC_WORKFLOW).read_text()
        self.assertEqual(text.count("secrets.MERGE_SET_BOT_PRIVATE_KEY"), 1)
        self.assertIn("    environment:\n      name: merge-set\n", text)

    def test_the_sync_starts_at_once_and_ends_within_the_limit_of_its_runner(self):
        assert_ends_within_its_slim_runner(self, merge_set.SYNC_WORKFLOW)

    def test_the_relay_hands_on_the_runs_of_the_ci_workflow(self):
        self.assertIn(
            f"name: {merge_set.CI_WORKFLOW}", workflow_lines(resolve.PEPPY_CI_WORKFLOW)
        )

    def test_the_relay_hands_on_the_runs_of_the_title_check_workflow(self):
        lines = workflow_lines("pr-title.yml")
        self.assertIn(f"name: {merge_set.TITLE_CHECK_WORKFLOW}", lines)
        self.assertIn("pull_request_target:", lines)

    def test_the_changes_job_runs_these_cases(self):
        text = (WORKFLOWS / "tests.yml").read_text()
        self.assertIn("--start-directory .github/merge-set", text)
        self.assertIn("--pattern 'test_*.py'", text)


if __name__ == "__main__":
    unittest.main()
