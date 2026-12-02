"""The review service of OpenCodeReview, as the review of a set talks to it
(open_code_review.py): the Cloudflare Worker of .github/review-service/ at
REVIEW_SERVICE_URL, which stores the rounds and the findings of each set,
shows them to the members of the teams of the organization, and writes to
GitHub as the App `peppy-open-code-review`.

- Each set has one key (set_key for the sets of a branch, pull_request_key for
  a pull request alone), one segment of a URL path: the page of the set is
  set_url.
- The review job reads the context of its set (ServiceApi.context) with the
  read token: the heads that the newest round read, and the findings that are
  open or that a person marked. It writes nothing to the service.
- The report job sends the round, or the cause of a review that did not
  complete (ServiceApi.post), with the write token.

A call that the service fails (a 5xx) or that gets no answer is made again,
up to SERVICE_ATTEMPTS calls (can_repeat). Standard library only.
"""

from __future__ import annotations

import hashlib
import json
import re
import urllib.error
import urllib.request
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from enum import Enum

REVIEW_SERVICE_URL = "https://review.peppy.bot"
ROUNDS_PATH = "/api/rounds"
FAILED_ROUNDS_PATH = "/api/rounds/failed"

# The prefixes of the keys of the two kinds of set, so that a set whose
# branch looks like the key of a pull request is another key.
SET_KEY_PREFIX = "set-"
PULL_REQUEST_KEY_PREFIX = "pull-"
# The longest slug of a branch in a key, and the length of the part of the
# SHA-256 of the branch that follows it.
SLUG_LENGTH = 40
HASH_LENGTH = 12
NOT_ALPHANUMERIC = re.compile(r"[^A-Za-z0-9]+")


def set_key(branch: str) -> str:
    """The key of the set of a branch: a slug that a person can read, and a
    part of the SHA-256 of the branch, which keeps two branches with one slug
    apart. The key holds `a-z`, `0-9` and `-` alone, whatever the branch
    holds (`/`, `..`, `#`, `?`, `%`), so it is one segment of a URL path."""
    slug = NOT_ALPHANUMERIC.sub("-", branch).lower()[:SLUG_LENGTH].strip("-")
    digest = hashlib.sha256(branch.encode()).hexdigest()[:HASH_LENGTH]
    return f"{SET_KEY_PREFIX}{slug}-{digest}" if slug else f"{SET_KEY_PREFIX}{digest}"


def pull_request_key(repository: str, number: int) -> str:
    """The key of a pull request that is in no set, a set of one."""
    return f"{PULL_REQUEST_KEY_PREFIX}{repository}-{number}"


def set_url(key: str) -> str:
    """The page of the set on the review service."""
    return f"{REVIEW_SERVICE_URL}/sets/{key}/"


class SetKind(Enum):
    """What a key names: the pull requests of a branch, or one pull request
    that is in no set."""

    SET = "set"
    PULL = "pull"


class ServiceError(Exception):
    """A call to the review service that failed. `status` is the HTTP status
    of its answer; None when the service gave no answer. `sent` tells that
    the request reached the service and no answer came in time: the service
    can have done the request."""

    def __init__(self, message: str, status: int | None = None, sent: bool = False):
        super().__init__(message)
        self.status = status
        self.sent = sent


# The context of a set ------------------------------------------------------------


class FindingState(Enum):
    """The states of the findings that the context gives: one that blocks the
    approval, one whose pull request left the set, and one that a person
    marked as not to correct."""

    OPEN = "open"
    OUT_OF_SET = "out_of_set"
    WILL_NOT_FIX = "will_not_fix"


@dataclass(frozen=True)
class KnownFinding:
    """A finding of an earlier round, as the service holds it."""

    id: str
    state: FindingState
    repository: str
    number: int
    path: str
    start_line: int
    end_line: int
    severity: str
    category: str
    title: str
    body: str
    # The reason of a mark; None for a finding that has no mark.
    mark_reason: str | None


@dataclass(frozen=True)
class ReviewedHead:
    """A pull request of the newest round of a set: the head and the base
    branch that the round read, whether the round gave it the status success,
    and whether the round read its change."""

    repository: str
    number: int
    head: str
    base_branch: str
    succeeded: bool
    reviewed: bool


@dataclass(frozen=True)
class ReviewContext:
    """What the service holds of a set: the number of its newest round (0 for
    none), whether its newest report is a round that completed, the pull
    requests of that round, and its findings that are not addressed."""

    round: int
    completed: bool
    heads: tuple[ReviewedHead, ...]
    findings: tuple[KnownFinding, ...]


COMMIT = re.compile(r"[0-9a-f]{40}")
# The form of the id of a finding, which the schema of the answer of Claude
# and the URL of a mark hold.
FINDING_ID = re.compile(r"[A-Za-z0-9_-]{1,64}")
COMPLETED_STATUS = "completed"
REPORT_STATUSES = frozenset({COMPLETED_STATUS, "failed"})
SUCCESS_STATE = "success"
STATUS_STATES = frozenset({SUCCESS_STATE, "failure"})


def context_failure(detail: str) -> ServiceError:
    return ServiceError(f"the context of the review service has no form: {detail}")


def text_of(item: Mapping, key: str) -> str:
    value = item.get(key)
    if not isinstance(value, str) or not value:
        raise context_failure(f"`{key}` is not a text")
    return value


def number_of(item: Mapping, key: str, least: int) -> int:
    value = item.get(key)
    if not isinstance(value, int) or isinstance(value, bool) or value < least:
        raise context_failure(f"`{key}` is not a number from {least}")
    return value


def objects_of(item: Mapping, key: str) -> list[Mapping]:
    entries = item.get(key)
    if not isinstance(entries, list) or not all(
        isinstance(entry, Mapping) for entry in entries
    ):
        raise context_failure(f"`{key}` is not a list of objects")
    return entries


def parse_reviewed_head(item: Mapping) -> ReviewedHead:
    head = text_of(item, "head")
    if not COMMIT.fullmatch(head):
        raise context_failure("a head is not a commit")
    state = text_of(item, "status")
    if state not in STATUS_STATES:
        raise context_failure(f"`{state}` is not a state of a status")
    reviewed = item.get("reviewed")
    if not isinstance(reviewed, bool):
        raise context_failure("`reviewed` is not a boolean")
    return ReviewedHead(
        text_of(item, "repository"),
        number_of(item, "number", 1),
        head,
        text_of(item, "base_branch"),
        state == SUCCESS_STATE,
        reviewed,
    )


def parse_known_finding(item: Mapping) -> KnownFinding:
    identifier = text_of(item, "id")
    if not FINDING_ID.fullmatch(identifier):
        raise context_failure("the id of a finding has another form")
    try:
        state = FindingState(item.get("state"))
    except ValueError:
        raise context_failure("a finding has an unknown state") from None
    reason = item.get("mark_reason")
    if reason is not None and not isinstance(reason, str):
        raise context_failure("`mark_reason` is not a text")
    return KnownFinding(
        id=identifier,
        state=state,
        repository=text_of(item, "repository"),
        number=number_of(item, "number", 1),
        path=text_of(item, "path"),
        start_line=number_of(item, "start_line", 0),
        end_line=number_of(item, "end_line", 0),
        severity=text_of(item, "severity"),
        category=text_of(item, "category"),
        title=text_of(item, "title"),
        body=text_of(item, "body"),
        mark_reason=reason,
    )


def parse_context(document: object, key: str) -> ReviewContext:
    """The context of the set `key`, in the form that the service gives and
    no other."""
    if not isinstance(document, Mapping):
        raise context_failure("it is not an object")
    if document.get("key") != key:
        raise context_failure("it is the context of another set")
    status = document.get("status")
    if status is not None and status not in REPORT_STATUSES:
        raise context_failure(f"`{status}` is not a status of a report")
    return ReviewContext(
        number_of(document, "round", 0),
        status == COMPLETED_STATUS,
        tuple(parse_reviewed_head(item) for item in objects_of(document, "pulls")),
        tuple(parse_known_finding(item) for item in objects_of(document, "findings")),
    )


# The calls -----------------------------------------------------------------------


# The attempts of each call to the service, and the wait after the call of
# each attempt that fails, times the number of that attempt.
SERVICE_ATTEMPTS = 3
SERVICE_RETRY_SECONDS = 10
SERVICE_TIMEOUT_SECONDS = 60

# A function that sends one request (the method, the URL, the headers and the
# body) and gives the status and the body of the answer. It raises
# ServiceError with no status when it gets no answer.
Send = Callable[[str, str, Mapping[str, str], bytes | None], tuple[int, bytes]]


def send_request(
    method: str, url: str, headers: Mapping[str, str], body: bytes | None
) -> tuple[int, bytes]:
    request = urllib.request.Request(
        url, data=body, headers=dict(headers), method=method
    )
    try:
        with urllib.request.urlopen(request, timeout=SERVICE_TIMEOUT_SECONDS) as answer:
            return answer.status, answer.read()
    except urllib.error.HTTPError as error:
        return error.code, error.read()
    except urllib.error.URLError as error:
        # urllib raises it for a request that it could not send.
        raise ServiceError(f"the review service gave no answer: {error}") from error
    except OSError as error:
        # The request was sent, and its answer did not come in time.
        raise ServiceError(
            f"the answer of the review service did not come: {error}", sent=True
        ) from error


def refusal_of(method: str, path: str, status: int, body: bytes) -> ServiceError:
    """The error of a call that the service refuses, with the cause that its
    answer gives."""
    try:
        document = json.loads(body)
    except ValueError:
        document = None
    if not isinstance(document, Mapping):
        document = {}
    cause = document.get("error")
    if not isinstance(cause, str) or not cause:
        cause = "it gives no cause"
    return ServiceError(
        f"the review service refused `{method} {path}` (HTTP {status}): {cause}",
        status,
    )


def can_repeat(method: str, error: ServiceError) -> bool:
    """Whether a call that failed is made again: when the service failed it
    (a 5xx), and when it gave no answer, but for a POST that reached the
    service, which can have done it: a second report while the first one
    still writes to GitHub writes two summary comments."""
    if error.status is not None:
        return error.status >= 500
    return method == "GET" or not error.sent


class ServiceApi:
    """The calls to the review service with one of its two tokens."""

    def __init__(
        self, token: str, wait: Callable[[float], None], send: Send = send_request
    ):
        self.token = token
        self.wait = wait
        self.send = send

    def request(self, method: str, path: str, body: object = None) -> object:
        headers = {
            "Authorization": f"Bearer {self.token}",
            "Accept": "application/json",
            "User-Agent": "peppy-open-code-review",
        }
        data = None
        if body is not None:
            headers["Content-Type"] = "application/json"
            # A lone surrogate in a text, which UTF-8 cannot hold, becomes `?`.
            data = json.dumps(body, ensure_ascii=False).encode(errors="replace")
        for attempt in range(1, SERVICE_ATTEMPTS + 1):
            try:
                return self.answer(method, path, headers, data)
            except ServiceError as error:
                if not can_repeat(method, error) or attempt == SERVICE_ATTEMPTS:
                    raise
                print(f"The call failed ({error}): attempt {attempt + 1}.", flush=True)
                self.wait(SERVICE_RETRY_SECONDS * attempt)
        raise AssertionError("unreachable")

    def answer(
        self, method: str, path: str, headers: Mapping[str, str], data: bytes | None
    ) -> object:
        status, body = self.send(method, f"{REVIEW_SERVICE_URL}{path}", headers, data)
        if not 200 <= status < 300:
            raise refusal_of(method, path, status, body)
        try:
            return json.loads(body)
        except ValueError as error:
            raise ServiceError(
                f"the answer of the review service to `{method} {path}` is not JSON"
            ) from error

    def context(self, key: str) -> ReviewContext:
        return parse_context(self.request("GET", f"/api/sets/{key}/context"), key)

    def post(self, path: str, document: Mapping) -> Mapping:
        answer = self.request("POST", path, document)
        if not isinstance(answer, Mapping):
            raise ServiceError(
                f"the answer of the review service to `POST {path}` is not an object"
            )
        return answer
