"""Tests for the resolution of the peppy build and the hubs of a hub's CI job,
and of the hub set of a peppy release.

Every case runs a function of resolve.py on fixed input data: an event
payload, the refs `git ls-remote` reports, a REST response. Nothing touches
the network: where a case runs the I/O around a decision, `git ls-remote` and
the commands are stand-ins. The cases of the staged hubs run the git of the
runner on repositories of a temporary directory, and the cases of the token
of the private hubs run it against an HTTP server of the loopback interface
that records what git sends. The last cases hold the hub list to the defaults
peppy bundles and the artifact names and the tokens to the workflows that use
them, which are files of this repository, so the changes job of tests.yml
runs these cases on every change.
"""

import base64
import http.client
import http.server
import io
import json
import os
import re
import subprocess
import tempfile
import threading
import unittest
import urllib.error
import urllib.request
import urllib.response
import zipfile
from contextlib import redirect_stdout
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import ClassVar
from unittest.mock import PropertyMock, patch

import resolve
from resolve import Arch, HubOrigin, PeppyBuildKind, PeppyBuildPolicy, ResolveError

REPOSITORY_ROOT = Path(__file__).resolve().parents[3]
ACTION_DIR = Path(__file__).resolve().parent

NODES_HUB = resolve.HUBS_BY_NAME["nodes-hub"]
PRIVATE_NODES_HUB = resolve.HUBS_BY_NAME["private-nodes-hub"]
PUBLIC_HUBS = [
    hub for hub in resolve.HUBS if hub.visibility is resolve.Visibility.PUBLIC
]
PRIVATE_HUBS = list(resolve.PRIVATE_HUBS)
TOKEN = resolve.PrivateHubsToken("ghs_the_token_of_the_private_hubs")
STAGING_DIR = Path("/runner/temp/private-hubs")

SET_NAME = "feat/gripper-force"
CHECKOUT_COMMIT = "c" * 40
PEPPY_BRANCH_COMMIT = "a" * 40
PEPPY_DEV_COMMIT = "d" * 40
HONEZ_BRANCH_COMMIT = "e" * 40
HONEZ_LOCKED_COMMIT = "f" * 40
# The honez of a run of the peppy CI that built with honez's branch of the
# set, and of a run that built with the commit of the lockfiles of peppy.
HONEZ_OF_THE_SET = resolve.HonezRecord(
    resolve.HonezSource(SET_NAME, HONEZ_BRANCH_COMMIT), HONEZ_BRANCH_COMMIT
)
LOCKED_HONEZ = resolve.HonezRecord(
    resolve.HonezSource(resolve.LOCKED_HONEZ_REF, HONEZ_LOCKED_COMMIT), None
)


def commit_of(hub, branch):
    """A distinct, fixed commit for each hub branch, so a case can tell which
    branch a choice took."""
    return f"{hub.repository_id:04d}{branch}".encode().hex()[:40].ljust(40, "0")


def heads(hub, *branches):
    """What `git ls-remote` reports for `branches` of `hub`."""
    return {branch: commit_of(hub, branch) for branch in branches}


def pull_request_event(head_branch, head_repository="Peppy-bot/nodes-hub"):
    return {
        "pull_request": {
            "head": {
                "ref": head_branch,
                "repo": None
                if head_repository is None
                else {"full_name": head_repository},
            },
            "base": {"ref": "main", "repo": {"full_name": "Peppy-bot/nodes-hub"}},
        }
    }


def run_url(run_id):
    """The URL GitHub gives the peppy workflow run `run_id`."""
    return f"https://github.com/{resolve.PEPPY_REPOSITORY}/actions/runs/{run_id}"


def runs_response(*runs):
    """A workflow runs response of (id, status, conclusion) triples."""
    return {
        "total_count": len(runs),
        "workflow_runs": [
            {
                "id": run_id,
                "status": status,
                "conclusion": conclusion,
                "html_url": run_url(run_id),
            }
            for run_id, status, conclusion in runs
        ],
    }


def ci_run(status, conclusion=None, run_id=7):
    return resolve.CiRun(run_id, status, conclusion, run_url(run_id))


def created_at(seconds):
    """The time of an artifact that GitHub created `seconds` after the start
    of its run, as the REST API spells it."""
    time = datetime(2026, 10, 28, 8, 0, tzinfo=UTC) + timedelta(seconds=seconds)
    return time.strftime("%Y-%m-%dT%H:%M:%SZ")


def artifacts_response(name, *artifacts):
    """An artifact list response of (id, expired) pairs named `name`, or of
    (id, expired, seconds) triples. GitHub created each artifact `seconds`
    after the start of its run, and as many seconds after it as its id
    counts when the case names none: the ids of a case then follow the order
    of creation."""
    return {
        "total_count": len(artifacts),
        "artifacts": [
            {
                "id": artifact_id,
                "name": name,
                "expired": expired,
                "archive_download_url": "https://api.github.com/repos/"
                f"Peppy-bot/peppy/actions/artifacts/{artifact_id}/zip",
                "created_at": created_at(seconds[0] if seconds else artifact_id),
            }
            for artifact_id, expired, *seconds in artifacts
        ],
    }


def all_heads(set_branch_in=()):
    """Branch heads of every hub: `main` everywhere, and the branch of the set
    in the hubs named by `set_branch_in`."""
    return {
        hub: heads(hub, "main", *([SET_NAME] if hub.name in set_branch_in else []))
        for hub in resolve.HUBS
    }


def choose_by_branch(under_test=NODES_HUB, set_name=SET_NAME, set_branch_in=()):
    """The set of a job on `under_test`, when the hubs named by
    `set_branch_in` have a branch of the set."""
    return resolve.choose_hubs_by_branch(
        under_test, CHECKOUT_COMMIT, set_name, all_heads(set_branch_in)
    )


def ls_remote_output(heads):
    """What `git ls-remote` prints for the branch heads `heads`."""
    return "".join(
        f"{commit}\trefs/heads/{branch}\n" for branch, commit in heads.items()
    )


def by_name(hub_set):
    return {resolved.hub.name: resolved for resolved in hub_set.hubs}


def installed_peppy():
    return resolve.InstalledPeppy(
        build=resolve.PeppyBuild(
            kind=PeppyBuildKind.LATEST_RELEASE,
            source=resolve.latest_release_url(Arch.X86_64),
            description="the latest release",
            ref=None,
            commit=None,
            honez=None,
        ),
        version="peppy v0.31.3",
    )


def installed_dev_build(honez=None):
    return resolve.InstalledPeppy(
        build=resolve.PeppyBuild(
            kind=PeppyBuildKind.DEV_BUILD,
            source=run_url(7),
            description=resolve.dev_build_description(
                SET_NAME, PEPPY_BRANCH_COMMIT, honez
            ),
            ref=SET_NAME,
            commit=PEPPY_BRANCH_COMMIT,
            honez=honez,
        ),
        version="peppy dev-aaaaaaaaaaaa",
    )


class SetName(unittest.TestCase):
    def test_a_pull_request_names_the_set_after_its_head_branch(self):
        trigger = resolve.parse_trigger("pull_request", pull_request_event(SET_NAME))
        self.assertEqual(trigger.set_name, SET_NAME)
        self.assertFalse(trigger.from_fork)

    def test_a_pull_request_from_a_fork_has_no_set_name(self):
        for head_repository in ("someone/nodes-hub", None):
            with self.subTest(head_repository=head_repository):
                trigger = resolve.parse_trigger(
                    "pull_request", pull_request_event(SET_NAME, head_repository)
                )
                self.assertIsNone(trigger.set_name)
                self.assertTrue(trigger.from_fork)

    def test_a_pull_request_from_an_integration_branch_has_no_set_name(self):
        for branch in ("main", "dev"):
            with self.subTest(branch=branch):
                trigger = resolve.parse_trigger(
                    "pull_request", pull_request_event(branch)
                )
                self.assertIsNone(trigger.set_name)
                self.assertFalse(trigger.from_fork)

    def test_every_other_event_has_no_set_name(self):
        for event_name in ("push", "workflow_dispatch", "schedule", "merge_group"):
            with self.subTest(event_name=event_name):
                trigger = resolve.parse_trigger(event_name, {"ref": "refs/heads/x"})
                self.assertIsNone(trigger.set_name)
                self.assertFalse(trigger.from_fork)

    def test_a_pull_request_event_without_its_fields_is_refused(self):
        with self.assertRaises(ResolveError):
            resolve.parse_trigger("pull_request", {})


class HubUnderTest(unittest.TestCase):
    def test_each_hub_is_found_by_its_repository(self):
        for hub in resolve.HUBS:
            with self.subTest(hub=hub.name):
                self.assertIs(resolve.hub_under_test(f"Peppy-bot/{hub.name}"), hub)

    def test_a_repository_that_is_no_hub_is_refused_naming_every_hub(self):
        with self.assertRaises(ResolveError) as refused:
            resolve.hub_under_test("Peppy-bot/peppy")
        for hub in resolve.HUBS:
            self.assertIn(hub.repository, str(refused.exception))


class HubsByBranch(unittest.TestCase):
    def siblings_of_each_kind_of_job(self):
        """Each sibling of the job of a public hub and of a private hub, as
        (hub under test, sibling)."""
        return [
            (under_test, hub)
            for under_test in (NODES_HUB, PRIVATE_NODES_HUB)
            for hub in resolve.sibling_hubs(under_test)
        ]

    def test_a_sibling_with_a_branch_of_the_set_runs_at_its_head(self):
        for under_test, hub in self.siblings_of_each_kind_of_job():
            with self.subTest(under_test=under_test.name, hub=hub.name):
                hub_set = choose_by_branch(under_test, set_branch_in={hub.name})
                resolved = by_name(hub_set)[hub.name]
                self.assertEqual(resolved.origin, HubOrigin.SET_BRANCH)
                self.assertEqual(resolved.ref, SET_NAME)
                self.assertEqual(resolved.commit, commit_of(hub, SET_NAME))

    def test_a_sibling_without_a_branch_of_the_set_runs_at_main(self):
        for under_test, hub in self.siblings_of_each_kind_of_job():
            with self.subTest(under_test=under_test.name, hub=hub.name):
                resolved = by_name(choose_by_branch(under_test))[hub.name]
                self.assertEqual(resolved.origin, HubOrigin.MAIN)
                self.assertEqual(resolved.ref, "main")
                self.assertEqual(resolved.commit, commit_of(hub, "main"))

    def test_without_a_set_name_every_sibling_runs_at_main(self):
        hub_set = choose_by_branch(set_name=None, set_branch_in={"contracts-hub"})
        self.assertIsNone(hub_set.name)
        for resolved in hub_set.hubs:
            if resolved.hub is not NODES_HUB:
                self.assertEqual(resolved.origin, HubOrigin.MAIN)

    def test_the_hub_under_test_is_always_its_checkout(self):
        for hub in resolve.HUBS:
            for set_branch_in in ((), {hub.name}):
                with self.subTest(hub=hub.name, set_branch_in=set_branch_in):
                    hub_set = choose_by_branch(
                        under_test=hub, set_branch_in=set_branch_in
                    )
                    resolved = by_name(hub_set)[hub.name]
                    self.assertEqual(resolved.origin, HubOrigin.CHECKOUT)
                    self.assertEqual(resolved.ref, "checkout")
                    self.assertEqual(resolved.commit, CHECKOUT_COMMIT)

    def test_the_set_of_a_private_hub_holds_every_hub_once_ordered_by_id(self):
        for under_test in PRIVATE_HUBS:
            with self.subTest(under_test=under_test.name):
                hub_set = choose_by_branch(under_test)
                self.assertEqual(
                    [resolved.hub for resolved in hub_set.hubs], list(resolve.HUBS)
                )
                self.assertEqual(hub_set.notes, ())

    def test_the_set_of_a_public_hub_holds_the_public_hubs_alone(self):
        # Even when a private hub has a branch of the set.
        private_names = {hub.name for hub in PRIVATE_HUBS}
        for under_test in PUBLIC_HUBS:
            with self.subTest(under_test=under_test.name):
                hub_set = choose_by_branch(under_test, set_branch_in=private_names)
                self.assertEqual(
                    [resolved.hub for resolved in hub_set.hubs], PUBLIC_HUBS
                )

    def test_a_sibling_without_main_is_refused(self):
        with self.assertRaises(ResolveError) as refused:
            resolve.choose_sibling(NODES_HUB, SET_NAME, {"other": "0" * 40})
        self.assertIn("nodes-hub has no branch `main`", str(refused.exception))

    def test_the_summary_of_a_public_hub_names_the_private_hubs_it_leaves_out(self):
        hub_set = choose_by_branch()
        self.assertEqual(
            hub_set.notes,
            (
                "The job of a public hub reads the public hubs alone: "
                "private-nodes-hub, private-launchers-hub, private-contracts-hub, "
                "private-mcp-hub, private-pairings-hub are left out of this run. "
                "A branch "
                f"`{SET_NAME}` of one of them, if any, is not part of this run.",
            ),
        )

    def test_without_a_set_name_the_note_names_no_branch(self):
        (note,) = choose_by_branch(set_name=None).notes
        self.assertIn("are left out of this run.", note)
        self.assertNotIn("A branch", note)

    def test_the_siblings_of_a_public_hub_are_the_other_public_hubs_by_id(self):
        for under_test in PUBLIC_HUBS:
            with self.subTest(under_test=under_test.name):
                self.assertEqual(
                    resolve.sibling_hubs(under_test),
                    [hub for hub in PUBLIC_HUBS if hub is not under_test],
                )

    def test_the_siblings_of_a_private_hub_are_every_other_hub_by_id(self):
        for under_test in PRIVATE_HUBS:
            with self.subTest(under_test=under_test.name):
                self.assertEqual(
                    resolve.sibling_hubs(under_test),
                    [hub for hub in resolve.HUBS if hub is not under_test],
                )

    def test_the_branches_looked_up_are_main_and_the_set_name(self):
        self.assertEqual(resolve.branches_to_look_up("main", None), ["main"])
        self.assertEqual(
            resolve.branches_to_look_up("main", SET_NAME), ["main", SET_NAME]
        )


class PrivateHubsTokens(unittest.TestCase):
    def test_a_text_holds_a_token_and_an_empty_one_holds_none(self):
        self.assertEqual(resolve.parse_private_hubs_token(f" {TOKEN.value}\n"), TOKEN)
        for text in ("", " ", "\n"):
            with self.subTest(text=text):
                self.assertIsNone(resolve.parse_private_hubs_token(text))

    def test_the_token_comes_from_the_variable_the_action_sets(self):
        variable = resolve.PRIVATE_HUBS_TOKEN_VARIABLE
        with patch.dict(os.environ, {variable: TOKEN.value}):
            self.assertEqual(resolve.take_private_hubs_token(), TOKEN)
        with patch.dict(os.environ, {variable: ""}):
            self.assertIsNone(resolve.take_private_hubs_token())
        with patch.dict(os.environ):
            os.environ.pop(variable, None)
            self.assertIsNone(resolve.take_private_hubs_token())

    def test_a_token_that_is_taken_leaves_the_environment(self):
        # So no process that this one starts inherits it: the environment of
        # a git command that reads a public hub is one of them.
        variable = resolve.PRIVATE_HUBS_TOKEN_VARIABLE
        for text in (TOKEN.value, ""):
            with self.subTest(text=text), patch.dict(os.environ, {variable: text}):
                resolve.take_private_hubs_token()
                self.assertNotIn(variable, os.environ)
                self.assertNotIn(variable, resolve.git_environment())
                self.assertIsNone(resolve.take_private_hubs_token())

    def test_a_stage_of_the_release_takes_its_token_out_of_the_environment(self):
        variable = resolve.PRIVATE_HUBS_TOKEN_VARIABLE
        with patch.dict(os.environ, {variable: TOKEN.value}):
            self.assertEqual(resolve.release_private_hubs_token(), TOKEN)
            self.assertNotIn(variable, os.environ)

    def test_a_token_never_shows_its_value(self):
        for shown in (repr(TOKEN), str(TOKEN), f"{TOKEN}", repr([TOKEN])):
            with self.subTest(shown=shown):
                self.assertNotIn(TOKEN.value, shown)
                self.assertIn("<hidden>", shown)

    def test_a_reader_with_a_token_keeps_it(self):
        self.assertIs(resolve.require_private_hubs_token(TOKEN, "The job"), TOKEN)

    def test_a_reader_without_a_token_stops_and_names_what_it_lacks(self):
        with self.assertRaises(ResolveError) as refused:
            resolve.require_private_hubs_token(None, "The job of private-mcp-hub")
        self.assertEqual(
            str(refused.exception),
            "The job of private-mcp-hub needs a token that reads the private hubs "
            "(private-nodes-hub, private-launchers-hub, private-contracts-hub, "
            "private-mcp-hub, private-pairings-hub), and PRIVATE_HUBS_TOKEN is "
            "empty. The hub-ci-peppy "
            "action makes the token from its `private-hubs-client-id` and "
            "`private-hubs-private-key` inputs, and the peppy release makes it "
            "from the secrets of its `release` environment.",
        )

    def test_a_stage_of_the_release_without_a_token_stops(self):
        with patch.dict(os.environ, {resolve.PRIVATE_HUBS_TOKEN_VARIABLE: ""}):
            with self.assertRaises(ResolveError) as refused:
                resolve.release_private_hubs_token()
        self.assertTrue(str(refused.exception).startswith("The peppy release needs"))
        with patch.dict(os.environ, {resolve.PRIVATE_HUBS_TOKEN_VARIABLE: TOKEN.value}):
            self.assertEqual(resolve.release_private_hubs_token(), TOKEN)


class LsRemote(unittest.TestCase):
    def test_heads_are_keyed_by_their_exact_branch_name(self):
        output = (
            f"{'1' * 40}\trefs/heads/main\n"
            f"{'2' * 40}\trefs/heads/feat/x\n"
            f"{'3' * 40}\trefs/heads/other/refs/heads/main\n"
            f"{'4' * 40}\trefs/tags/v1\n"
        )
        self.assertEqual(
            resolve.parse_ls_remote(output),
            {
                "main": "1" * 40,
                "feat/x": "2" * 40,
                "other/refs/heads/main": "3" * 40,
            },
        )

    def test_no_output_is_no_branch(self):
        self.assertEqual(resolve.parse_ls_remote(""), {})


class PeppyBuildChoice(unittest.TestCase):
    def test_the_latest_release_policy_installs_the_latest_release(self):
        self.assertEqual(
            resolve.choose_peppy_build(PeppyBuildPolicy.LATEST_RELEASE, False),
            PeppyBuildKind.LATEST_RELEASE,
        )

    def test_the_dev_builds_policy_installs_a_dev_build(self):
        self.assertEqual(
            resolve.choose_peppy_build(PeppyBuildPolicy.DEV_BUILDS, False),
            PeppyBuildKind.DEV_BUILD,
        )

    def test_a_fork_always_gets_the_latest_release_and_the_summary_says_so(self):
        for policy in PeppyBuildPolicy:
            with self.subTest(policy=policy):
                kind = resolve.choose_peppy_build(policy, True)
                self.assertEqual(kind, PeppyBuildKind.LATEST_RELEASE)
                (note,) = resolve.peppy_build_notes(kind, True)
                self.assertIn("fork", note)
                self.assertIn("latest release", note)

    def test_no_note_without_a_fork(self):
        for kind in PeppyBuildKind:
            with self.subTest(kind=kind):
                self.assertEqual(resolve.peppy_build_notes(kind, False), ())

    def test_the_policy_in_force_is_dev_builds(self):
        self.assertIs(resolve.PEPPY_BUILD_POLICY, PeppyBuildPolicy.DEV_BUILDS)


class RunnerArch(unittest.TestCase):
    def test_a_release_archive_matches_the_runner(self):
        for machine, arch in (
            ("x86_64", Arch.X86_64),
            ("aarch64", Arch.AARCH64),
            ("arm64", Arch.AARCH64),
        ):
            with self.subTest(machine=machine):
                self.assertEqual(
                    resolve.runner_arch(machine, PeppyBuildKind.LATEST_RELEASE), arch
                )

    def test_a_dev_build_needs_an_x86_64_runner(self):
        self.assertEqual(
            resolve.runner_arch("x86_64", PeppyBuildKind.DEV_BUILD), Arch.X86_64
        )
        for machine in ("aarch64", "armv7l"):
            with self.subTest(machine=machine):
                with self.assertRaises(ResolveError) as refused:
                    resolve.runner_arch(machine, PeppyBuildKind.DEV_BUILD)
                self.assertEqual(
                    str(refused.exception),
                    f"peppy dev builds exist for x86_64 only (this runner is "
                    f"`{machine}`); run this job on an x86_64 runner.",
                )

    def test_a_runner_peppy_has_no_archive_for_is_refused(self):
        with self.assertRaises(ResolveError):
            resolve.runner_arch("armv7l", PeppyBuildKind.LATEST_RELEASE)

    def test_the_archive_name_follows_the_architecture(self):
        self.assertEqual(
            resolve.latest_release_url(Arch.AARCH64),
            "https://peppy.bot/latest/peppy-aarch64-unknown-linux-gnu.tgz",
        )


class PeppyBranch(unittest.TestCase):
    PEPPY_HEADS: ClassVar[dict[str, str]] = {
        "dev": PEPPY_DEV_COMMIT,
        SET_NAME: PEPPY_BRANCH_COMMIT,
    }

    def test_peppy_with_a_branch_of_the_set_runs_its_head(self):
        self.assertEqual(
            resolve.choose_peppy_branch(SET_NAME, self.PEPPY_HEADS),
            (SET_NAME, PEPPY_BRANCH_COMMIT),
        )

    def test_peppy_without_a_branch_of_the_set_runs_the_head_of_dev(self):
        self.assertEqual(
            resolve.choose_peppy_branch(SET_NAME, {"dev": PEPPY_DEV_COMMIT}),
            ("dev", PEPPY_DEV_COMMIT),
        )

    def test_without_a_set_name_peppy_runs_the_head_of_dev(self):
        self.assertEqual(
            resolve.choose_peppy_branch(None, self.PEPPY_HEADS),
            ("dev", PEPPY_DEV_COMMIT),
        )

    def test_peppy_without_dev_is_refused(self):
        with self.assertRaises(ResolveError):
            resolve.choose_peppy_branch(SET_NAME, {})


def dev_build_artifacts(*artifacts):
    """Dev build artifacts of (id, expired) pairs."""
    return resolve.parse_artifacts(
        artifacts_response(resolve.DEV_BUILD_ARTIFACT, *artifacts)
    )


def honez_record_artifacts(*artifacts):
    """Honez record artifacts of (id, expired) pairs or (id, expired,
    seconds) triples, each named after a check run of its own."""
    return [
        artifact
        for found in artifacts
        for artifact in resolve.parse_artifacts(
            artifacts_response(
                resolve.honez_record_artifact_name(found[0] * 1000), found
            )
        )
    ]


def honez_record_bundle(record, name=resolve.HONEZ_RECORD_FILE):
    """The zip GitHub serves the honez record `record` as."""
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w") as archive:
        archive.writestr(name, json.dumps(resolve.honez_record_document(record)))
    return buffer.getvalue()


def uploaded_dev_build(commit=PEPPY_BRANCH_COMMIT, run_id=7, honez=None):
    return resolve.UploadedDevBuild(
        SET_NAME,
        commit,
        ci_run("completed", "success", run_id),
        dev_build_artifacts((run_id * 10, False))[0],
        honez,
    )


def pending_dev_build(commit=PEPPY_BRANCH_COMMIT):
    return resolve.DevBuildPending(commit, f"run `{run_url(7)}` is `in_progress`")


class DevBuild(unittest.TestCase):
    def dev_build_artifact(self, run, *artifacts):
        return resolve.dev_build_artifact(
            run, dev_build_artifacts(*artifacts), SET_NAME, PEPPY_BRANCH_COMMIT
        )

    def test_the_most_recent_run_is_the_one_of_the_highest_id(self):
        run = resolve.latest_ci_run(
            runs_response(
                (41, "completed", "success"),
                (43, "in_progress", None),
                (42, "completed", "failure"),
            )
        )
        self.assertEqual(run, ci_run("in_progress", run_id=43))

    def test_a_commit_without_a_ci_run_has_no_latest_run(self):
        self.assertIsNone(resolve.latest_ci_run(runs_response()))

    def test_the_uploaded_artifact_is_the_dev_build(self):
        artifact = self.dev_build_artifact(ci_run("completed", "success"), (70, False))
        self.assertEqual(artifact.id, 70)

    def test_an_artifact_is_used_before_the_run_finishes(self):
        artifact = self.dev_build_artifact(ci_run("in_progress"), (70, False))
        self.assertEqual(artifact.id, 70)

    def test_a_re_run_artifact_is_used_over_the_expired_one(self):
        artifact = self.dev_build_artifact(
            ci_run("completed", "success"), (70, True), (71, False)
        )
        self.assertEqual(artifact.id, 71)

    def test_the_build_of_the_last_attempt_is_the_one_github_created_last(self):
        # The ids of the artifacts do not follow the order of their creation.
        artifact = self.dev_build_artifact(
            ci_run("completed", "success"), (71, False, 100), (70, False, 900)
        )
        self.assertEqual(artifact.id, 70)

    def test_two_builds_of_one_second_give_the_same_build_on_every_look(self):
        for artifacts in (
            ((70, False, 100), (71, False, 100)),
            ((71, False, 100), (70, False, 100)),
        ):
            with self.subTest(artifacts=artifacts):
                artifact = self.dev_build_artifact(
                    ci_run("completed", "success"), *artifacts
                )
                self.assertEqual(artifact.id, 71)

    def test_a_run_that_has_not_finished_is_pending(self):
        url = run_url(7)
        for status in ("queued", "in_progress"):
            for artifacts in ((), ((70, True),)):
                with self.subTest(status=status, artifacts=artifacts):
                    pending = self.dev_build_artifact(ci_run(status), *artifacts)
                    self.assertEqual(
                        pending,
                        resolve.DevBuildPending(
                            PEPPY_BRANCH_COMMIT, f"run `{url}` is `{status}`"
                        ),
                    )
                    self.assertEqual(
                        pending.not_ready(),
                        f"peppy dev build for `{PEPPY_BRANCH_COMMIT}` is not ready "
                        f"(run `{url}` is `{status}`)",
                    )

    def test_a_cancelled_run_is_pending(self):
        # A push to the branch cancels the run of the commit before it, and a
        # re-run of the cancelled run uploads the build.
        pending = self.dev_build_artifact(ci_run("completed", "cancelled"))
        self.assertEqual(
            pending,
            resolve.DevBuildPending(
                PEPPY_BRANCH_COMMIT, f"run `{run_url(7)}` was cancelled"
            ),
        )

    def test_a_head_without_a_ci_run_is_pending(self):
        for branch, commit, reason in (
            (
                SET_NAME,
                PEPPY_BRANCH_COMMIT,
                (
                    f"no CI run exists yet for the head of `{SET_NAME}`; open a "
                    "pull request for it if it has none"
                ),
            ),
            ("dev", PEPPY_DEV_COMMIT, "no CI run exists yet for the head of `dev`"),
        ):
            with self.subTest(branch=branch):
                self.assertEqual(
                    resolve.dev_build_artifact(None, [], branch, commit),
                    resolve.DevBuildPending(commit, reason),
                )

    def test_a_finished_run_without_the_artifact_produced_no_dev_build(self):
        url = run_url(7)
        for conclusion in ("success", "failure", "timed_out"):
            with self.subTest(conclusion=conclusion):
                with self.assertRaises(ResolveError) as refused:
                    self.dev_build_artifact(ci_run("completed", conclusion))
                self.assertEqual(
                    str(refused.exception),
                    f"peppy CI run `{url}` produced no dev build; fix peppy CI first.",
                )

    def test_an_expired_artifact_is_refused_with_the_way_to_rebuild_it(self):
        url = run_url(7)
        with self.assertRaises(ResolveError) as refused:
            self.dev_build_artifact(ci_run("completed", "success"), (70, True))
        self.assertEqual(
            str(refused.exception),
            f"the peppy dev build for `{PEPPY_BRANCH_COMMIT}` expired; re-run peppy "
            f"CI run `{url}`, or push a new commit to `{SET_NAME}` if GitHub no "
            "longer offers the re-run.",
        )

    def test_only_artifacts_of_the_name_count(self):
        response = artifacts_response("install-archive", (70, False))
        self.assertEqual(resolve.dev_builds(resolve.parse_artifacts(response)), [])

    def peppy_ci(
        self, heads, runs_by_commit, artifacts_by_run, honez_heads=(), records=None
    ):
        """Stand-ins for the reads of peppy and of honez: the branch heads of
        peppy of each look in turn, the head of honez's branch of the set of
        each look that reads it in turn (None where honez has none), and the
        GitHub API with the CI runs of each commit on each branch and the
        dev build artifacts, (id, expired) pairs, of each run. `records`
        gives the honez records of each run, by artifact id."""
        return (
            patch.object(
                resolve, "ls_remote", side_effect=FakeLsRemote(heads, honez_heads)
            ),
            FakePeppyApi(runs_by_commit, artifacts_by_run, records or {}),
        )

    def test_the_dev_build_names_the_peppy_branch_and_commit_it_is_the_build_of(
        self,
    ):
        heads, api = self.peppy_ci(
            [{SET_NAME: PEPPY_BRANCH_COMMIT, "dev": PEPPY_DEV_COMMIT}],
            {
                PEPPY_BRANCH_COMMIT: {
                    SET_NAME: runs_response((7, "completed", "success"))
                }
            },
            {7: [(70, False)]},
            honez_heads=[None],
        )
        with (
            tempfile.TemporaryDirectory() as directory,
            heads,
            patch.object(resolve, "GitHubReader", return_value=api) as reader,
            patch.object(
                resolve,
                "download_artifact_archive",
                return_value=Path(directory) / Arch.X86_64.archive_name,
            ) as download,
        ):
            fetched = resolve.fetch_dev_build(SET_NAME, "token", Path(directory))
        reader.assert_called_once_with("token")
        self.assertEqual(download.call_args.args[0].id, 70)
        self.assertEqual(fetched.build.kind, PeppyBuildKind.DEV_BUILD)
        self.assertEqual(fetched.build.ref, SET_NAME)
        self.assertEqual(fetched.build.commit, PEPPY_BRANCH_COMMIT)
        self.assertEqual(fetched.build.source, run_url(7))
        self.assertIsNone(fetched.build.honez)

    def test_a_job_that_installs_a_pending_dev_build_fails_with_the_way_on(self):
        heads, api = self.peppy_ci(
            [{SET_NAME: PEPPY_BRANCH_COMMIT, "dev": PEPPY_DEV_COMMIT}],
            {PEPPY_BRANCH_COMMIT: {SET_NAME: runs_response((7, "in_progress", None))}},
            {7: []},
        )
        with (
            tempfile.TemporaryDirectory() as directory,
            heads,
            patch.object(resolve, "GitHubReader", return_value=api),
            patch.object(
                resolve,
                "download_artifact_archive",
                side_effect=AssertionError("downloaded"),
            ),
            self.assertRaises(ResolveError) as refused,
        ):
            resolve.fetch_dev_build(SET_NAME, "token", Path(directory))
        self.assertEqual(
            str(refused.exception),
            f"peppy dev build for `{PEPPY_BRANCH_COMMIT}` is not ready (run "
            f"`{run_url(7)}` is `in_progress`); re-run this job when it "
            "is uploaded.",
        )

    def test_a_look_follows_a_push_to_the_peppy_branch(self):
        # The push of `b…` cancels the run of `a…`: the next look reads the
        # new head and finds the build of its run.
        pushed = "b" * 40
        heads, api = self.peppy_ci(
            [
                {SET_NAME: PEPPY_BRANCH_COMMIT, "dev": PEPPY_DEV_COMMIT},
                {SET_NAME: pushed, "dev": PEPPY_DEV_COMMIT},
            ],
            {
                PEPPY_BRANCH_COMMIT: {
                    SET_NAME: runs_response((7, "completed", "cancelled"))
                },
                pushed: {SET_NAME: runs_response((8, "in_progress", None))},
            },
            {7: [], 8: [(80, False)]},
            honez_heads=[None],
        )
        with heads:
            first = resolve.look_for_dev_build(SET_NAME, api)
            second = resolve.look_for_dev_build(SET_NAME, api)
        self.assertIsInstance(first, resolve.DevBuildPending)
        self.assertEqual(first.commit, PEPPY_BRANCH_COMMIT)
        self.assertEqual(
            second,
            resolve.UploadedDevBuild(
                SET_NAME,
                pushed,
                ci_run("in_progress", run_id=8),
                dev_build_artifacts((80, False))[0],
                None,
            ),
        )

    def test_a_head_without_a_ci_run_reads_no_artifacts(self):
        heads, api = self.peppy_ci([{"dev": PEPPY_DEV_COMMIT}], {}, {})
        with heads as ls_remote:
            found = resolve.look_for_dev_build(None, api)
        self.assertEqual(
            found,
            resolve.DevBuildPending(
                PEPPY_DEV_COMMIT, "no CI run exists yet for the head of `dev`"
            ),
        )
        # peppy is public: its heads are read with no credential.
        ls_remote.assert_called_once_with(
            "https://github.com/Peppy-bot/peppy.git", ["refs/heads/dev"]
        )

    def test_the_build_is_looked_for_in_the_runs_of_the_branch_alone(self):
        # A release gives `main` the commit at the head of `dev`, so that
        # commit has a run on each branch. The newer run, on `main`, has no
        # dev build: install-archive builds one there only when the install
        # inputs changed.
        heads, api = self.peppy_ci(
            [{"dev": PEPPY_DEV_COMMIT}],
            {
                PEPPY_DEV_COMMIT: {
                    "dev": runs_response((7, "completed", "success")),
                    "main": runs_response((8, "completed", "success")),
                }
            },
            {7: [(70, False)], 8: []},
        )
        with heads:
            found = resolve.look_for_dev_build(None, api)
        self.assertEqual(
            found,
            resolve.UploadedDevBuild(
                "dev",
                PEPPY_DEV_COMMIT,
                ci_run("completed", "success", run_id=7),
                dev_build_artifacts((70, False))[0],
                None,
            ),
        )

    def test_a_failed_read_of_the_peppy_refs_is_transient(self):
        # peppy is public: git fails to read it only when the network or
        # GitHub fails.
        failed = ResolveError("git ls-remote … failed: fatal: unable to access")
        with (
            patch.object(resolve, "ls_remote", side_effect=failed),
            self.assertRaises(resolve.TransientError) as refused,
        ):
            resolve.look_for_dev_build(SET_NAME, FakePeppyApi({}, {}))
        self.assertEqual(str(refused.exception), str(failed))


class HonezOfADevBuild(unittest.TestCase):
    """peppy has a branch of the set, whose run 7 uploaded the dev build 70.
    The first job of the run uploaded the honez record 60 before it."""

    RUNS: ClassVar = {
        PEPPY_BRANCH_COMMIT: {SET_NAME: runs_response((7, "completed", "success"))}
    }

    def look(self, honez_heads, records, set_name=SET_NAME, runs=None, heads=None):
        """What a look finds, the artifacts it downloaded, and the URLs
        `git ls-remote` read."""
        ls_remote = FakeLsRemote(
            [heads or {SET_NAME: PEPPY_BRANCH_COMMIT, "dev": PEPPY_DEV_COMMIT}],
            honez_heads,
        )
        api = FakePeppyApi(runs or self.RUNS, {7: [(70, False)]}, {7: records})
        with patch.object(resolve, "ls_remote", side_effect=ls_remote):
            found = resolve.look_for_dev_build(set_name, api)
        return found, api.downloads, ls_remote.urls

    def test_the_build_carries_the_honez_record_of_its_run(self):
        found, downloads, _ = self.look([HONEZ_BRANCH_COMMIT], {60: HONEZ_OF_THE_SET})
        self.assertEqual(found, uploaded_dev_build(honez=HONEZ_OF_THE_SET))
        self.assertEqual(downloads, [60])

    def test_a_build_of_before_a_push_to_honez_is_not_the_build_of_the_set(self):
        pushed = "9" * 40
        found, _, _ = self.look([pushed], {60: HONEZ_OF_THE_SET})
        self.assertEqual(
            found,
            resolve.DevBuildPending(
                PEPPY_BRANCH_COMMIT,
                f"run `{run_url(7)}` chose its honez when honez's branch of the set "
                f"was at `{HONEZ_BRANCH_COMMIT}`, and that branch is now at "
                f"`{pushed}`; re-run that run, which the Re-run box of the "
                "merge-set comment does",
            ),
        )

    def test_a_build_of_before_the_branch_of_honez_is_not_the_build_of_the_set(self):
        found, _, _ = self.look([HONEZ_BRANCH_COMMIT], {60: LOCKED_HONEZ})
        self.assertIsInstance(found, resolve.DevBuildPending)
        self.assertIn(
            "chose its honez when honez had no branch of the set, and that branch "
            f"is now at `{HONEZ_BRANCH_COMMIT}`",
            found.reason,
        )

    def test_a_build_whose_run_recorded_no_honez_waits_for_a_run_that_does(self):
        found, downloads, _ = self.look([HONEZ_BRANCH_COMMIT], {})
        self.assertEqual(
            found,
            resolve.DevBuildPending(
                PEPPY_BRANCH_COMMIT,
                f"run `{run_url(7)}` uploaded no honez record, and honez has a "
                f"branch of the set at `{HONEZ_BRANCH_COMMIT}`; merge `dev` into "
                "the peppy branch, whose CI then builds with honez's branch",
            ),
        )
        self.assertEqual(downloads, [])

    def test_a_set_without_a_branch_of_honez_takes_the_build_as_it_is(self):
        # The lockfiles of peppy give its honez, or honez's branch merged and
        # is gone: the build holds the head that merged.
        for record in (LOCKED_HONEZ, HONEZ_OF_THE_SET, None):
            with self.subTest(record=record):
                records = {} if record is None else {60: record}
                found, _, _ = self.look([None], records)
                self.assertEqual(found, uploaded_dev_build(honez=record))

    def test_a_branch_of_honez_left_behind_by_an_earlier_set_moves_nothing(self):
        # The run found the branch at this head and built with the commit of
        # the lockfiles: the branch is no change of the set.
        left_behind = resolve.HonezRecord(LOCKED_HONEZ.source, HONEZ_BRANCH_COMMIT)
        found, _, _ = self.look([HONEZ_BRANCH_COMMIT], {60: left_behind})
        self.assertEqual(found, uploaded_dev_build(honez=left_behind))

    def test_the_build_of_dev_reads_no_branch_of_honez(self):
        # peppy has no branch of the set: the job installs the build of
        # `dev`, which honez's branch of the set does not change.
        found, _, urls = self.look(
            [],
            {60: LOCKED_HONEZ},
            runs={
                PEPPY_DEV_COMMIT: {"dev": runs_response((7, "completed", "success"))}
            },
            heads={"dev": PEPPY_DEV_COMMIT},
        )
        self.assertEqual(
            found,
            resolve.UploadedDevBuild(
                "dev",
                PEPPY_DEV_COMMIT,
                ci_run("completed", "success"),
                dev_build_artifacts((70, False))[0],
                LOCKED_HONEZ,
            ),
        )
        self.assertEqual(urls, [resolve.PEPPY_CLONE_URL])

    def test_a_failed_read_of_the_honez_refs_is_transient(self):
        failed = ResolveError("git ls-remote … failed: fatal: unable to access")

        def ls_remote(url, patterns):
            if url == resolve.HONEZ_CLONE_URL:
                raise failed
            return ls_remote_output({SET_NAME: PEPPY_BRANCH_COMMIT})

        api = FakePeppyApi(self.RUNS, {7: [(70, False)]}, {7: {60: HONEZ_OF_THE_SET}})
        with (
            patch.object(resolve, "ls_remote", side_effect=ls_remote),
            self.assertRaises(resolve.TransientError) as refused,
        ):
            resolve.look_for_dev_build(SET_NAME, api)
        self.assertEqual(str(refused.exception), str(failed))

    def test_a_job_installs_the_build_with_the_honez_of_its_record(self):
        ls_remote = FakeLsRemote(
            [{SET_NAME: PEPPY_BRANCH_COMMIT, "dev": PEPPY_DEV_COMMIT}],
            [HONEZ_BRANCH_COMMIT],
        )
        api = FakePeppyApi(self.RUNS, {7: [(70, False)]}, {7: {60: HONEZ_OF_THE_SET}})
        with (
            tempfile.TemporaryDirectory() as directory,
            patch.object(resolve, "ls_remote", side_effect=ls_remote),
            patch.object(resolve, "GitHubReader", return_value=api),
            patch.object(
                resolve,
                "download_artifact_archive",
                return_value=Path(directory) / Arch.X86_64.archive_name,
            ),
        ):
            fetched = resolve.fetch_dev_build(SET_NAME, "token", Path(directory))
        self.assertEqual(fetched.build.honez, HONEZ_OF_THE_SET.source)
        self.assertEqual(
            fetched.build.description,
            f"the dev build of peppy branch `{SET_NAME}` at `{PEPPY_BRANCH_COMMIT}`, "
            f"built with honez at `{SET_NAME}` `{HONEZ_BRANCH_COMMIT}`",
        )


class HonezRecords(unittest.TestCase):
    def test_a_record_reads_back_as_it_was_written(self):
        for record in (HONEZ_OF_THE_SET, LOCKED_HONEZ):
            with self.subTest(record=record):
                text = json.dumps(resolve.honez_record_document(record))
                self.assertEqual(resolve.parse_honez_record(text), record)

    def test_the_record_names_a_ref_a_commit_and_the_head_the_run_found(self):
        self.assertEqual(
            resolve.honez_record_document(HONEZ_OF_THE_SET),
            {
                "ref": SET_NAME,
                "commit": HONEZ_BRANCH_COMMIT,
                "set_branch_head": HONEZ_BRANCH_COMMIT,
            },
        )
        self.assertEqual(
            resolve.honez_record_document(LOCKED_HONEZ),
            {
                "ref": "Cargo.lock",
                "commit": HONEZ_LOCKED_COMMIT,
                "set_branch_head": None,
            },
        )

    def test_a_record_of_a_later_peppy_ci_can_hold_more(self):
        document = {**resolve.honez_record_document(LOCKED_HONEZ), "later": True}
        self.assertEqual(resolve.parse_honez_record(json.dumps(document)), LOCKED_HONEZ)

    def test_a_malformed_record_is_refused(self):
        whole = resolve.honez_record_document(HONEZ_OF_THE_SET)
        for text in (
            "not json",
            json.dumps([whole]),
            json.dumps({"ref": SET_NAME, "commit": HONEZ_BRANCH_COMMIT}),
            json.dumps({**whole, "ref": ""}),
            json.dumps({**whole, "ref": None}),
            json.dumps({**whole, "commit": "short"}),
            json.dumps({**whole, "commit": HONEZ_BRANCH_COMMIT.upper()}),
            json.dumps({**whole, "set_branch_head": "short"}),
        ):
            with self.subTest(text=text), self.assertRaises(ResolveError):
                resolve.parse_honez_record(text)

    def test_the_record_is_named_after_the_check_run_of_its_job(self):
        self.assertEqual(
            resolve.honez_record_artifact_name(51725241954),
            "peppy-ci-honez-51725241954",
        )

    def test_the_record_is_read_from_the_artifact_zip(self):
        self.assertEqual(
            resolve.honez_record_of_bundle(honez_record_bundle(LOCKED_HONEZ)),
            LOCKED_HONEZ,
        )
        with self.assertRaises(ResolveError) as refused:
            resolve.honez_record_of_bundle(
                honez_record_bundle(LOCKED_HONEZ, name="other.json")
            )
        self.assertEqual(
            str(refused.exception),
            "the honez record artifact holds other.json, not peppy-ci-honez.json",
        )

    def record_of(self, dev_build, *records):
        """The id of the record of the dev build `dev_build`, an id or an
        (id, seconds) pair, among `records`."""
        build_id, *seconds = dev_build if isinstance(dev_build, tuple) else [dev_build]
        (build,) = dev_build_artifacts((build_id, False, *seconds))
        found = resolve.honez_record_of(
            build, [build, *honez_record_artifacts(*records)]
        )
        return None if found is None else found.id

    def test_the_ids_of_the_artifacts_do_not_order_them(self):
        # As GitHub numbered the artifacts of a run of peppy: the record,
        # which the first job uploaded 517 seconds before the dev build, has
        # the higher id.
        self.assertEqual(
            self.record_of((17315499265, 537), (17316405377, False, 20)),
            17316405377,
        )
        # A record that GitHub created after the build is the record of a
        # later attempt, whatever its id.
        self.assertIsNone(self.record_of((70, 500), (60, False, 900)))
        self.assertEqual(
            self.record_of((70, 500), (90, False, 100), (60, False, 900)), 90
        )

    def test_the_record_of_a_build_is_the_newest_one_older_than_the_build(self):
        # Attempt 1 uploaded the record 60 then the build 70, and attempt 2
        # the record 80 then the build 90.
        self.assertEqual(self.record_of(70, (60, False), (80, False)), 60)
        self.assertEqual(self.record_of(90, (60, False), (80, False)), 80)

    def test_a_build_of_an_attempt_without_its_first_job_keeps_the_record(self):
        # Attempt 2 ran the build again and not the first job: it built with
        # the honez of the record of attempt 1.
        self.assertEqual(self.record_of(90, (60, False)), 60)

    def test_a_build_without_an_older_record_has_none(self):
        self.assertIsNone(self.record_of(70))
        self.assertIsNone(self.record_of(70, (80, False)))

    def test_an_expired_record_tells_nothing(self):
        self.assertIsNone(self.record_of(70, (60, True)))
        # The record of the attempt of the build expired: an older one is
        # not its record.
        self.assertIsNone(self.record_of(90, (60, False), (80, True)))

    def test_only_honez_records_are_records(self):
        (dev_build,) = dev_build_artifacts((70, False))
        other = resolve.parse_artifacts(artifacts_response("sticky-disk", (60, False)))
        self.assertIsNone(resolve.honez_record_of(dev_build, [dev_build, *other]))

    def test_a_branch_that_is_where_the_run_found_it_moves_nothing(self):
        run = ci_run("completed", "success")
        self.assertIsNone(
            resolve.honez_moved_reason(HONEZ_OF_THE_SET, HONEZ_BRANCH_COMMIT, run)
        )
        for record in (HONEZ_OF_THE_SET, LOCKED_HONEZ, None):
            with self.subTest(record=record):
                self.assertIsNone(resolve.honez_moved_reason(record, None, run))


class FakeLsRemote:
    """A stand-in for `git ls-remote`: the branch heads of peppy of each read
    of peppy in turn, and the head of honez's branch of the set of each read
    of honez in turn, None where honez has no such branch. It records the URL
    of each read."""

    def __init__(self, peppy_heads, honez_heads=()):
        self.peppy_heads = iter(peppy_heads)
        self.honez_heads = iter(honez_heads)
        self.urls = []

    def __call__(self, url, patterns):
        self.urls.append(url)
        if url == resolve.PEPPY_CLONE_URL:
            return ls_remote_output(next(self.peppy_heads))
        assert url == resolve.HONEZ_CLONE_URL, url
        assert patterns == [f"refs/heads/{SET_NAME}"], patterns
        head = next(self.honez_heads)
        return "" if head is None else ls_remote_output({SET_NAME: head})


class FakePeppyApi:
    """A stand-in for the GitHubReader of a job, which answers the reads of a
    look: the CI runs of a commit, on the branch the query names or on every
    branch as GitHub gives them, the artifacts of a run (its dev builds, and
    its honez records by artifact id), and the zip of a honez record."""

    RUNS_PATH = (
        f"/repos/{resolve.PEPPY_REPOSITORY}/actions/workflows/"
        f"{resolve.PEPPY_CI_WORKFLOW}/runs"
    )
    ARTIFACTS_PATH = re.compile(
        rf"/repos/{resolve.PEPPY_REPOSITORY}/actions/runs/(\d+)/artifacts"
    )

    def __init__(self, runs_by_commit, artifacts_by_run, records=None):
        self.runs_by_commit = runs_by_commit
        self.artifacts_by_run = artifacts_by_run
        self.records = records or {}
        self.downloads = []

    def get_json(self, path, query):
        if path == self.RUNS_PATH:
            by_branch = self.runs_by_commit.get(query["head_sha"], {})
            if "branch" in query:
                return by_branch.get(query["branch"], runs_response())
            runs = [
                run
                for response in by_branch.values()
                for run in response["workflow_runs"]
            ]
            return {"total_count": len(runs), "workflow_runs": runs}
        run_id = int(self.ARTIFACTS_PATH.fullmatch(path).group(1))
        assert query == {"per_page": 100}, query
        dev_builds = artifacts_response(
            resolve.DEV_BUILD_ARTIFACT, *self.artifacts_by_run[run_id]
        )
        records = [
            artifact
            for artifact_id in self.records.get(run_id, {})
            for artifact in artifacts_response(
                resolve.honez_record_artifact_name(artifact_id * 1000),
                (artifact_id, False),
            )["artifacts"]
        ]
        return {"artifacts": [*dev_builds["artifacts"], *records]}

    def artifact(self, artifact):
        self.downloads.append(artifact.id)
        records = {
            artifact_id: record
            for by_id in self.records.values()
            for artifact_id, record in by_id.items()
        }
        return honez_record_bundle(records[artifact.id])


class FakeClock:
    """The clock of a wait. A sleep moves it on at once, and so can a look."""

    def __init__(self):
        self.now = 0.0
        self.sleeps = []

    def monotonic(self):
        return self.now

    def sleep(self, seconds):
        self.sleeps.append(seconds)
        self.now += seconds


class Looks:
    """The results of each look for the dev build in turn: a result, or an
    error the look raises; the last one repeats. Each look takes
    `seconds_each` on `clock`. It counts the looks."""

    def __init__(self, *results, clock, seconds_each=0):
        self.results = list(results)
        self.clock = clock
        self.seconds_each = seconds_each
        self.count = 0

    def __call__(self):
        result = self.results[min(self.count, len(self.results) - 1)]
        self.count += 1
        self.clock.now += self.seconds_each
        if isinstance(result, Exception):
            raise result
        return result


def waiting_line(state):
    return f"{state}; looking again every {resolve.DEV_BUILD_POLL_SECONDS} s."


BAD_GATEWAY = resolve.TransientError(
    "GET https://api.github.com/x failed: HTTP 502 Bad Gateway"
)


class WaitForDevBuild(unittest.TestCase):
    """The wait of a `wait-only` job, on a fake clock: nothing sleeps."""

    def setUp(self):
        self.clock = FakeClock()

    def wait(self, looks):
        output = io.StringIO()
        with redirect_stdout(output):
            found = resolve.wait_for_dev_build(
                looks, self.clock.monotonic, self.clock.sleep
            )
        return found, output.getvalue()

    def wait_until_refused(self, looks):
        with (
            redirect_stdout(io.StringIO()),
            self.assertRaises(ResolveError) as refused,
        ):
            resolve.wait_for_dev_build(looks, self.clock.monotonic, self.clock.sleep)
        return refused.exception

    def test_an_uploaded_build_ends_the_wait_at_once(self):
        found, log = self.wait(Looks(uploaded_dev_build(), clock=self.clock))
        self.assertEqual(found, uploaded_dev_build())
        self.assertEqual(self.clock.sleeps, [])
        self.assertEqual(log, "")

    def test_the_wait_looks_again_until_the_build_is_uploaded(self):
        looks = Looks(
            pending_dev_build(),
            pending_dev_build(),
            uploaded_dev_build(),
            clock=self.clock,
        )
        found, log = self.wait(looks)
        self.assertEqual(found, uploaded_dev_build())
        self.assertEqual(looks.count, 3)
        self.assertEqual(self.clock.sleeps, [resolve.DEV_BUILD_POLL_SECONDS] * 2)
        # The same state is logged once.
        self.assertEqual(
            log.splitlines(), [waiting_line(pending_dev_build().not_ready())]
        )

    def test_the_log_gets_each_new_state_of_the_build(self):
        queued = resolve.DevBuildPending(PEPPY_BRANCH_COMMIT, "run `r` is `queued`")
        running = resolve.DevBuildPending(
            PEPPY_BRANCH_COMMIT, "run `r` is `in_progress`"
        )
        _, log = self.wait(
            Looks(queued, running, running, uploaded_dev_build(), clock=self.clock)
        )
        self.assertEqual(
            log.splitlines(),
            [waiting_line(queued.not_ready()), waiting_line(running.not_ready())],
        )

    def test_a_look_that_fails_for_a_transient_cause_does_not_stop_the_wait(self):
        looks = Looks(
            pending_dev_build(), BAD_GATEWAY, uploaded_dev_build(), clock=self.clock
        )
        found, log = self.wait(looks)
        self.assertEqual(found, uploaded_dev_build())
        self.assertEqual(looks.count, 3)
        self.assertEqual(
            log.splitlines(),
            [
                waiting_line(pending_dev_build().not_ready()),
                waiting_line(
                    "peppy dev build not found yet: the look failed (GET "
                    "https://api.github.com/x failed: HTTP 502 Bad Gateway)"
                ),
            ],
        )

    def test_the_wait_stops_after_its_limit_counting_the_time_of_the_looks(self):
        looks = Looks(pending_dev_build(), clock=self.clock, seconds_each=1)
        refused = self.wait_until_refused(looks)
        # It stops at the first look past the limit, and the looks took part
        # of the time: the sleeps alone come short of the limit.
        self.assertGreaterEqual(self.clock.now, resolve.DEV_BUILD_WAIT_SECONDS)
        self.assertLess(
            self.clock.now,
            resolve.DEV_BUILD_WAIT_SECONDS + 1 + resolve.DEV_BUILD_POLL_SECONDS,
        )
        self.assertLess(sum(self.clock.sleeps), resolve.DEV_BUILD_WAIT_SECONDS)
        self.assertEqual(looks.count, len(self.clock.sleeps) + 1)
        self.assertEqual(
            str(refused),
            f"stopped waiting after 20 minutes: {pending_dev_build().not_ready()}; "
            "re-run this job when the peppy dev build is uploaded.",
        )

    def test_looks_that_keep_failing_stop_at_the_limit(self):
        refused = self.wait_until_refused(Looks(BAD_GATEWAY, clock=self.clock))
        self.assertGreaterEqual(self.clock.now, resolve.DEV_BUILD_WAIT_SECONDS)
        self.assertIn(f"the look failed ({BAD_GATEWAY})", str(refused))

    def test_a_build_that_never_comes_stops_the_wait_at_once(self):
        never = ResolveError(
            "peppy CI run `x` produced no dev build; fix peppy CI first."
        )
        looks = Looks(
            pending_dev_build(), never, uploaded_dev_build(), clock=self.clock
        )
        refused = self.wait_until_refused(looks)
        self.assertIs(refused, never)
        self.assertEqual(looks.count, 2)
        self.assertEqual(self.clock.sleeps, [resolve.DEV_BUILD_POLL_SECONDS])


def action_inputs(
    trigger=None,
    wait_only=True,
    under_test=NODES_HUB,
    token=None,
    runner_temp=Path("/runner/temp"),
):
    return resolve.ActionInputs(
        hub_path=f"/runner/work/{under_test.name}/{under_test.name}",
        github_token="token",
        private_hubs_token=token,
        wait_only=wait_only,
        under_test=under_test,
        trigger=trigger
        or resolve.parse_trigger("pull_request", pull_request_event(SET_NAME)),
        machine="x86_64",
        runner_temp=runner_temp,
    )


class WaitForPeppy(unittest.TestCase):
    def wait_for_peppy(self, inputs, *found):
        """What each look of the wait of `inputs` looks for, with the token of
        its reader; what the wait prints; and the readers of the looks. The
        looks find `found` in turn, then the uploaded build."""
        looked_for = []
        results = iter([*found, uploaded_dev_build()])

        def look(set_name, github):
            looked_for.append((set_name, github.token, id(github)))
            return next(results)

        clock = FakeClock()
        output = io.StringIO()
        with (
            patch.object(resolve, "look_for_dev_build", side_effect=look),
            redirect_stdout(output),
        ):
            resolve.wait_for_peppy(inputs, clock.monotonic, clock.sleep)
        return (
            [(set_name, token) for set_name, token, _ in looked_for],
            output.getvalue(),
            {reader for _, _, reader in looked_for},
        )

    def test_every_look_of_the_wait_sends_the_etags_of_one_reader(self):
        looked_for, _, readers = self.wait_for_peppy(
            action_inputs(), pending_dev_build(), pending_dev_build()
        )
        self.assertEqual(looked_for, [(SET_NAME, "token")] * 3)
        self.assertEqual(len(readers), 1)

    def test_the_wait_looks_for_the_dev_build_of_the_peppy_branch_of_the_set(self):
        looked_for, log, _ = self.wait_for_peppy(action_inputs())
        self.assertEqual(looked_for, [(SET_NAME, "token")])
        self.assertEqual(
            log,
            f"The dev build of peppy branch `{SET_NAME}` at `{PEPPY_BRANCH_COMMIT}` "
            f"is uploaded: {run_url(7)}\n",
        )

    def test_a_job_that_installs_no_dev_build_waits_for_nothing(self):
        fork = resolve.parse_trigger(
            "pull_request", pull_request_event(SET_NAME, "someone/nodes-hub")
        )
        looked_for, log, _ = self.wait_for_peppy(action_inputs(trigger=fork))
        self.assertEqual(looked_for, [])
        self.assertEqual(
            log,
            "Nothing to wait for: this job installs a `latest-release` peppy, not "
            "a dev build.\n",
        )


VERSION = "v0.31.2"
RELEASE_TAG = "peppy-release/v0.31.2"


def tag_object_of(hub):
    """The object an annotated tag of the release is, in `hub`."""
    return commit_of(hub, "tag object")


def release_ls_remote_output(hub, tagged, annotated):
    """What `git ls-remote` reports for the release patterns of `hub`: the
    head of `main`, and the tag of the release when `tagged`, annotated or
    lightweight."""
    lines = [f"{commit_of(hub, 'main')}\trefs/heads/main"]
    if tagged and annotated:
        lines.append(f"{tag_object_of(hub)}\trefs/tags/{RELEASE_TAG}")
        lines.append(f"{commit_of(hub, RELEASE_TAG)}\trefs/tags/{RELEASE_TAG}^{{}}")
    elif tagged:
        lines.append(f"{commit_of(hub, RELEASE_TAG)}\trefs/tags/{RELEASE_TAG}")
    return "\n".join(lines) + "\n"


class FakeRemotes:
    """`git ls-remote` of every hub, as the release reads them. It records
    each read: the hub, and the token the read was given."""

    def __init__(self, test, tagged_in=(), annotated=True):
        self.test = test
        self.tagged_in = tagged_in
        self.annotated = annotated
        self.reads = []

    def __call__(self, hub, patterns, token):
        self.test.assertEqual(patterns, resolve.release_ref_patterns(VERSION))
        self.reads.append((hub, token))
        return release_ls_remote_output(hub, hub.name in self.tagged_in, self.annotated)


def read_release_set(test, tagged_in=(), annotated=True):
    """The release set of VERSION as read from hubs of which those named by
    `tagged_in` carry its tag."""
    remotes = FakeRemotes(test, tagged_in, annotated)
    with patch.object(resolve, "ls_remote_hub", side_effect=remotes):
        return resolve.read_release_set(VERSION, TOKEN), remotes


def release_set_text(**replaced):
    """A release set as `release-set` writes it, every hub at main, with the
    entries of `replaced` (by hub name) swapped in."""
    entries = {
        hub.name: {"ref": "main", "commit": commit_of(hub, "main")}
        for hub in resolve.HUBS
    }
    entries.update(replaced)
    return json.dumps({"hubs": entries})


class ReleaseVersion(unittest.TestCase):
    def test_a_release_version_is_v_major_minor_patch(self):
        for text, version in (
            ("v0.31.2", "v0.31.2"),
            (" v0.31.2\n", "v0.31.2"),
            ("v10.0.123", "v10.0.123"),
        ):
            with self.subTest(text=text):
                self.assertEqual(resolve.parse_release_version(text), version)

    def test_every_other_form_is_refused(self):
        for text in (
            "v0.31.2-rc1",
            "0.31.2",
            "v0.31",
            "v0.31.2.1",
            "V0.31.2",
            "v0.31.x",
            "v0..2",
            "v0.3\u0661.2",
            "",
        ):
            with self.subTest(text=text):
                with self.assertRaises(ResolveError) as refused:
                    resolve.parse_release_version(text)
                self.assertIn("v<MAJOR>.<MINOR>.<PATCH>", str(refused.exception))
                self.assertIn(
                    "Every published peppy binary reads the hub tags "
                    "peppy-release/<its version>, and a binary of any other "
                    "version reads the hubs' main",
                    str(refused.exception),
                )

    def test_the_hub_tag_of_a_release(self):
        self.assertEqual(resolve.hub_release_tag(VERSION), RELEASE_TAG)


class ReleaseRefs(unittest.TestCase):
    def test_the_patterns_name_main_the_tag_and_the_commit_it_names(self):
        self.assertEqual(
            resolve.release_ref_patterns(VERSION),
            [
                "refs/heads/main",
                f"refs/tags/{RELEASE_TAG}",
                f"refs/tags/{RELEASE_TAG}^{{}}",
            ],
        )

    def test_an_annotated_tag_is_peeled_to_its_commit(self):
        output = (
            f"{'1' * 40}\trefs/heads/main\n"
            f"{'2' * 40}\trefs/tags/{RELEASE_TAG}\n"
            f"{'3' * 40}\trefs/tags/{RELEASE_TAG}^{{}}\n"
        )
        self.assertEqual(resolve.parse_ls_remote_tags(output), {RELEASE_TAG: "3" * 40})

    def test_a_lightweight_tag_names_its_commit(self):
        output = f"{'2' * 40}\trefs/tags/{RELEASE_TAG}\n"
        self.assertEqual(resolve.parse_ls_remote_tags(output), {RELEASE_TAG: "2" * 40})

    def test_tags_are_keyed_by_their_exact_name(self):
        output = (
            f"{'4' * 40}\trefs/tags/x/refs/tags/{RELEASE_TAG}\n"
            f"{'5' * 40}\trefs/heads/{RELEASE_TAG}\n"
        )
        self.assertEqual(
            resolve.parse_ls_remote_tags(output),
            {f"x/refs/tags/{RELEASE_TAG}": "4" * 40},
        )


class ReleaseSet(unittest.TestCase):
    def test_without_a_tag_every_hub_is_at_the_head_of_main(self):
        hub_set, remotes = read_release_set(self)
        self.assertEqual(
            [resolved.hub for resolved in hub_set.hubs], list(resolve.HUBS)
        )
        for resolved in hub_set.hubs:
            with self.subTest(hub=resolved.hub.name):
                self.assertEqual(resolved.origin, HubOrigin.MAIN)
                self.assertEqual(resolved.ref, "main")
                self.assertEqual(resolved.commit, commit_of(resolved.hub, "main"))
        self.assertEqual(hub_set.notes, ())
        # Each hub is read once, with the token of the release.
        self.assertEqual(remotes.reads, [(hub, TOKEN) for hub in resolve.HUBS])

    def test_a_hub_that_carries_the_tag_is_at_the_commit_it_names(self):
        tagged_in = {"contracts-hub", "private-nodes-hub"}
        hub_set, _ = read_release_set(self, tagged_in=tagged_in)
        for resolved in hub_set.hubs:
            with self.subTest(hub=resolved.hub.name):
                if resolved.hub.name in tagged_in:
                    self.assertEqual(resolved.origin, HubOrigin.RELEASE_TAG)
                    self.assertEqual(resolved.ref, RELEASE_TAG)
                    # The commit, never the annotated tag's own object.
                    self.assertEqual(
                        resolved.commit, commit_of(resolved.hub, RELEASE_TAG)
                    )
                else:
                    self.assertEqual(resolved.origin, HubOrigin.MAIN)
                    self.assertEqual(resolved.commit, commit_of(resolved.hub, "main"))
        (note,) = hub_set.notes
        self.assertIn(
            f"contracts-hub, private-nodes-hub already carry `{RELEASE_TAG}`", note
        )
        self.assertIn("start a new run with the next patch number", note)

    def test_a_lightweight_tag_is_used_too(self):
        hub_set, _ = read_release_set(self, tagged_in={"mcp-hub"}, annotated=False)
        mcp_hub = by_name(hub_set)["mcp-hub"]
        self.assertEqual(mcp_hub.origin, HubOrigin.RELEASE_TAG)
        self.assertEqual(mcp_hub.commit, commit_of(mcp_hub.hub, RELEASE_TAG))

    def test_a_hub_with_neither_the_tag_nor_main_is_refused(self):
        with self.assertRaises(ResolveError) as refused:
            resolve.choose_release_hub(
                NODES_HUB, VERSION, resolve.HubRefs(heads={}, tags={})
            )
        self.assertEqual(
            str(refused.exception),
            f"nodes-hub carries no tag `{RELEASE_TAG}` and has no branch `main`",
        )

    def test_the_tag_needs_no_main(self):
        resolved = resolve.choose_release_hub(
            NODES_HUB, VERSION, resolve.HubRefs(heads={}, tags={RELEASE_TAG: "7" * 40})
        )
        self.assertEqual(resolved.commit, "7" * 40)


class ReleaseSetFile(unittest.TestCase):
    def test_the_recorded_set_reads_back_as_it_was_written(self):
        hub_set, _ = read_release_set(self, tagged_in={"launchers-hub"})
        text = json.dumps(resolve.release_set_document(hub_set))
        read_back = resolve.parse_release_set(text)
        self.assertEqual(
            [(r.hub, r.ref, r.commit) for r in read_back.hubs],
            [(r.hub, r.ref, r.commit) for r in hub_set.hubs],
        )

    def test_a_hub_of_a_release_set_comes_from_the_release_set(self):
        hub_set = resolve.parse_release_set(release_set_text())
        self.assertIsNone(hub_set.name)
        self.assertEqual(hub_set.notes, ())
        self.assertEqual(
            [resolved.hub for resolved in hub_set.hubs], list(resolve.HUBS)
        )
        for resolved in hub_set.hubs:
            with self.subTest(hub=resolved.hub.name):
                self.assertEqual(resolved.origin, HubOrigin.RELEASE_SET)

    def refusal(self, text):
        with self.assertRaises(ResolveError) as refused:
            resolve.parse_release_set(text)
        return str(refused.exception)

    def test_a_release_set_leaving_out_a_hub_is_refused(self):
        for hub in resolve.HUBS:
            with self.subTest(hub=hub.name):
                entries = json.loads(release_set_text())["hubs"]
                del entries[hub.name]
                self.assertIn(
                    f"leaves out {hub.name}",
                    self.refusal(json.dumps({"hubs": entries})),
                )

    def test_a_release_set_that_is_not_json_is_refused(self):
        self.assertIn("is not JSON", self.refusal("{hubs: "))

    def test_a_release_set_of_the_wrong_shape_is_refused(self):
        for text in (
            "[]",
            "{}",
            '{"hubs": []}',
            json.dumps({"hubs": {}, "name": "x"}),
        ):
            with self.subTest(text=text):
                self.assertIn("must have the shape", self.refusal(text))

    def test_a_release_set_entry_of_the_wrong_shape_is_refused(self):
        commit = commit_of(NODES_HUB, "main")
        for entry in (
            "main",
            {"commit": commit},
            {"ref": "main", "commit": commit, "extra": 1},
            {"ref": "", "commit": commit},
            {"ref": 1, "commit": commit},
        ):
            with self.subTest(entry=entry):
                self.assertIn(
                    "entry of contracts-hub must have the shape",
                    self.refusal(release_set_text(**{"contracts-hub": entry})),
                )

    def test_a_release_set_naming_an_unknown_hub_is_refused(self):
        refusal = self.refusal(
            release_set_text(peppy={"ref": "dev", "commit": "0" * 40})
        )
        self.assertIn("unknown hub `peppy`", refusal)
        for hub in resolve.HUBS:
            self.assertIn(hub.name, refusal)

    def test_a_release_set_with_a_bad_commit_is_refused(self):
        for commit in ("A" * 40, "a" * 39, "a" * 41, "main", "g" * 40):
            with self.subTest(commit=commit):
                refusal = self.refusal(
                    release_set_text(**{"mcp-hub": {"ref": "main", "commit": commit}})
                )
                self.assertIn(f"records `{commit}` for mcp-hub", refusal)

    def test_the_release_repositories_file_pins_every_hub_at_its_commit(self):
        hub_set = resolve.parse_release_set(
            release_set_text(**{"mcp-hub": {"ref": RELEASE_TAG, "commit": "9" * 40}})
        )
        entries = json.loads(resolve.release_repositories_file(hub_set, STAGING_DIR))
        self.assertEqual(
            entries,
            [
                {
                    "id": hub.repository_id,
                    "type": "git",
                    "url": hub.clone_url
                    if hub in PUBLIC_HUBS
                    else f"file://{STAGING_DIR}/{hub.name}.git",
                    "ref": "9" * 40
                    if hub.name == "mcp-hub"
                    else commit_of(hub, "main"),
                }
                for hub in resolve.HUBS
            ],
        )

    def test_the_default_hubs_repositories_file_pins_the_public_hubs_alone(self):
        hub_set = resolve.parse_release_set(
            release_set_text(**{"mcp-hub": {"ref": RELEASE_TAG, "commit": "9" * 40}})
        )
        entries = json.loads(resolve.default_hubs_repositories_file(hub_set))
        self.assertEqual(
            entries,
            [
                {
                    "id": hub.repository_id,
                    "type": "git",
                    "url": hub.clone_url,
                    "ref": "9" * 40
                    if hub.name == "mcp-hub"
                    else commit_of(hub, "main"),
                }
                for hub in PUBLIC_HUBS
            ],
        )

    def test_the_index_check_of_a_hub_of_mcp_exposures_validates_them(self):
        checkout = Path("/checkouts/hub")
        for hub in resolve.HUBS:
            with self.subTest(hub=hub.name):
                expected = ["repo", "index", "/checkouts/hub", "--check"]
                if hub.name in ("mcp-hub", "private-mcp-hub"):
                    expected.append("--validate-mcp-exposures")
                self.assertEqual(resolve.index_check_arguments(hub, checkout), expected)

    def test_the_hub_names_of_a_set_are_one_comma_separated_list(self):
        hub_set = resolve.parse_release_set(release_set_text())
        self.assertEqual(
            resolve.hub_names(hub_set), ",".join(hub.name for hub in resolve.HUBS)
        )


class ReleaseSummaries(unittest.TestCase):
    def test_the_set_summary_names_every_hub_and_the_tag_note(self):
        hub_set, _ = read_release_set(self, tagged_in={"pairings-hub"})
        summary = resolve.release_set_summary(VERSION, hub_set)
        rows = [line for line in summary.splitlines() if line.startswith("| ")]
        self.assertEqual(len(rows), 2 + len(resolve.HUBS))
        pairings_hub = resolve.HUBS_BY_NAME["pairings-hub"]
        self.assertIn(
            f"| pairings-hub | 1004 | its tag of this peppy release | `{RELEASE_TAG}` "
            f"| `{commit_of(pairings_hub, RELEASE_TAG)}` |",
            rows,
        )
        self.assertIn("- pairings-hub already carries", summary)


class ReleaseCommands(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)
        self.summary = self.directory / "summary.md"
        self.outputs = self.directory / "outputs"
        for path in (self.summary, self.outputs):
            path.touch()
        environment = patch.dict(
            os.environ,
            {
                "GITHUB_STEP_SUMMARY": str(self.summary),
                "GITHUB_OUTPUT": str(self.outputs),
            },
        )
        environment.start()
        self.addCleanup(environment.stop)

    def run_main(self, *argv):
        output = io.StringIO()
        with redirect_stdout(output):
            status = resolve.main(list(argv))
        return status, output.getvalue()

    def test_release_set_records_the_set_and_names_its_hubs(self):
        output = self.directory / "hub-set" / "hub-set.json"
        remotes = FakeRemotes(self, tagged_in={"nodes-hub"})
        with (
            patch.dict(os.environ, {resolve.PRIVATE_HUBS_TOKEN_VARIABLE: TOKEN.value}),
            patch.object(resolve, "ls_remote_hub", side_effect=remotes),
        ):
            status, log = self.run_main(
                "release-set", "--tag", VERSION, "--output", str(output)
            )
        self.assertEqual(status, 0)
        self.assertEqual(remotes.reads, [(hub, TOKEN) for hub in resolve.HUBS])
        self.assertNotIn(TOKEN.value, log)
        hub_set = resolve.parse_release_set(output.read_text())
        self.assertEqual(by_name(hub_set)["nodes-hub"].ref, RELEASE_TAG)
        self.assertEqual(
            self.outputs.read_text(),
            f"hubs={','.join(hub.name for hub in resolve.HUBS)}\n",
        )
        self.assertIn(
            "### The hub commits peppy v0.31.2 tests and tags", self.summary.read_text()
        )
        self.assertIn('set: {"hubs":{"nodes-hub":', log)

    def test_a_malformed_version_is_refused_before_any_hub_is_read(self):
        output = self.directory / "hub-set.json"
        with patch.object(resolve, "run_git", side_effect=AssertionError("read")):
            status, log = self.run_main(
                "release-set", "--tag", "v0.31.2-rc1", "--output", str(output)
            )
        self.assertEqual(status, 1)
        self.assertTrue(log.startswith("::error::`v0.31.2-rc1` is not a peppy release"))
        self.assertFalse(output.exists())

    def test_without_the_token_no_hub_is_read(self):
        output = self.directory / "hub-set.json"
        with (
            patch.dict(os.environ, {resolve.PRIVATE_HUBS_TOKEN_VARIABLE: ""}),
            patch.object(resolve, "run_git", side_effect=AssertionError("read")),
        ):
            status, log = self.run_main(
                "release-set", "--tag", VERSION, "--output", str(output)
            )
        self.assertEqual(status, 1)
        self.assertTrue(
            log.startswith(
                "::error::The peppy release needs a token that reads the private hubs"
            )
        )
        self.assertFalse(output.exists())

    def test_without_a_subcommand_the_action_runs(self):
        self.assertIsNone(resolve.parse_arguments([]).command)


class ActionCommand(unittest.TestCase):
    def environment(self, directory, wait_only, private_hubs_token=""):
        """The variables the runner and action.yml give the script."""
        event = Path(directory) / "event.json"
        event.write_text(json.dumps(pull_request_event(SET_NAME)))
        return patch.dict(
            os.environ,
            {
                "INPUT_HUB_PATH": "/runner/work/nodes-hub/nodes-hub",
                "INPUT_GITHUB_TOKEN": "token",
                "INPUT_WAIT_ONLY": wait_only,
                "PRIVATE_HUBS_TOKEN": private_hubs_token,
                "GITHUB_REPOSITORY": "Peppy-bot/nodes-hub",
                "GITHUB_EVENT_NAME": "pull_request",
                "GITHUB_EVENT_PATH": str(event),
                "RUNNER_TEMP": directory,
            },
        )

    def test_wait_only_is_a_flag(self):
        for text, wait_only in (("true", True), ("false", False)):
            with (
                self.subTest(text=text),
                tempfile.TemporaryDirectory() as directory,
                self.environment(directory, text),
            ):
                self.assertIs(resolve.inputs_from_environment().wait_only, wait_only)

    def test_the_job_holds_the_token_the_action_made_or_none(self):
        for text, token in ((TOKEN.value, TOKEN), ("", None)):
            with (
                self.subTest(text=text),
                tempfile.TemporaryDirectory() as directory,
                self.environment(directory, "false", private_hubs_token=text),
            ):
                self.assertEqual(
                    resolve.inputs_from_environment().private_hubs_token, token
                )
                # The script holds the token, and its environment does not.
                self.assertNotIn(resolve.PRIVATE_HUBS_TOKEN_VARIABLE, os.environ)

    def test_refused_inputs_leave_no_token_in_the_environment(self):
        with (
            tempfile.TemporaryDirectory() as directory,
            self.environment(directory, "yes", private_hubs_token=TOKEN.value),
        ):
            with self.assertRaises(ResolveError):
                resolve.inputs_from_environment()
            self.assertNotIn(resolve.PRIVATE_HUBS_TOKEN_VARIABLE, os.environ)

    def test_a_wait_only_that_is_not_a_flag_is_refused(self):
        with (
            tempfile.TemporaryDirectory() as directory,
            self.environment(directory, "yes"),
            self.assertRaises(ResolveError) as refused,
        ):
            resolve.inputs_from_environment()
        self.assertEqual(
            str(refused.exception), "`wait-only` must be `true` or `false`, got `yes`"
        )

    def test_a_wait_only_job_waits_and_installs_nothing(self):
        for wait_only, called, not_called in (
            (True, "wait_for_peppy", "run"),
            (False, "run", "wait_for_peppy"),
        ):
            inputs = action_inputs(wait_only=wait_only)
            with (
                self.subTest(wait_only=wait_only),
                patch.object(resolve, "inputs_from_environment", return_value=inputs),
                patch.object(resolve, called) as expected,
                patch.object(
                    resolve, not_called, side_effect=AssertionError(not_called)
                ),
            ):
                self.assertEqual(resolve.main([]), 0)
                expected.assert_called_once_with(inputs)


class JobFiles(unittest.TestCase):
    HUB_PATH = "/runner/work/nodes-hub/nodes-hub"

    def repositories(self, hub_set):
        """The entries of the repositories.json5 of the job of `hub_set`."""
        return json.loads(
            resolve.repositories_file(hub_set, self.HUB_PATH, STAGING_DIR)
        )

    def test_the_repositories_file_pins_every_hub_of_the_set(self):
        hub_set = choose_by_branch(set_branch_in={"contracts-hub"})
        entries = self.repositories(hub_set)
        self.assertEqual(
            [entry["id"] for entry in entries], [1000, 1001, 1002, 1003, 1004]
        )
        by_id = {entry["id"]: entry for entry in entries}
        self.assertEqual(by_id[1000], {"id": 1000, "type": "fs", "path": self.HUB_PATH})
        contracts_hub = resolve.HUBS_BY_NAME["contracts-hub"]
        self.assertEqual(
            by_id[1002],
            {
                "id": 1002,
                "type": "git",
                "url": "https://github.com/Peppy-bot/contracts-hub.git",
                "ref": commit_of(contracts_hub, SET_NAME),
            },
        )
        for name in ("launchers-hub", "mcp-hub", "pairings-hub"):
            hub = resolve.HUBS_BY_NAME[name]
            with self.subTest(hub=name):
                self.assertEqual(
                    by_id[hub.repository_id],
                    {
                        "id": hub.repository_id,
                        "type": "git",
                        "url": f"https://github.com/Peppy-bot/{name}.git",
                        "ref": commit_of(hub, "main"),
                    },
                )

    def test_the_daemon_of_a_private_hub_reads_its_private_siblings_staged(self):
        private_mcp_hub = resolve.HUBS_BY_NAME["private-mcp-hub"]
        hub_set = choose_by_branch(
            PRIVATE_NODES_HUB, set_branch_in={"private-mcp-hub", "mcp-hub"}
        )
        entries = self.repositories(hub_set)
        self.assertEqual(
            [entry["id"] for entry in entries],
            [1000, 1001, 1002, 1003, 1004, 2000, 2001, 2002, 2003, 2004],
        )
        by_id = {entry["id"]: entry for entry in entries}
        # The hub under test is its checkout, private as it is.
        self.assertEqual(by_id[2000], {"id": 2000, "type": "fs", "path": self.HUB_PATH})
        self.assertEqual(
            by_id[2003],
            {
                "id": 2003,
                "type": "git",
                "url": "file:///runner/temp/private-hubs/private-mcp-hub.git",
                "ref": commit_of(private_mcp_hub, SET_NAME),
            },
        )
        for hub in resolve.HUBS:
            if hub is PRIVATE_NODES_HUB:
                continue
            with self.subTest(hub=hub.name):
                url = by_id[hub.repository_id]["url"]
                if hub in PUBLIC_HUBS:
                    self.assertEqual(
                        url, f"https://github.com/Peppy-bot/{hub.name}.git"
                    )
                else:
                    self.assertEqual(url, f"file://{STAGING_DIR}/{hub.name}.git")

    def test_a_private_hub_is_staged_unless_it_is_the_checkout(self):
        commit = "1" * 40
        for hub in resolve.HUBS:
            for origin in HubOrigin:
                with self.subTest(hub=hub.name, origin=origin):
                    resolved = resolve.ResolvedHub(hub, origin, "ref", commit)
                    self.assertEqual(
                        resolve.is_staged(resolved),
                        hub in PRIVATE_HUBS and origin is not HubOrigin.CHECKOUT,
                    )

    def test_the_set_output_follows_the_schema(self):
        hub_set = choose_by_branch(PRIVATE_NODES_HUB, set_branch_in={"contracts-hub"})
        output = json.loads(
            resolve.compact_json(resolve.set_output(hub_set, installed_peppy()))
        )
        self.assertEqual(output["name"], SET_NAME)
        self.assertEqual(
            output["peppy"],
            {
                "build": "latest-release",
                "version": "peppy v0.31.3",
                "source": "https://peppy.bot/latest/peppy-x86_64-unknown-linux-gnu.tgz",
                "ref": None,
                "commit": None,
                "honez": None,
            },
        )
        self.assertEqual(list(output["hubs"]), [hub.name for hub in resolve.HUBS])
        self.assertEqual(
            output["hubs"]["private-nodes-hub"],
            {"ref": "checkout", "commit": CHECKOUT_COMMIT},
        )
        self.assertEqual(
            output["hubs"]["contracts-hub"],
            {
                "ref": SET_NAME,
                "commit": commit_of(resolve.HUBS_BY_NAME["contracts-hub"], SET_NAME),
            },
        )

    def test_the_set_output_names_the_branch_and_commit_of_a_dev_build(self):
        hub_set = choose_by_branch()
        output = resolve.set_output(hub_set, installed_dev_build())
        self.assertEqual(output["peppy"]["build"], "dev-build")
        self.assertEqual(output["peppy"]["ref"], SET_NAME)
        self.assertEqual(output["peppy"]["commit"], PEPPY_BRANCH_COMMIT)
        self.assertIsNone(output["peppy"]["honez"])

    def test_the_set_output_names_the_honez_of_a_dev_build(self):
        # The merge-set bot reads it to tell whether the job ran the build of
        # the head of honez's branch of the set.
        output = resolve.set_output(
            choose_by_branch(), installed_dev_build(HONEZ_OF_THE_SET.source)
        )
        self.assertEqual(
            output["peppy"]["honez"], {"ref": SET_NAME, "commit": HONEZ_BRANCH_COMMIT}
        )

    def test_the_summary_names_the_honez_of_a_dev_build(self):
        summary = resolve.summary_markdown(
            choose_by_branch(),
            installed_dev_build(HONEZ_OF_THE_SET.source),
            "the head branch of this pull request",
            (),
        )
        self.assertIn(
            f"the dev build of peppy branch `{SET_NAME}` at `{PEPPY_BRANCH_COMMIT}`, "
            f"built with honez at `{SET_NAME}` `{HONEZ_BRANCH_COMMIT}`",
            summary,
        )

    def test_the_set_record_holds_the_set_output_on_one_line(self):
        resolved_set = resolve.compact_json(
            resolve.set_output(choose_by_branch(), installed_dev_build())
        )
        with tempfile.TemporaryDirectory() as directory:
            record = resolve.write_set_record(Path(directory), resolved_set)
            self.assertEqual(record.name, resolve.SET_RECORD_FILE)
            self.assertEqual(record.read_text(), resolved_set + "\n")

    def test_the_set_record_is_named_after_the_check_run_of_its_job(self):
        self.assertEqual(
            resolve.set_record_artifact_name(51725241954), "hub-ci-set-51725241954"
        )

    def test_the_set_output_of_a_public_hub_names_no_private_hub(self):
        # The merge-set bot reads the record of a job for the hubs it names:
        # a push to a private hub makes no run of a public hub out of date.
        private_names = {hub.name for hub in PRIVATE_HUBS}
        hub_set = choose_by_branch(set_branch_in=private_names)
        output = resolve.set_output(hub_set, installed_dev_build())
        self.assertEqual(list(output["hubs"]), [hub.name for hub in PUBLIC_HUBS])
        self.assertNotIn("private", resolve.compact_json(output["hubs"]))

    def test_the_set_output_is_one_line(self):
        hub_set = choose_by_branch(set_name=None)
        text = resolve.compact_json(resolve.set_output(hub_set, installed_peppy()))
        self.assertNotIn("\n", text)
        self.assertIsNone(json.loads(text)["name"])

    def test_the_summary_names_the_peppy_build_and_every_hub(self):
        hub_set = choose_by_branch(set_branch_in={"contracts-hub"})
        summary = resolve.summary_markdown(
            hub_set,
            installed_peppy(),
            "the head branch of this pull request",
            resolve.peppy_build_notes(PeppyBuildKind.LATEST_RELEASE, True),
        )
        self.assertIn(
            f"Set `{SET_NAME}`: the head branch of this pull request.", summary
        )
        self.assertIn("`peppy v0.31.3`, the latest release", summary)
        rows = [line for line in summary.splitlines() if line.startswith("| ")]
        # The header, its rule, and one row per hub.
        self.assertEqual(len(rows), 2 + len(hub_set.hubs))
        self.assertIn(
            f"| contracts-hub | 1002 | its branch of the set | `{SET_NAME}` "
            f"| `{commit_of(resolve.HUBS_BY_NAME['contracts-hub'], SET_NAME)}` |",
            rows,
        )
        self.assertIn(
            f"| nodes-hub | 1000 | this checkout, the hub under test | `checkout` "
            f"| `{CHECKOUT_COMMIT}` |",
            rows,
        )
        self.assertIn("- A pull request from a fork", summary)
        self.assertIn("- The job of a public hub reads the public hubs alone", summary)

    def test_the_summary_without_a_set_name_says_why(self):
        summary = resolve.summary_markdown(
            choose_by_branch(set_name=None),
            installed_peppy(),
            "this run is a `push`",
            (),
        )
        self.assertIn("No set name: this run is a `push`.", summary)

    def test_an_error_stays_one_workflow_command(self):
        self.assertEqual(
            resolve.escape_workflow_command("100% of\nbranch"), "100%25 of%0Abranch"
        )


BASIC_CREDENTIALS = (
    "Basic " + base64.b64encode(f"x-access-token:{TOKEN.value}".encode()).decode()
)

# The environment of a git that reads neither the configuration of the host
# nor that of its user, so a case runs the same on every machine.
ISOLATED_GIT = {"GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull}


class HubReads(unittest.TestCase):
    """What git is run with to read a hub at GitHub. `git` is a stand-in."""

    PATTERNS: ClassVar[list[str]] = ["refs/heads/main"]

    def ls_remote_hub(self, hub, token, returncode=0, stderr=""):
        """What the read of `hub` prints, and the git command it ran with its
        environment, in a process environment that holds PATH alone."""
        completed = subprocess.CompletedProcess(
            [], returncode, stdout="the refs\n", stderr=stderr
        )
        with (
            patch.dict(os.environ, {"PATH": "/usr/bin"}, clear=True),
            patch.object(resolve.subprocess, "run", return_value=completed) as run,
        ):
            output = resolve.ls_remote_hub(hub, self.PATTERNS, token)
        return output, run.call_args.args[0], run.call_args.kwargs["env"]

    def test_a_public_hub_is_read_with_no_credential_even_by_a_job_with_a_token(
        self,
    ):
        for token in (None, TOKEN):
            with self.subTest(token=token):
                output, command, environment = self.ls_remote_hub(NODES_HUB, token)
                self.assertEqual(output, "the refs\n")
                self.assertEqual(
                    command,
                    [
                        "git",
                        "ls-remote",
                        "https://github.com/Peppy-bot/nodes-hub.git",
                        "refs/heads/main",
                    ],
                )
                self.assertEqual(
                    environment, {"PATH": "/usr/bin", "GIT_TERMINAL_PROMPT": "0"}
                )

    def test_a_private_hub_is_read_with_the_token_in_a_header_of_its_url_alone(self):
        for hub in PRIVATE_HUBS:
            with self.subTest(hub=hub.name):
                _, command, environment = self.ls_remote_hub(hub, TOKEN)
                url = f"https://github.com/Peppy-bot/{hub.name}.git"
                self.assertEqual(command, ["git", "ls-remote", url, "refs/heads/main"])
                header = f"http.{url}.extraheader"
                self.assertEqual(
                    environment,
                    {
                        "PATH": "/usr/bin",
                        "GIT_TERMINAL_PROMPT": "0",
                        **ISOLATED_GIT,
                        "GIT_CONFIG_COUNT": "2",
                        # The empty value drops every header a repository
                        # gives a prefix of the URL.
                        "GIT_CONFIG_KEY_0": header,
                        "GIT_CONFIG_VALUE_0": "",
                        "GIT_CONFIG_KEY_1": header,
                        "GIT_CONFIG_VALUE_1": f"Authorization: {BASIC_CREDENTIALS}",
                    },
                )

    def test_a_private_hub_without_a_token_is_not_read(self):
        with (
            patch.object(resolve.subprocess, "run", side_effect=AssertionError("ran")),
            self.assertRaises(ResolveError) as refused,
        ):
            resolve.ls_remote_hub(PRIVATE_NODES_HUB, self.PATTERNS, None)
        self.assertTrue(
            str(refused.exception).startswith(
                "A read of private-nodes-hub needs a token that reads the private hubs"
            )
        )

    def test_a_failed_read_of_a_private_hub_says_what_the_token_must_reach(self):
        hub = resolve.HUBS_BY_NAME["private-mcp-hub"]
        with self.assertRaises(ResolveError) as refused:
            self.ls_remote_hub(
                hub, TOKEN, returncode=128, stderr="fatal: repository not found\n"
            )
        self.assertEqual(
            str(refused.exception),
            "git ls-remote https://github.com/Peppy-bot/private-mcp-hub.git "
            "refs/heads/main failed: fatal: repository not found. The token of "
            "the private hubs must read private-mcp-hub: the GitHub App that "
            "makes it must be installed on that repository.",
        )

    def test_a_failed_read_of_a_public_hub_says_what_git_says(self):
        with self.assertRaises(ResolveError) as refused:
            self.ls_remote_hub(
                NODES_HUB, TOKEN, returncode=128, stderr="fatal: unable to access\n"
            )
        self.assertEqual(
            str(refused.exception),
            "git ls-remote https://github.com/Peppy-bot/nodes-hub.git "
            "refs/heads/main failed: fatal: unable to access",
        )

    def test_the_heads_of_a_hub_are_the_branches_it_has(self):
        output = ls_remote_output({"main": "1" * 40})
        with patch.object(resolve, "ls_remote_hub", return_value=output) as read:
            found = resolve.hub_heads(PRIVATE_NODES_HUB, ["main", SET_NAME], TOKEN)
        self.assertEqual(found, {"main": "1" * 40})
        read.assert_called_once_with(
            PRIVATE_NODES_HUB, ["refs/heads/main", f"refs/heads/{SET_NAME}"], TOKEN
        )


class JobReads(unittest.TestCase):
    """The hubs the job of a hub reads, and the token of each read."""

    PATTERNS = ("refs/heads/main", f"refs/heads/{SET_NAME}")

    def resolve_hub_set(self, inputs):
        """The set of the job of `inputs`, and its reads: (hub, patterns,
        token). Every hub has a branch of the set."""
        reads = []

        def ls_remote_hub(hub, patterns, token):
            reads.append((hub, tuple(patterns), token))
            return ls_remote_output(heads(hub, "main", SET_NAME))

        with patch.object(resolve, "ls_remote_hub", side_effect=ls_remote_hub):
            return resolve.resolve_hub_set(inputs, CHECKOUT_COMMIT), reads

    def test_the_job_of_a_public_hub_reads_the_other_public_hubs_with_no_token(self):
        hub_set, reads = self.resolve_hub_set(action_inputs())
        self.assertEqual(
            reads,
            [(hub, self.PATTERNS, None) for hub in PUBLIC_HUBS if hub is not NODES_HUB],
        )
        self.assertEqual([resolved.hub for resolved in hub_set.hubs], PUBLIC_HUBS)

    def test_the_job_of_a_public_hub_that_was_given_a_token_reads_no_hub(self):
        for under_test in PUBLIC_HUBS:
            with (
                self.subTest(under_test=under_test.name),
                patch.object(resolve, "run_git", side_effect=AssertionError("read")),
                self.assertRaises(ResolveError) as refused,
            ):
                resolve.resolve_hub_set(
                    action_inputs(under_test=under_test, token=TOKEN), CHECKOUT_COMMIT
                )
            self.assertEqual(
                str(refused.exception),
                f"The job of {under_test.name}, a public hub, was given a token "
                "that reads the private hubs. A public hub reads no private hub "
                "and holds no credential of them: remove the "
                "`private-hubs-client-id` and `private-hubs-private-key` inputs "
                f"of hub-ci-peppy from the workflows of {under_test.name}.",
            )
            self.assertNotIn(TOKEN.value, str(refused.exception))

    def test_the_job_of_a_private_hub_reads_every_other_hub_with_its_token(self):
        for under_test in PRIVATE_HUBS:
            with self.subTest(under_test=under_test.name):
                hub_set, reads = self.resolve_hub_set(
                    action_inputs(under_test=under_test, token=TOKEN)
                )
                self.assertEqual(
                    reads,
                    [
                        (hub, self.PATTERNS, TOKEN)
                        for hub in resolve.HUBS
                        if hub is not under_test
                    ],
                )
                for resolved in hub_set.hubs:
                    if resolved.hub is not under_test:
                        self.assertEqual(resolved.origin, HubOrigin.SET_BRANCH)

    def test_the_job_of_a_private_hub_without_a_token_reads_no_hub(self):
        with (
            patch.object(resolve, "run_git", side_effect=AssertionError("read")),
            self.assertRaises(ResolveError) as refused,
        ):
            resolve.resolve_hub_set(
                action_inputs(under_test=PRIVATE_NODES_HUB), CHECKOUT_COMMIT
            )
        self.assertTrue(
            str(refused.exception).startswith(
                "The job of private-nodes-hub needs a token that reads the private hubs"
            )
        )


class LocalHub:
    """A repository on disk that git reads as it reads a hub at GitHub. Its
    `main` holds three commits, each with the hub index of its name."""

    INDEX = "peppy_repository.json5"

    def __init__(self, directory):
        self.path = Path(directory) / "github" / "hub.git"
        self.environment = {
            **os.environ,
            **ISOLATED_GIT,
            "GIT_AUTHOR_NAME": "Test",
            "GIT_AUTHOR_EMAIL": "test@example.com",
            "GIT_COMMITTER_NAME": "Test",
            "GIT_COMMITTER_EMAIL": "test@example.com",
        }
        self.path.mkdir(parents=True)
        self.git(self.path, "init", "--quiet", "--initial-branch=main")
        # GitHub serves a fetch by commit.
        self.git(self.path, "config", "uploadpack.allowAnySHA1InWant", "true")
        self.first = self.commit("first")
        self.tagged = self.commit("tagged")
        self.head = self.commit("head")

    @property
    def url(self):
        return self.path.as_uri()

    def run(self, where, *arguments):
        return subprocess.run(
            ["git", "-C", str(where), *arguments],
            capture_output=True,
            text=True,
            env=self.environment,
            check=False,
        )

    def git(self, where, *arguments):
        """What `git <arguments>` prints in the repository `where`."""
        result = self.run(where, *arguments)
        if result.returncode != 0:
            raise AssertionError(f"git {' '.join(arguments)}: {result.stderr}")
        return result.stdout.strip()

    def commit(self, name):
        (self.path / self.INDEX).write_text(f"{name}\n")
        self.git(self.path, "add", self.INDEX)
        self.git(self.path, "commit", "--quiet", "--message", name)
        return self.git(self.path, "rev-parse", "HEAD")

    def holds(self, where, commit):
        """Whether the repository `where` holds the object `commit`."""
        return self.run(where, "cat-file", "-e", commit).returncode == 0


class StagedHubs(unittest.TestCase):
    """The staging and the checkout of a hub at its commit, by the git of
    the runner. Every hub is read at a repository of a temporary directory in
    place of GitHub."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)
        self.remote = LocalHub(self.directory)
        clone_url = patch.object(
            resolve.Hub,
            "clone_url",
            new_callable=PropertyMock,
            return_value=self.remote.url,
        )
        clone_url.start()
        self.addCleanup(clone_url.stop)

    def at(self, hub, commit):
        return resolve.ResolvedHub(hub, HubOrigin.RELEASE_SET, "main", commit)

    def set_of(self, under_test):
        """The set of the job of `under_test`, every sibling at the head of
        the remote."""
        return resolve.choose_hubs_by_branch(
            under_test,
            CHECKOUT_COMMIT,
            None,
            {hub: {"main": self.remote.head} for hub in resolve.HUBS},
        )

    def test_a_staged_hub_holds_its_commit_alone_under_the_staged_ref(self):
        staged = self.directory / "staged.git"
        resolve.stage_hub(self.at(PRIVATE_NODES_HUB, self.remote.tagged), staged, TOKEN)
        git = self.remote.git
        self.assertEqual(git(staged, "rev-parse", "--is-bare-repository"), "true")
        self.assertEqual(
            git(staged, "rev-parse", resolve.STAGED_REF), self.remote.tagged
        )
        self.assertEqual(
            git(staged, "for-each-ref", "--format=%(refname)"), resolve.STAGED_REF
        )
        self.assertEqual(
            git(staged, "show", f"{resolve.STAGED_REF}:{LocalHub.INDEX}"), "tagged"
        )
        # Neither the history of the commit nor what `main` holds after it.
        self.assertFalse(self.remote.holds(staged, self.remote.first))
        self.assertFalse(self.remote.holds(staged, self.remote.head))

    def test_a_staged_repository_holds_neither_the_token_nor_a_remote(self):
        staged = self.directory / "staged.git"
        resolve.stage_hub(self.at(PRIVATE_NODES_HUB, self.remote.head), staged, TOKEN)
        configuration = self.remote.git(staged, "config", "--local", "--list")
        self.assertNotIn("extraheader", configuration)
        self.assertNotIn("remote.", configuration)
        secrets = (TOKEN.value.encode(), BASIC_CREDENTIALS.encode())
        for file in staged.rglob("*"):
            if file.is_file():
                content = file.read_bytes()
                for secret in secrets:
                    self.assertNotIn(secret, content, file)

    def test_staging_again_replaces_what_the_destination_holds(self):
        staged = self.directory / "staged.git"
        resolve.stage_hub(self.at(PRIVATE_NODES_HUB, self.remote.head), staged, TOKEN)
        resolve.stage_hub(self.at(PRIVATE_NODES_HUB, self.remote.tagged), staged, TOKEN)
        self.assertEqual(
            self.remote.git(staged, "rev-parse", resolve.STAGED_REF), self.remote.tagged
        )
        self.assertFalse(self.remote.holds(staged, self.remote.head))

    def test_a_commit_the_hub_lacks_is_refused(self):
        missing = "0123456789" * 4
        with self.assertRaises(ResolveError) as refused:
            resolve.stage_hub(
                self.at(PRIVATE_NODES_HUB, missing),
                self.directory / "staged.git",
                TOKEN,
            )
        self.assertIn(f"{missing} failed", str(refused.exception))

    def test_a_private_hub_is_staged_only_with_the_token(self):
        staged = self.directory / "staged.git"
        with self.assertRaises(ResolveError) as refused:
            resolve.stage_hub(
                self.at(PRIVATE_NODES_HUB, self.remote.head), staged, None
            )
        self.assertIn(
            "needs a token that reads the private hubs", str(refused.exception)
        )
        # Nothing was fetched: the repository holds no staged ref.
        verified = self.remote.run(
            staged, "rev-parse", "--verify", "--quiet", resolve.STAGED_REF
        )
        self.assertNotEqual(verified.returncode, 0)

    def test_a_checkout_holds_the_files_of_its_commit(self):
        for hub, token in ((NODES_HUB, None), (PRIVATE_NODES_HUB, TOKEN)):
            with self.subTest(hub=hub.name):
                checkout = self.directory / "checkouts" / hub.name
                resolve.check_out_commit(
                    self.at(hub, self.remote.tagged), checkout, token
                )
                self.assertEqual((checkout / LocalHub.INDEX).read_text(), "tagged\n")
                self.assertEqual(
                    self.remote.git(checkout, "rev-parse", "HEAD"), self.remote.tagged
                )

    def test_the_private_hubs_a_daemon_reads_are_staged_and_no_other(self):
        staging_dir = self.directory / "private-hubs"
        resolve.stage_private_hubs(self.set_of(PRIVATE_NODES_HUB), staging_dir, TOKEN)
        self.assertEqual(
            sorted(staged.name for staged in staging_dir.iterdir()),
            sorted(
                f"{hub.name}.git"
                for hub in PRIVATE_HUBS
                if hub is not PRIVATE_NODES_HUB
            ),
        )

    def test_the_job_of_a_public_hub_stages_nothing(self):
        staging_dir = self.directory / "private-hubs"
        resolve.stage_private_hubs(self.set_of(NODES_HUB), staging_dir, None)
        self.assertFalse(staging_dir.exists())

    def test_the_home_of_the_job_of_a_private_hub_names_its_staged_siblings(self):
        runner_temp = self.directory / "temp"
        environment_file = self.directory / "github-env"
        environment_file.touch()
        inputs = action_inputs(
            under_test=PRIVATE_NODES_HUB, token=TOKEN, runner_temp=runner_temp
        )
        with patch.dict(os.environ, {"GITHUB_ENV": str(environment_file)}):
            resolve.write_peppy_home(self.set_of(PRIVATE_NODES_HUB), inputs)
        peppy_home = runner_temp / "peppy-home"
        self.assertEqual(environment_file.read_text(), f"PEPPY_HOME={peppy_home}\n")
        repositories = (peppy_home / "conf" / "repositories.json5").read_text()
        self.assertNotIn(TOKEN.value, repositories)
        by_id = {entry["id"]: entry for entry in json.loads(repositories)}
        self.assertEqual(
            by_id[PRIVATE_NODES_HUB.repository_id]["path"], inputs.hub_path
        )
        for hub in PRIVATE_HUBS:
            if hub is PRIVATE_NODES_HUB:
                continue
            with self.subTest(hub=hub.name):
                entry = by_id[hub.repository_id]
                staged = runner_temp / "private-hubs" / f"{hub.name}.git"
                self.assertEqual(entry["url"], staged.as_uri())
                # The daemon finds the commit its entry pins under a ref.
                self.assertEqual(
                    self.remote.git(staged, "rev-parse", resolve.STAGED_REF),
                    entry["ref"],
                )


class RecordingServer:
    """An HTTP server of the loopback interface that answers 404 to every
    request, as GitHub answers a read that it does not authorize, and records
    the path of each request and the Authorization headers it carries."""

    def __init__(self):
        requests = self.requests = []

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                requests.append(
                    (
                        self.path.partition("?")[0],
                        self.headers.get_all("Authorization", []),
                    )
                )
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()

            def log_message(self, format, *arguments):
                pass

        self.server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        # The poll interval bounds how long `close` waits for the loop to end.
        self.thread = threading.Thread(
            target=self.server.serve_forever, kwargs={"poll_interval": 0.01}
        )
        self.thread.start()

    @property
    def url(self):
        return f"http://127.0.0.1:{self.server.server_port}"

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()

    def headers_sent_to(self, repository_path):
        """The Authorization headers of each request for the repository at
        `repository_path`."""
        return [
            headers
            for path, headers in self.requests
            if path.startswith(f"{repository_path}/")
        ]


class TokenOnTheWire(unittest.TestCase):
    """What the git of the runner sends with the environment of a read of a
    private hub, to a server of the loopback interface in place of GitHub."""

    HUB_PATH = "/Peppy-bot/private-nodes-hub.git"

    def setUp(self):
        self.server = RecordingServer()
        self.addCleanup(self.server.close)
        # No proxy of the host stands between git and the server.
        direct = patch.dict(
            os.environ, {"NO_PROXY": "127.0.0.1", "no_proxy": "127.0.0.1"}
        )
        direct.start()
        self.addCleanup(direct.stop)
        self.hub_url = self.server.url + self.HUB_PATH
        self.environment = resolve.authorized_git_environment(self.hub_url, TOKEN)

    def refused_read(self, url, environment, *options):
        """The refusal of `git <options> ls-remote <url>`: the server holds
        no repository."""
        with self.assertRaises(ResolveError) as refused:
            resolve.run_git([*options, "ls-remote", url], environment)
        return str(refused.exception)

    def test_git_sends_the_token_to_the_hub(self):
        self.refused_read(self.hub_url, self.environment)
        sent = self.server.headers_sent_to(self.HUB_PATH)
        self.assertTrue(sent)
        for headers in sent:
            self.assertEqual(headers, [BASIC_CREDENTIALS])

    def test_git_sends_the_token_to_no_other_repository_of_the_host(self):
        for other in ("/Peppy-bot/private-nodes-hub-fork.git", "/someone/hub.git"):
            with self.subTest(other=other):
                self.refused_read(self.server.url + other, self.environment)
                sent = self.server.headers_sent_to(other)
                self.assertTrue(sent)
                for headers in sent:
                    self.assertEqual(headers, [])

    def test_the_header_of_the_checkout_git_runs_in_is_dropped(self):
        # A checkout that keeps the credentials of its job holds a header for
        # every URL of the host, and GitHub refuses a request with two.
        with tempfile.TemporaryDirectory() as directory:
            checkout = LocalHub(directory)
            checkout.git(
                checkout.path,
                "config",
                "--local",
                f"http.{self.server.url}/.extraheader",
                "AUTHORIZATION: basic the-credentials-of-the-job",
            )
            options = ("-C", str(checkout.path))
            self.refused_read(
                self.hub_url, {**resolve.git_environment(), **ISOLATED_GIT}, *options
            )
            self.assertEqual(
                self.server.headers_sent_to(self.HUB_PATH)[-1],
                ["basic the-credentials-of-the-job"],
            )
            self.server.requests.clear()
            self.refused_read(self.hub_url, self.environment, *options)
        sent = self.server.headers_sent_to(self.HUB_PATH)
        self.assertTrue(sent)
        for headers in sent:
            self.assertEqual(headers, [BASIC_CREDENTIALS])

    def test_a_refused_read_shows_no_token(self):
        refusal = self.refused_read(self.hub_url, self.environment)
        self.assertIn(f"git ls-remote {self.hub_url} failed", refusal)
        self.assertNotIn(TOKEN.value, refusal)
        self.assertNotIn(BASIC_CREDENTIALS, refusal)


class FakeUrlopen:
    """A stand-in for urlopen that gives the answers to the GET requests in
    turn, each (status, etag, body), and records the ETag each request
    sends."""

    def __init__(self, *answers):
        self.answers = list(answers)
        self.sent_etags = []

    def __call__(self, request, timeout):
        self.sent_etags.append(request.get_header("If-none-match"))
        status, etag, body = self.answers.pop(0)
        headers = http.client.HTTPMessage()
        if etag is not None:
            headers["ETag"] = etag
        if status == 304:
            raise urllib.error.HTTPError(
                request.full_url, 304, "Not Modified", headers, io.BytesIO()
            )
        return urllib.response.addinfourl(
            io.BytesIO(json.dumps(body).encode()), headers, request.full_url, status
        )


class ConditionalRequests(unittest.TestCase):
    def get_each(self, urlopen, *paths):
        github = resolve.GitHubReader("token")
        with patch.object(resolve.urllib.request, "urlopen", side_effect=urlopen):
            return [github.get_json(path, {"per_page": 100}) for path in paths]

    def test_a_get_sends_the_etag_of_the_last_answer_and_keeps_it_on_304(self):
        urlopen = FakeUrlopen(
            (200, '"one"', {"answer": 1}),
            (304, '"one"', None),
            (200, '"two"', {"answer": 2}),
            (304, '"two"', None),
        )
        answers = self.get_each(urlopen, "/x", "/x", "/x", "/x")
        self.assertEqual([answer["answer"] for answer in answers], [1, 1, 2, 2])
        self.assertEqual(urlopen.sent_etags, [None, '"one"', '"one"', '"two"'])

    def test_each_url_has_its_own_etag(self):
        urlopen = FakeUrlopen(
            (200, '"x"', {"answer": "x"}),
            (200, '"y"', {"answer": "y"}),
            (304, '"x"', None),
        )
        answers = self.get_each(urlopen, "/x", "/y", "/x")
        self.assertEqual([answer["answer"] for answer in answers], ["x", "y", "x"])
        self.assertEqual(urlopen.sent_etags, [None, None, '"x"'])

    def test_an_answer_without_an_etag_is_asked_again_in_full(self):
        urlopen = FakeUrlopen((200, None, {"answer": 1}), (200, None, {"answer": 2}))
        answers = self.get_each(urlopen, "/x", "/x")
        self.assertEqual([answer["answer"] for answer in answers], [1, 2])
        self.assertEqual(urlopen.sent_etags, [None, None])


class ArtifactDownloads(unittest.TestCase):
    """The zip of a honez record, which every look of a wait reads."""

    def setUp(self):
        (self.record,) = honez_record_artifacts((60, False))
        self.bundle = honez_record_bundle(HONEZ_OF_THE_SET)

    def test_an_artifact_is_downloaded_once_with_the_token(self):
        requests = []

        def urlopen(request, timeout):
            requests.append(request)
            return urllib.response.addinfourl(
                io.BytesIO(self.bundle), http.client.HTTPMessage(), request.full_url
            )

        github = resolve.GitHubReader("token")
        with patch.object(resolve.urllib.request, "urlopen", side_effect=urlopen):
            first = github.artifact(self.record)
            second = github.artifact(self.record)
        self.assertEqual(first, self.bundle)
        self.assertEqual(second, self.bundle)
        (request,) = requests
        self.assertEqual(request.full_url, self.record.download_url)
        # The storage that the download redirects to refuses a second
        # credential, so the token is not carried across the redirect.
        self.assertEqual(request.unredirected_hdrs, {"Authorization": "Bearer token"})

    def test_a_download_that_fails_for_a_cause_that_can_pass_is_transient(self):
        github = resolve.GitHubReader("token")
        with (
            patch.object(
                resolve.urllib.request, "urlopen", side_effect=TimeoutError("timed out")
            ),
            self.assertRaises(resolve.TransientError) as refused,
        ):
            github.artifact(self.record)
        self.assertEqual(
            str(refused.exception),
            f"downloading {self.record.download_url} failed: timed out",
        )


class Io(unittest.TestCase):
    def test_a_failed_request_names_what_failed_and_the_http_status(self):
        error = urllib.error.HTTPError(
            "https://api.github.com/repos/x", 404, "Not Found", {}, None
        )
        self.addCleanup(error.close)
        with (
            patch.object(resolve.urllib.request, "urlopen", side_effect=error),
            self.assertRaises(ResolveError) as refused,
        ):
            resolve.GitHubReader("token").get_json("/repos/x", {})
        self.assertEqual(
            str(refused.exception),
            "GET https://api.github.com/repos/x failed: HTTP 404 Not Found",
        )
        # A refused token or a missing run does not pass later.
        self.assertNotIsInstance(refused.exception, resolve.TransientError)

    def test_a_server_error_or_a_network_failure_is_transient(self):
        url = "https://api.github.com/repos/x"
        bad_gateway = urllib.error.HTTPError(url, 502, "Bad Gateway", {}, None)
        self.addCleanup(bad_gateway.close)
        for error, reason in (
            (bad_gateway, "HTTP 502 Bad Gateway"),
            (urllib.error.URLError("no route to host"), "no route to host"),
            (ConnectionResetError("reset by peer"), "reset by peer"),
        ):
            with (
                self.subTest(reason=reason),
                patch.object(resolve.urllib.request, "urlopen", side_effect=error),
                self.assertRaises(resolve.TransientError) as refused,
            ):
                resolve.GitHubReader("token").get_json("/repos/x", {})
            self.assertEqual(str(refused.exception), f"GET {url} failed: {reason}")

    def test_a_response_cut_while_it_is_read_is_transient(self):
        class TimesOut(io.RawIOBase):
            def readinto(self, buffer):
                raise TimeoutError("The read operation timed out")

        response = urllib.response.addinfourl(
            TimesOut(), http.client.HTTPMessage(), "https://api.github.com/x", 200
        )
        with (
            patch.object(resolve.urllib.request, "urlopen", return_value=response),
            self.assertRaises(resolve.TransientError) as refused,
        ):
            resolve.GitHubReader("token").get_json("/x", {})
        self.assertEqual(
            str(refused.exception),
            "GET https://api.github.com/x failed: The read operation timed out",
        )

    def test_an_unreachable_host_names_what_failed_and_why(self):
        request = urllib.request.Request("https://peppy.bot/latest/x.tgz")
        error = urllib.error.URLError("no route to host")
        with (
            tempfile.TemporaryDirectory() as directory,
            patch.object(resolve.urllib.request, "urlopen", side_effect=error),
            self.assertRaises(ResolveError) as refused,
        ):
            resolve.download(request, Path(directory) / "x.tgz")
        self.assertEqual(
            str(refused.exception),
            "downloading https://peppy.bot/latest/x.tgz failed: no route to host",
        )
        self.assertIsInstance(refused.exception, resolve.TransientError)

    def test_a_git_that_fails_names_its_command_and_its_error(self):
        failed = subprocess.CompletedProcess(
            [], 128, stdout="", stderr="fatal: not a git repository\n"
        )
        with (
            patch.object(resolve.subprocess, "run", return_value=failed) as run,
            self.assertRaises(ResolveError) as refused,
        ):
            resolve.checkout_head("/work/hub")
        self.assertEqual(
            run.call_args.args[0], ["git", "-C", "/work/hub", "rev-parse", "HEAD"]
        )
        self.assertEqual(
            str(refused.exception),
            "git -C /work/hub rev-parse HEAD failed: fatal: not a git repository",
        )


# The `id:` and the `url:` of each entry of default_repositories.json5, each
# on a line of its own, as the file writes them. Anchored at the start of a
# line, so the `//` comments above the entries never match.
DEFAULT_ID = re.compile(r"^\s*id:\s*(\d+),", re.MULTILINE)
DEFAULT_URL = re.compile(r'^\s*url:\s*"([^"]+)",', re.MULTILINE)


def stripped_lines(path):
    """The lines of `path` without the whitespace around them."""
    return [text.strip() for text in path.read_text().splitlines()]


class RepositoryFacts(unittest.TestCase):
    def test_the_public_hubs_are_the_defaults_peppy_bundles(self):
        defaults = (
            REPOSITORY_ROOT
            / "crates/core-node-internal/assets/default_repositories.json5"
        ).read_text()
        ids = [int(match) for match in DEFAULT_ID.findall(defaults)]
        urls = DEFAULT_URL.findall(defaults)
        self.assertEqual(len(ids), len(urls), "an entry lacks its id or its url")
        self.assertEqual(
            dict(zip(ids, urls)),
            {hub.repository_id: hub.clone_url for hub in PUBLIC_HUBS},
        )

    def test_the_daemon_is_tested_on_a_repository_staged_as_the_action_stages_it(
        self,
    ):
        # The case of refresh.rs that reads a staged repository through a
        # `file://` URL stages it with the commands of stage_hub.
        refresh = (
            REPOSITORY_ROOT / "crates/core-node-internal/src/services/repo/refresh.rs"
        ).read_text()
        self.assertIn('git(&["init", "--quiet", "--bare", dst]);', refresh)
        self.assertIn('"-C", dst, "fetch", "--quiet", "--depth", "1",', refresh)
        self.assertIn(
            f'git(&["-C", dst, "update-ref", "{resolve.STAGED_REF}", commit]);',
            refresh,
        )

    def test_the_hub_release_tag_is_the_one_peppy_reads(self):
        git_ref = (
            REPOSITORY_ROOT / "peppy-shared/core-node-api/src/encoding/repo/git_ref.rs"
        ).read_text()
        self.assertIn(
            "pub const PEPPY_RELEASE_TAG_PREFIX: &str = "
            f'"{resolve.HUB_RELEASE_TAG_PREFIX}";',
            git_ref,
        )

    def test_each_private_hub_is_the_private_one_of_a_kind_of_public_hub(self):
        # Its id is the id of the public hub of its kind plus 1000, in the
        # reserved band, and its index is checked as that hub's is.
        public_by_id = {hub.repository_id: hub for hub in PUBLIC_HUBS}
        self.assertEqual(
            [hub.name for hub in PRIVATE_HUBS],
            [
                "private-nodes-hub",
                "private-launchers-hub",
                "private-contracts-hub",
                "private-mcp-hub",
                "private-pairings-hub",
            ],
        )
        for hub in PRIVATE_HUBS:
            with self.subTest(hub=hub.name):
                public = public_by_id[hub.repository_id - 1000]
                self.assertEqual(hub.name, f"private-{public.name}")
                self.assertEqual(hub.index_arguments, public.index_arguments)

    def test_every_hub_is_read_over_https(self):
        for hub in resolve.HUBS:
            with self.subTest(hub=hub.name):
                self.assertEqual(
                    hub.clone_url, f"https://github.com/Peppy-bot/{hub.name}.git"
                )

    def assert_has_line(self, path, line):
        self.assertTrue(line in stripped_lines(path), f"{path} has no line `{line}`")

    def assert_workflow_has_line(self, workflow, line):
        self.assert_has_line(REPOSITORY_ROOT / ".github/workflows" / workflow, line)

    def test_peppy_ci_uploads_the_dev_build_this_action_downloads(self):
        workflow = resolve.PEPPY_CI_WORKFLOW
        self.assert_workflow_has_line(workflow, f"name: {resolve.DEV_BUILD_ARTIFACT}")
        self.assert_workflow_has_line(
            workflow, f"path: dist/{Arch.X86_64.archive_name}"
        )

    def test_the_release_publish_token_covers_peppy_honez_and_every_hub_of_the_set(
        self,
    ):
        # publish tags honez and every hub of the recorded set, whose names
        # release-set writes to its `hubs` output and the hub-set job passes
        # on.
        self.assert_workflow_has_line(
            "parallel-release.yml", "hubs: ${{ steps.record.outputs.hubs }}"
        )
        honez = resolve.HONEZ_REPOSITORY.removeprefix(f"{resolve.ORGANISATION}/")
        self.assert_workflow_has_line(
            "parallel-release.yml",
            f"repositories: ${{{{ github.event.repository.name }}}},{honez},"
            "${{ needs.hub-set.outputs.hubs }}",
        )

    TOKEN_STEP = "- name: Make the token that reads the private hubs"

    def token_step(self, path):
        """The lines of the one step of `path` that makes the token of the
        private hubs, after its name, up to the blank line that ends it."""
        lines = stripped_lines(path)
        self.assertEqual(lines.count(self.TOKEN_STEP), 1, path)
        step = lines[lines.index(self.TOKEN_STEP) + 1 :]
        return step[: step.index("")]

    def test_the_token_of_the_private_hubs_reads_contents_and_nothing_else(self):
        # No `repositories`: the token reaches each repository the App is
        # installed on, the private hubs.
        for path, condition, client_id, private_key in (
            (
                ACTION_DIR / "action.yml",
                [
                    "if: inputs.private-hubs-client-id != '' "
                    "&& inputs.wait-only != 'true'"
                ],
                "${{ inputs.private-hubs-client-id }}",
                "${{ inputs.private-hubs-private-key }}",
            ),
            (
                REPOSITORY_ROOT / ".github/workflows/parallel-release.yml",
                [],
                "${{ secrets.PRIVATE_HUBS_READER_CLIENT_ID }}",
                "${{ secrets.PRIVATE_HUBS_READER_PRIVATE_KEY }}",
            ),
        ):
            with self.subTest(path=path.name):
                self.assertEqual(
                    self.token_step(path),
                    [
                        "id: private-hubs-token",
                        *condition,
                        "uses: actions/create-github-app-token@v3.3.0",
                        "with:",
                        f"client-id: {client_id}",
                        f"private-key: {private_key}",
                        "owner: ${{ github.repository_owner }}",
                        "permission-contents: read",
                    ],
                )

    def test_the_release_gives_the_token_to_the_steps_that_read_the_hubs(self):
        # hub-set records the set and checks every hub of it.
        workflow = (
            REPOSITORY_ROOT / ".github/workflows/parallel-release.yml"
        ).read_text()
        variable = resolve.PRIVATE_HUBS_TOKEN_VARIABLE
        self.assertEqual(
            workflow.count(
                f"{variable}: ${{{{ steps.private-hubs-token.outputs.token }}}}"
            ),
            2,
        )
        self.assertEqual(workflow.count(f"{variable}:"), 2)

    def test_the_action_gives_the_token_to_the_resolution_alone(self):
        action = (ACTION_DIR / "action.yml").read_text()
        self.assertEqual(action.count("steps.private-hubs-token.outputs.token"), 1)
        self.assert_has_line(
            ACTION_DIR / "action.yml",
            f"{resolve.PRIVATE_HUBS_TOKEN_VARIABLE}: "
            "${{ steps.private-hubs-token.outputs.token }}",
        )

    def test_the_action_forwards_every_output_the_script_writes(self):
        # A composite action forwards only the outputs it declares, and an
        # undeclared one reaches the workflow as the empty string.
        action = (ACTION_DIR / "action.yml").read_text()
        for output in ("set", "peppy-version"):
            with self.subTest(output=output):
                self.assertIn(
                    f"value: ${{{{ steps.resolve.outputs.{output} }}}}", action
                )

    def test_the_action_uploads_the_set_record_under_the_name_of_its_job(self):
        # The merge-set bot finds the record of a job by this name
        # (set_record_artifact_name), and a composite action reads the
        # check run id of the job it runs in from the `job` context.
        lines = stripped_lines(ACTION_DIR / "action.yml")
        self.assertIn(
            f"name: {resolve.SET_RECORD_ARTIFACT_PREFIX}${{{{ job.check_run_id }}}}",
            lines,
        )
        self.assertIn("path: ${{ steps.resolve.outputs.record }}", lines)
        self.assertIn("if-no-files-found: error", lines)

    def test_the_action_names_the_wait_of_the_script(self):
        action = (ACTION_DIR / "action.yml").read_text()
        for constant in ("DEV_BUILD_POLL_SECONDS", "DEV_BUILD_WAIT_SECONDS"):
            with self.subTest(constant=constant):
                self.assertTrue(hasattr(resolve, constant))
                self.assertIn(constant, action)

    def test_a_wait_only_job_uploads_no_set_record(self):
        # The wait writes no record, and the upload fails without one.
        lines = stripped_lines(ACTION_DIR / "action.yml")
        step = lines.index("- name: Record the set this job runs")
        self.assertEqual(lines[step + 1], "if: inputs.wait-only != 'true'")

    def test_the_action_gives_the_script_every_variable_it_reads(self):
        action = (ACTION_DIR / "action.yml").read_text()
        for variable in resolve.ACTION_VARIABLES:
            with self.subTest(variable=variable):
                self.assertRegex(action, rf"\n\s+{variable}: ")


if __name__ == "__main__":
    unittest.main()
