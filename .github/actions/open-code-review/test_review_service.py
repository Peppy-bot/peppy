"""Tests for the review service of OpenCodeReview as the review of a set talks
to it.

The keys and the context run on fixed input data. The calls run against
FakeSend, which gives recorded answers and records each request, and a wait
that records its seconds: no test touches the network, and none waits.
"""

import hashlib
import io
import json
import re
import unittest
import urllib.error
from unittest.mock import patch

import review_service
from review_service import (
    FindingState,
    KnownFinding,
    ReviewContext,
    ReviewedHead,
    ServiceApi,
    ServiceError,
    SetKind,
)

HEAD = "b" * 40
KEY = "set-feat-parser-0123456789ab"
# The form of the key of the set of a branch.
SET_KEY_FORM = re.compile(r"set-(?:[a-z0-9]+(?:-[a-z0-9]+)*-)?[0-9a-f]{12}")


def digest_of(branch):
    """The part of the SHA-256 of the branch that ends its key."""
    return hashlib.sha256(branch.encode()).hexdigest()[:12]


class Keys(unittest.TestCase):
    def test_the_key_of_a_set_is_a_slug_of_its_branch_and_a_part_of_its_hash(self):
        for branch, slug in (
            ("feat/gripper-force", "feat-gripper-force"),
            ("Feat//X_y..#?%", "feat-x-y"),
            ("fix/FRAMEWORK-330", "fix-framework-330"),
            ("release", "release"),
        ):
            with self.subTest(branch=branch):
                self.assertEqual(
                    review_service.set_key(branch), f"set-{slug}-{digest_of(branch)}"
                )

    def test_the_hash_is_the_start_of_the_sha256_of_the_branch(self):
        self.assertEqual(
            digest_of("feat/gripper-force"),
            hashlib.sha256(b"feat/gripper-force").hexdigest()[:12],
        )
        self.assertEqual(len(digest_of("feat/gripper-force")), 12)
        # A letter that is not ASCII counts in the hash by its UTF-8 bytes.
        self.assertEqual(
            review_service.set_key("feat/café"),
            f"set-feat-caf-{hashlib.sha256('feat/café'.encode()).hexdigest()[:12]}",
        )

    def test_the_key_is_the_one_that_the_review_service_computes(self):
        # The same branch and key as in test/keys.test.ts of the review
        # service (.github/review-service), which computes the key in
        # TypeScript: `printf 'feat/gripper-force' | sha256sum`.
        self.assertEqual(
            review_service.set_key("feat/gripper-force"),
            "set-feat-gripper-force-b6643ea71aab",
        )

    def test_a_branch_of_symbols_alone_has_a_key_with_no_slug(self):
        for branch in ("///", "..", "#?%", "日本語"):
            with self.subTest(branch=branch):
                self.assertEqual(
                    review_service.set_key(branch), f"set-{digest_of(branch)}"
                )

    def test_a_long_slug_is_cut_and_ends_with_no_hyphen(self):
        branch = f"feat/{'a' * 34}/the-rest-of-a-long-branch"
        # The first 40 characters of the slug end with a hyphen.
        self.assertEqual(
            review_service.set_key(branch),
            f"set-feat-{'a' * 34}-{digest_of(branch)}",
        )
        long_word = "x" * 80
        self.assertEqual(
            review_service.set_key(long_word),
            f"set-{'x' * 40}-{digest_of(long_word)}",
        )

    def test_two_branches_with_one_slug_have_two_keys(self):
        first = review_service.set_key("feat/parser")
        second = review_service.set_key("feat-parser")
        third = review_service.set_key("Feat/Parser")
        self.assertEqual(len({first, second, third}), 3)
        for key in (first, second, third):
            self.assertTrue(key.startswith("set-feat-parser-"))

    def test_the_key_is_one_segment_of_a_url_path(self):
        for branch in (
            "feat/gripper-force",
            "../../etc/passwd",
            "a#b?c%d",
            "feat/a b",
            "-lead-and-trail-",
            "UPPER/Case",
            "x" * 300,
            "日本語/feat",
            "pull-peppy-12",
        ):
            with self.subTest(branch=branch):
                self.assertRegex(review_service.set_key(branch), SET_KEY_FORM)
                self.assertIsNotNone(
                    SET_KEY_FORM.fullmatch(review_service.set_key(branch))
                )

    def test_the_key_of_a_pull_request_alone_names_it(self):
        self.assertEqual(
            review_service.pull_request_key("infraops", 12), "pull-infraops-12"
        )
        self.assertEqual(
            review_service.pull_request_key("peppy-superproject", 3),
            "pull-peppy-superproject-3",
        )

    def test_a_set_and_a_pull_request_share_no_key(self):
        """A branch can have the name of the key of a pull request: the two
        keys still differ by their prefix."""
        alone = review_service.pull_request_key("peppy", 12)
        for branch in ("peppy-12", "pull-peppy-12", "pull/peppy/12"):
            with self.subTest(branch=branch):
                self.assertNotEqual(review_service.set_key(branch), alone)
        self.assertTrue(alone.startswith(review_service.PULL_REQUEST_KEY_PREFIX))
        self.assertTrue(
            review_service.set_key("x").startswith(review_service.SET_KEY_PREFIX)
        )
        self.assertFalse(
            review_service.SET_KEY_PREFIX.startswith(
                review_service.PULL_REQUEST_KEY_PREFIX
            )
        )
        self.assertFalse(
            review_service.PULL_REQUEST_KEY_PREFIX.startswith(
                review_service.SET_KEY_PREFIX
            )
        )

    def test_the_page_of_a_set_is_under_its_key(self):
        self.assertEqual(
            review_service.set_url(KEY),
            "https://review.peppy.bot/sets/set-feat-parser-0123456789ab/",
        )

    def test_a_key_names_a_set_or_a_pull_request_alone(self):
        self.assertEqual([kind.value for kind in SetKind], ["set", "pull"])


def pull(**changes):
    """A pull request of the newest round, as the context gives it."""
    item = {
        "repository": "peppy",
        "number": 42,
        "head": HEAD,
        "base_branch": "dev",
        "status": "success",
        "reviewed": True,
    }
    item.update(changes)
    return item


def known(**changes):
    """A finding of an earlier round, as the context gives it."""
    item = {
        "id": "f_01HXABCDEF",
        "state": "open",
        "repository": "peppy",
        "number": 42,
        "path": "src/lib.rs",
        "start_line": 5,
        "end_line": 6,
        "severity": "high",
        "category": "bug",
        "title": "The length is not checked",
        "body": "The parser reads past the end.",
        "original_commit": HEAD,
        "mark_reason": None,
    }
    item.update(changes)
    return item


def context(**changes):
    document = {
        "key": KEY,
        "round": 3,
        "status": "completed",
        "pulls": [pull()],
        "findings": [known()],
    }
    document.update(changes)
    return document


class Contexts(unittest.TestCase):
    def test_the_context_gives_the_newest_round_and_its_findings(self):
        document = context(
            pulls=[
                pull(),
                pull(
                    repository="platform",
                    number=7,
                    base_branch="main",
                    status="failure",
                    reviewed=False,
                ),
            ],
            findings=[
                known(),
                known(
                    id="f_waived",
                    state="will_not_fix",
                    mark_reason="The caller checks the length.",
                ),
                known(id="f_left", state="out_of_set", start_line=0, end_line=0),
            ],
        )
        self.assertEqual(
            review_service.parse_context(document, KEY),
            ReviewContext(
                3,
                True,
                (
                    ReviewedHead("peppy", 42, HEAD, "dev", True, True),
                    ReviewedHead("platform", 7, HEAD, "main", False, False),
                ),
                (
                    KnownFinding(
                        "f_01HXABCDEF",
                        FindingState.OPEN,
                        "peppy",
                        42,
                        "src/lib.rs",
                        5,
                        6,
                        "high",
                        "bug",
                        "The length is not checked",
                        "The parser reads past the end.",
                        None,
                    ),
                    KnownFinding(
                        "f_waived",
                        FindingState.WILL_NOT_FIX,
                        "peppy",
                        42,
                        "src/lib.rs",
                        5,
                        6,
                        "high",
                        "bug",
                        "The length is not checked",
                        "The parser reads past the end.",
                        "The caller checks the length.",
                    ),
                    KnownFinding(
                        "f_left",
                        FindingState.OUT_OF_SET,
                        "peppy",
                        42,
                        "src/lib.rs",
                        0,
                        0,
                        "high",
                        "bug",
                        "The length is not checked",
                        "The parser reads past the end.",
                        None,
                    ),
                ),
            ),
        )

    def test_a_set_that_the_service_does_not_hold_has_an_empty_context(self):
        document = {"key": KEY, "round": 0, "status": None, "pulls": [], "findings": []}
        self.assertEqual(
            review_service.parse_context(document, KEY),
            ReviewContext(0, False, (), ()),
        )

    def test_only_a_round_that_completed_can_be_kept(self):
        for status, completed in (
            ("completed", True),
            ("failed", False),
            (None, False),
        ):
            with self.subTest(status=status):
                parsed = review_service.parse_context(context(status=status), KEY)
                self.assertIs(parsed.completed, completed)

    def test_a_context_in_another_form_fails(self):
        cases = {
            "not an object": ([], "it is not an object"),
            "of another set": (context(key="set-other-0123456789ab"), "another set"),
            "no key": (
                {key: value for key, value in context().items() if key != "key"},
                "another set",
            ),
            "a round that is no number": (context(round="3"), "`round`"),
            "a round below zero": (context(round=-1), "`round`"),
            "a round that is a boolean": (context(round=True), "`round`"),
            "an unknown status": (
                context(status="success"),
                "`success` is not a status of a report",
            ),
            "pulls that are no list": (context(pulls={}), "`pulls`"),
            "a pull that is no object": (context(pulls=["peppy#42"]), "`pulls`"),
            "findings that are no list": (context(findings=None), "`findings`"),
            "a head that is no commit": (
                context(pulls=[pull(head="abc123")]),
                "a head is not a commit",
            ),
            "a head in upper case": (
                context(pulls=[pull(head="B" * 40)]),
                "a head is not a commit",
            ),
            "a pull with no number": (context(pulls=[pull(number=0)]), "`number`"),
            "a pull with no repository": (
                context(pulls=[pull(repository="")]),
                "`repository`",
            ),
            "a pull with no base branch": (
                context(pulls=[pull(base_branch=None)]),
                "`base_branch`",
            ),
            "a pull with an unknown state": (
                context(pulls=[pull(status="pending")]),
                "`pending` is not a state of a status",
            ),
            "a pull with no reviewed flag": (
                context(pulls=[pull(reviewed="true")]),
                "`reviewed` is not a boolean",
            ),
            "a finding with an id of another form": (
                context(findings=[known(id="f 01/../x")]),
                "the id of a finding",
            ),
            "a finding with a long id": (
                context(findings=[known(id="f" * 65)]),
                "the id of a finding",
            ),
            "a finding with an unknown state": (
                context(findings=[known(state="addressed")]),
                "unknown state",
            ),
            "a finding with a line below zero": (
                context(findings=[known(start_line=-1)]),
                "`start_line`",
            ),
            "a finding with no title": (context(findings=[known(title="")]), "`title`"),
            "a finding with no body": (context(findings=[known(body=None)]), "`body`"),
            "a finding with no path": (context(findings=[known(path=7)]), "`path`"),
            "a finding with a reason that is no text": (
                context(findings=[known(mark_reason=7)]),
                "`mark_reason`",
            ),
        }
        for case, (document, message) in cases.items():
            with (
                self.subTest(case=case),
                self.assertRaisesRegex(ServiceError, re.escape(message)) as failed,
            ):
                review_service.parse_context(document, KEY)
            self.assertIn(
                "the context of the review service has no form", str(failed.exception)
            )
            self.assertIsNone(failed.exception.status)


class FakeSend:
    """The review service: each request gets the next answer of `answers`, a
    status and a body, or fails with it when it is an error. `requests` holds
    each request."""

    def __init__(self, *answers):
        self.answers = list(answers)
        self.requests = []

    def __call__(self, method, url, headers, body):
        self.requests.append((method, url, dict(headers), body))
        answer = self.answers.pop(0)
        if isinstance(answer, Exception):
            raise answer
        status, document = answer
        if isinstance(document, bytes):
            return status, document
        return status, json.dumps(document).encode()


def no_answer(sent=False):
    """The fault of send_request for a request that it could not send, or,
    when `sent`, for a request whose answer did not come."""
    return ServiceError("the review service gave no answer: timed out", sent=sent)


class Calls(unittest.TestCase):
    def api(self, *answers, token="service-token"):
        self.send = FakeSend(*answers)
        self.waits = []
        return ServiceApi(token, self.waits.append, self.send)

    def request(self, api, *arguments):
        with patch("sys.stdout", io.StringIO()) as log:
            try:
                return api.request(*arguments)
            finally:
                self.log = log.getvalue()

    def test_a_call_carries_the_token_as_a_bearer_and_no_body(self):
        api = self.api((200, {"round": 3}))
        self.assertEqual(self.request(api, "GET", "/api/sets/x/context"), {"round": 3})
        ((method, url, headers, body),) = self.send.requests
        self.assertEqual(method, "GET")
        self.assertEqual(url, "https://review.peppy.bot/api/sets/x/context")
        self.assertEqual(
            headers,
            {
                "Authorization": "Bearer service-token",
                "Accept": "application/json",
                "User-Agent": "peppy-open-code-review",
            },
        )
        self.assertIsNone(body)
        self.assertNotIn("service-token", url)
        self.assertEqual(self.waits, [])

    def test_a_report_goes_as_json(self):
        api = self.api((201, {"round": 4}))
        document = {"key": KEY, "branch": "feat/café", "pulls": []}
        self.assertEqual(api.post(review_service.ROUNDS_PATH, document), {"round": 4})
        ((method, url, headers, body),) = self.send.requests
        self.assertEqual(method, "POST")
        self.assertEqual(url, "https://review.peppy.bot/api/rounds")
        self.assertEqual(headers["Content-Type"], "application/json")
        self.assertEqual(json.loads(body), document)
        # A letter that is not ASCII goes as UTF-8.
        self.assertIn("café".encode(), body)
        self.assertNotIn(b"service-token", body)

    def test_a_lone_surrogate_of_a_text_goes_as_a_question_mark(self):
        api = self.api((201, {}))
        api.post(review_service.ROUNDS_PATH, {"title": "a \ud800 b"})
        ((_, _, _, body),) = self.send.requests
        self.assertEqual(json.loads(body), {"title": "a ? b"})

    def test_the_paths_of_the_reports_are_those_of_the_service(self):
        self.assertEqual(review_service.ROUNDS_PATH, "/api/rounds")
        self.assertEqual(review_service.FAILED_ROUNDS_PATH, "/api/rounds/failed")

    def test_the_context_of_a_set_is_read_at_its_key(self):
        api = self.api((200, context()))
        self.assertEqual(api.context(KEY).round, 3)
        self.assertEqual(
            self.send.requests[0][:2],
            ("GET", f"https://review.peppy.bot/api/sets/{KEY}/context"),
        )

    def test_a_fault_of_the_service_is_tried_again(self):
        api = self.api((502, b"Bad gateway"), no_answer(), (200, {"round": 3}))
        self.assertEqual(self.request(api, "GET", "/api/sets/x/context"), {"round": 3})
        self.assertEqual(len(self.send.requests), 3)
        self.assertEqual(self.waits, [10, 20])
        self.assertIn("attempt 2", self.log)
        self.assertIn("attempt 3", self.log)

    def test_a_service_that_stays_down_fails_after_the_last_attempt(self):
        for answers, status in (
            (((503, {"error": "down"}),) * 3, 503),
            ((no_answer(),) * 3, None),
        ):
            with self.subTest(status=status):
                api = self.api(*answers)
                with self.assertRaises(ServiceError) as failed:
                    self.request(api, "POST", review_service.ROUNDS_PATH, {})
                self.assertEqual(failed.exception.status, status)
                self.assertEqual(
                    len(self.send.requests), review_service.SERVICE_ATTEMPTS
                )
                # No wait follows the last attempt.
                self.assertEqual(self.waits, [10, 20])

    def test_a_refusal_fails_at_once_with_the_cause_of_the_service(self):
        api = self.api((400, {"error": "`kind` is not `set` or `pull`"}))
        with self.assertRaises(ServiceError) as failed:
            self.request(api, "POST", review_service.ROUNDS_PATH, {})
        self.assertEqual(
            str(failed.exception),
            "the review service refused `POST /api/rounds` (HTTP 400): "
            "`kind` is not `set` or `pull`",
        )
        self.assertEqual(failed.exception.status, 400)
        self.assertEqual(len(self.send.requests), 1)
        self.assertEqual(self.waits, [])

    def test_a_refusal_with_no_cause_says_so(self):
        for body in (b"", b"<html>", b"[]", b'{"error": ""}', b'{"error": 7}'):
            with self.subTest(body=body):
                api = self.api((401, body))
                with self.assertRaises(ServiceError) as failed:
                    self.request(api, "GET", "/api/sets/x/context")
                self.assertEqual(
                    str(failed.exception),
                    "the review service refused `GET /api/sets/x/context` "
                    "(HTTP 401): it gives no cause",
                )

    def test_a_report_that_reached_the_service_is_not_sent_again(self):
        """The service can have stored the report and be writing to GitHub:
        a second report would write a second summary comment."""
        api = self.api(no_answer(sent=True), (201, {}))
        with self.assertRaises(ServiceError) as failed:
            api.post(review_service.ROUNDS_PATH, {})
        self.assertTrue(failed.exception.sent)
        self.assertEqual(len(self.send.requests), 1)
        self.assertEqual(self.waits, [])

    def test_a_read_that_got_no_answer_in_time_is_made_again(self):
        api = self.api(no_answer(sent=True), (200, {"ok": True}))
        self.assertEqual(api.request("GET", "/api/sets/x/context"), {"ok": True})
        self.assertEqual(len(self.send.requests), 2)
        self.assertEqual(self.waits, [10])

    def test_each_refusal_of_the_service_fails_at_once(self):
        for status in (400, 401, 404, 409, 413, 415):
            with self.subTest(status=status):
                api = self.api((status, {"error": "x"}), (201, {}))
                with self.assertRaises(ServiceError) as failed:
                    api.post(review_service.ROUNDS_PATH, {})
                self.assertEqual(failed.exception.status, status)
                self.assertEqual(len(self.send.requests), 1)

    def test_an_answer_that_is_not_json_fails(self):
        api = self.api(*(((200, b"<html>ok</html>"),) * 3))
        with self.assertRaises(ServiceError) as failed:
            self.request(api, "GET", "/api/sets/x/context")
        self.assertEqual(
            str(failed.exception),
            "the answer of the review service to `GET /api/sets/x/context` is not JSON",
        )
        # An answer with no form is a fault of the service: the call is made
        # again.
        self.assertEqual(len(self.send.requests), review_service.SERVICE_ATTEMPTS)

    def test_the_answer_to_a_report_is_an_object(self):
        api = self.api((201, [1, 2]))
        with self.assertRaisesRegex(ServiceError, "is not an object"):
            api.post(review_service.ROUNDS_PATH, {})


class Requests(unittest.TestCase):
    """send_request against a urllib that answers from the process."""

    class Answer:
        def __init__(self, status, body):
            self.status = status
            self.body = body

        def read(self):
            return self.body

        def __enter__(self):
            return self

        def __exit__(self, *exception):
            return False

    def test_the_request_goes_with_its_method_its_headers_and_a_time_limit(self):
        with patch(
            "urllib.request.urlopen", return_value=self.Answer(201, b"{}")
        ) as urlopen:
            answer = review_service.send_request(
                "POST",
                "https://review.peppy.bot/api/rounds",
                {"Authorization": "Bearer x"},
                b"{}",
            )
        self.assertEqual(answer, (201, b"{}"))
        (request,) = urlopen.call_args.args
        self.assertEqual(request.get_method(), "POST")
        self.assertEqual(request.full_url, "https://review.peppy.bot/api/rounds")
        self.assertEqual(request.get_header("Authorization"), "Bearer x")
        self.assertEqual(request.data, b"{}")
        self.assertEqual(
            urlopen.call_args.kwargs["timeout"], review_service.SERVICE_TIMEOUT_SECONDS
        )

    def test_a_refusal_gives_its_status_and_its_body(self):
        refusal = urllib.error.HTTPError(
            "https://review.peppy.bot/api/rounds",
            409,
            "Conflict",
            {},
            io.BytesIO(b'{"error": "x"}'),
        )
        with patch("urllib.request.urlopen", side_effect=refusal):
            self.assertEqual(
                review_service.send_request("POST", "https://x", {}, b"{}"),
                (409, b'{"error": "x"}'),
            )

    def test_a_request_that_could_not_be_sent_fails_with_no_status(self):
        # urllib wraps each fault of the send of the request in a URLError.
        fault = urllib.error.URLError(TimeoutError("timed out"))
        with (
            patch("urllib.request.urlopen", side_effect=fault),
            self.assertRaisesRegex(ServiceError, "gave no answer") as failed,
        ):
            review_service.send_request("POST", "https://x", {}, b"{}")
        self.assertIsNone(failed.exception.status)
        self.assertFalse(failed.exception.sent)

    def test_a_request_whose_answer_did_not_come_was_sent(self):
        # A fault after the send, when urllib waits for the answer or reads
        # it, is not wrapped.
        for fault in (TimeoutError("timed out"), ConnectionResetError("reset")):
            with (
                self.subTest(fault=type(fault).__name__),
                patch("urllib.request.urlopen", side_effect=fault),
                self.assertRaisesRegex(ServiceError, "did not come") as failed,
            ):
                review_service.send_request("POST", "https://x", {}, b"{}")
            self.assertIsNone(failed.exception.status)
            self.assertTrue(failed.exception.sent)


if __name__ == "__main__":
    unittest.main()
