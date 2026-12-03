"""The run of the Claude CLI and the checkouts of an OpenCodeReview review
(open_code_review.py).

Claude only reads, and nothing of a pull request can change what it runs:

- The CLI runs with the tools Read, Grep and Glob alone, in its restricted
  mode, which confines them to its directories and ignores the settings files.
  It has no shell, no network tool and no token: its environment holds the
  Claude login alone (claude_environment).
- Its working directory holds only files of the base branches (Layout). The
  heads and the diffs are in directories that the CLI reads as data. A
  checkout writes each symbolic link of a commit as a plain file that holds
  its target (Workspace.check_out), so a head cannot point the CLI at a file
  out of its directories.
- The CLI also runs in its safe mode, which loads no customization: no
  CLAUDE.md of any of its directories, no skill, no plugin and no hook. So no
  agent file of a repository, of a base branch or of a head, adds to the
  prompt, and the rules of the review are in the prompt alone.

The model, the effort and the version of the CLI are pinned, so that a change
of a default or a new release does not change the reviewer. The CLI runs at
its default effort when it does not know the value of `--effort`, and says so
on its standard error alone: such a run fails the review. Standard library
only: the run uses the python3 and the git of its runner.
"""

from __future__ import annotations

import base64
import json
import os
import re
import subprocess
import sys
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path, PurePosixPath

# The merge-set bot holds the repositories, the pull requests and the git
# environment that the checkouts use. The action runs from the whole
# repository at its commit, so .github/merge-set is there.
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "merge-set"))
import merge_set
from merge_set import MergeSetError, PullRequest, Repository, resolve

# The model and the effort of each run. Use the full id of the model, not an
# alias that follows the newest model.
CLAUDE_MODEL = "claude-opus-5-5"
CLAUDE_EFFORT = "xhigh"
# The version of the CLI, which the action that runs the review installs
# (test_open_code_review.py checks it).
CLAUDE_CLI_VERSION = "2.1.327"
# The tools of each run: they read, and nothing else.
CLAUDE_TOOLS = "Read Grep Glob"
# The only variables of the environment of the CLI: the Claude login, and
# what a process needs to start.
CLAUDE_ENVIRONMENT = ("CLAUDE_CODE_OAUTH_TOKEN", "HOME", "PATH", "LANG", "TMPDIR")
# A run that does not end within these limits fails the review.
REVIEW_TIMEOUT_SECONDS = 45 * 60
GIT_TIMEOUT_SECONDS = 10 * 60
# The lines of context around each change of a diff, as GitHub shows a pull
# request.
DIFF_CONTEXT_LINES = 3


class ReviewFailure(Exception):
    """A review that does not complete. Its text is the cause that the page
    of the set shows, so it names labels, commits and fixed texts alone, never
    content of a repository or text of the model."""


class InvalidAnswer(ReviewFailure):
    def __init__(self, detail: str):
        super().__init__(
            f"The answer of Claude does not agree with its schema: {detail}."
        )


def is_relative_path(text: str) -> bool:
    path = PurePosixPath(text)
    return not path.is_absolute() and ".." not in path.parts and str(path) == text


def nonempty_text(
    item: Mapping,
    key: str,
    where: str,
    fail: Callable[[str], ReviewFailure] = InvalidAnswer,
) -> str:
    """The text at `key` of a document; `fail` makes the exception of a
    document that does not agree with its schema, from the detail."""
    value = item.get(key)
    if not isinstance(value, str) or not value.strip():
        raise fail(f"{where} has no `{key}` text")
    return value


@dataclass(frozen=True)
class Layout:
    """Where the files of a review are: the working directory of the CLI with
    the base branches, the heads, and the diffs to review."""

    default_branches: Path
    heads: Path
    changes: Path

    def default_branch_of(self, repository: Repository) -> Path:
        return self.default_branches / repository.name

    def head_of(self, repository: Repository) -> Path:
        return self.heads / repository.name


def skill_text(text: str) -> str:
    """The skill without its front matter."""
    if text.startswith("---\n"):
        end = text.find("\n---\n", 4)
        if end >= 0:
            return text[end + 5 :].strip()
    return text.strip()


# Claude -----------------------------------------------------------------------


def claude_command(schema: Mapping, layout: Layout) -> list[str]:
    """The CLI run: a pinned model and effort, the read tools alone in the
    restricted mode, no agent file in the safe mode, no MCP server, no skill,
    no saved session, the heads and the diffs as more directories to read,
    and an answer that the schema forces."""
    return [
        "claude",
        "-p",
        "--model",
        CLAUDE_MODEL,
        "--effort",
        CLAUDE_EFFORT,
        "--output-format",
        "json",
        "--json-schema",
        json.dumps(schema),
        "--restricted",
        "--safe-mode",
        "--tools",
        CLAUDE_TOOLS,
        "--allowed-tools",
        CLAUDE_TOOLS,
        "--permission-mode",
        "dontAsk",
        "--strict-mcp-config",
        "--disable-slash-commands",
        "--no-session-persistence",
        "--add-dir",
        str(layout.heads),
        "--add-dir",
        str(layout.changes),
    ]


def claude_environment(environment: Mapping[str, str]) -> dict[str, str]:
    """The environment of the CLI: the Claude login and what a process needs
    to start, and no token of GitHub or of the review service."""
    return {
        name: environment[name] for name in CLAUDE_ENVIRONMENT if name in environment
    }


USAGE_LIMIT = re.compile(r"usage limit|limit reached|rate limit", re.IGNORECASE)
# The warning of the CLI when it does not know the value of `--effort`. The
# CLI then runs at the default effort of the model and exits as usual.
IGNORED_EFFORT = re.compile(r"Unknown --effort value")


def parse_envelope(returncode: int, stdout: str, stderr: str) -> object:
    """The structured answer in the JSON envelope that the CLI prints, of a
    run at the pinned effort."""
    if IGNORED_EFFORT.search(stderr):
        raise ReviewFailure(
            f"The Claude CLI did not take the effort `{CLAUDE_EFFORT}` and ran at its "
            "default effort: the log of the run gives its warning."
        )
    try:
        envelope = json.loads(stdout)
    except json.JSONDecodeError:
        envelope = None
    result = envelope.get("result") if isinstance(envelope, Mapping) else None
    said = f"{result or ''}\n{stderr}"
    if returncode != 0 or not isinstance(envelope, Mapping) or envelope.get("is_error"):
        if USAGE_LIMIT.search(said):
            raise ReviewFailure("The Claude login is at its usage limit.")
        raise ReviewFailure(
            f"The Claude CLI failed (exit {returncode}): the log of the run gives "
            "its output."
        )
    if "structured_output" not in envelope:
        raise InvalidAnswer("it has no structured output")
    return envelope["structured_output"]


ClaudeRunner = Callable[[str, Mapping, str, int], object]


def run_claude(environment: Mapping[str, str], layout: Layout) -> ClaudeRunner:
    """A runner of the CLI in the working directory of the layout: the prompt
    goes to its standard input (a prompt with large data passes no limit of
    the command line), and the log of the run keeps the answer."""

    def run(prompt: str, schema: Mapping, activity: str, timeout: int) -> object:
        print(f"::group::Claude: {activity}", flush=True)
        try:
            result = subprocess.run(
                claude_command(schema, layout),
                cwd=layout.default_branches,
                input=prompt,
                capture_output=True,
                text=True,
                env=claude_environment(environment),
                timeout=timeout,
                check=False,
            )
        except subprocess.TimeoutExpired as error:
            raise ReviewFailure(
                f"The Claude CLI did not end within {timeout // 60} minutes."
            ) from error
        finally:
            print("::endgroup::", flush=True)
        print(
            f"Claude ({activity}) exited {result.returncode}:\n"
            f"{result.stdout}\n{result.stderr}",
            flush=True,
        )
        return parse_envelope(result.returncode, result.stdout, result.stderr)

    return run


# The workspace ------------------------------------------------------------------


class GitFailure(ReviewFailure):
    pass


class Workspace:
    """The checkouts and the diffs of a review, in the layout that the CLI
    reads. Each repository is fetched once, without its files: git fetches
    the files of each checkout as it writes them."""

    def __init__(
        self,
        root: Path,
        token: str,
        remote_of: Callable[[Repository], str] = merge_set.github_remote,
    ):
        self.root = root
        self.layout = Layout(
            root / "default-branches", root / "heads", root / "changes"
        )
        self.remote_of = remote_of
        credentials = base64.b64encode(f"x-access-token:{token}".encode()).decode()
        self.environment = {
            **resolve.git_environment(),
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_COUNT": "1",
            "GIT_CONFIG_KEY_0": "http.https://github.com/.extraHeader",
            "GIT_CONFIG_VALUE_0": f"AUTHORIZATION: basic {credentials}",
        }
        for directory in (
            self.layout.default_branches,
            self.layout.heads,
            self.layout.changes,
            root / "git",
        ):
            directory.mkdir(parents=True, exist_ok=True)

    def git(
        self, repository: Repository, *arguments: str, check: bool = True
    ) -> subprocess.CompletedProcess:
        command = [
            "git",
            "-C",
            str(self.root / "git" / f"{repository.name}.git"),
            *arguments,
        ]
        # A diff shows the bytes of the files, which need not be UTF-8: a byte
        # that is not becomes the replacement character.
        try:
            result = subprocess.run(
                command,
                capture_output=True,
                text=True,
                errors="replace",
                env=self.environment,
                timeout=GIT_TIMEOUT_SECONDS,
                check=False,
            )
        except subprocess.TimeoutExpired as error:
            raise GitFailure(
                f"A git command on {repository.name} did not end in time."
            ) from error
        if check and result.returncode != 0:
            print(
                f"`git {' '.join(arguments)}` failed: {result.stderr.strip()}",
                flush=True,
            )
            raise GitFailure(
                f"A git command on {repository.name} failed: the log of the run "
                "gives its output."
            )
        return result

    def fetch(self, pull_request: PullRequest, reviewed_head: str | None) -> str | None:
        """Fetch the base branch and the head of the pull request, and the
        head that the newest round read when GitHub still has it; that head,
        or None."""
        repository = pull_request.repository
        (self.root / "git" / f"{repository.name}.git").mkdir(
            parents=True, exist_ok=True
        )
        self.git(repository, "init", "--quiet", "--bare")
        self.git(repository, "remote", "add", "origin", self.remote_of(repository))
        self.git(repository, "config", "remote.origin.promisor", "true")
        self.git(repository, "config", "remote.origin.partialCloneFilter", "blob:none")
        base_ref = f"refs/heads/{pull_request.base_branch}"
        self.git(
            repository,
            "fetch",
            "--quiet",
            "--no-tags",
            "--filter=blob:none",
            "origin",
            f"+{base_ref}:refs/remotes/origin/{pull_request.base_branch}",
            pull_request.head_commit,
        )
        if reviewed_head is None or reviewed_head == pull_request.head_commit:
            return reviewed_head
        fetched = self.git(
            repository,
            "fetch",
            "--quiet",
            "--no-tags",
            "--filter=blob:none",
            "origin",
            reviewed_head,
            check=False,
        )
        return reviewed_head if fetched.returncode == 0 else None

    def base_commit(self, pull_request: PullRequest) -> str:
        """The tip of the base branch, whose files are the base branch that
        the CLI runs in."""
        return self.git(
            pull_request.repository,
            "rev-parse",
            f"refs/remotes/origin/{pull_request.base_branch}",
        ).stdout.strip()

    def merge_base(self, pull_request: PullRequest, base: str) -> str:
        return self.git(
            pull_request.repository, "merge-base", base, pull_request.head_commit
        ).stdout.strip()

    def check_out(self, repository: Repository, commit: str, path: Path) -> None:
        """Check out the commit at the path, with each symbolic link as a plain
        file that holds its target."""
        self.git(
            repository,
            "-c",
            "core.symlinks=false",
            "worktree",
            "add",
            "--quiet",
            "--detach",
            str(path),
            commit,
        )

    def diff(
        self, repository: Repository, start: str, head: str, paths: Sequence[str] = ()
    ) -> str:
        arguments = [
            "diff",
            "--no-color",
            "--no-ext-diff",
            f"--unified={DIFF_CONTEXT_LINES}",
            start,
            head,
        ]
        if paths:
            arguments.extend(["--", *paths])
        return self.git(repository, *arguments).stdout


# The steps of the actions -------------------------------------------------------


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
