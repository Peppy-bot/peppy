"""Tests for functions.claude (shared claude CLI helper)."""

from __future__ import annotations

import json
import subprocess
from collections.abc import Callable
from pathlib import Path
from typing import Any, ClassVar
from unittest.mock import MagicMock, patch

import pytest

from functions.claude import (
    CLAUDE_EFFORT,
    CLAUDE_MODEL,
    HEARTBEAT_SECONDS,
    ClaudeTimeoutError,
    _heartbeat,
    run_claude,
)
from functions.cli import ReleaseError

from .helpers import claude_answer, flag_value, unwrapped

_SCHEMA: dict = {
    "type": "object",
    "properties": {"ok": {"type": "boolean"}},
    "required": ["ok"],
}


def _mock_run(
    structured: object,
    returncode: int = 0,
    *,
    capture: dict[str, Any] | None = None,
) -> Callable[..., MagicMock]:
    """Build a subprocess.run replacement mimicking ``claude --json-schema``."""

    def _run(cmd: list[str], *args: object, **kwargs: object) -> MagicMock:
        if capture is not None:
            capture["cmd"] = cmd
            capture["input"] = kwargs.get("input")
        return claude_answer(structured, returncode)

    return _run


def _captured_cmd(tmp_path: Path, **overrides: Any) -> list[str]:
    """The argv that run_claude gives a CLI answering {"ok": True}.

    run_claude gets the prompt "p", the Read tool, the default permission
    mode, _SCHEMA and the activity "judging", unless *overrides* names
    another value for one of them.
    """
    capture: dict[str, Any] = {}
    arguments: dict[str, Any] = {
        "allowed_tools": "Read",
        "permission_mode": "default",
        "cwd": tmp_path,
        "json_schema": _SCHEMA,
        "activity": "judging",
        **overrides,
    }
    with patch(
        "functions.claude.subprocess.run",
        side_effect=_mock_run({"ok": True}, capture=capture),
    ):
        run_claude("p", **arguments)
    return capture["cmd"]


# --- run_claude ---


def test_run_claude_returns_structured_output(tmp_path: Path) -> None:
    with patch("functions.claude.subprocess.run", side_effect=_mock_run({"ok": True})):
        out = run_claude(
            "prompt",
            allowed_tools="Read",
            permission_mode="bypassPermissions",
            cwd=tmp_path,
            json_schema=_SCHEMA,
            activity="judging",
        )
    assert out == {"ok": True}


def test_run_claude_sets_model_and_effort_and_pipes_prompt_via_stdin(
    tmp_path: Path,
) -> None:
    capture: dict[str, Any] = {}
    with patch(
        "functions.claude.subprocess.run",
        side_effect=_mock_run({"ok": True}, capture=capture),
    ):
        run_claude(
            "the-prompt",
            allowed_tools="Read Grep Glob",
            permission_mode="bypassPermissions",
            cwd=tmp_path,
            json_schema=_SCHEMA,
            activity="judging",
        )
    cmd = capture["cmd"]
    assert cmd[0] == "claude"
    assert "-p" in cmd
    assert flag_value(cmd, "--model") == CLAUDE_MODEL
    assert flag_value(cmd, "--effort") == CLAUDE_EFFORT
    assert flag_value(cmd, "--output-format") == "json"
    assert flag_value(cmd, "--permission-mode") == "bypassPermissions"
    assert flag_value(cmd, "--allowed-tools") == "Read Grep Glob"
    # The prompt is piped via stdin, never placed on the command line.
    assert capture["input"] == "the-prompt"
    assert "the-prompt" not in cmd


def test_run_claude_starts_no_mcp_server(tmp_path: Path) -> None:
    cmd = _captured_cmd(tmp_path)
    assert "--strict-mcp-config" in cmd


def test_run_claude_passes_schema_as_json(tmp_path: Path) -> None:
    cmd = _captured_cmd(tmp_path)
    # The schema rides argv as serialized JSON the CLI can validate against.
    assert json.loads(flag_value(cmd, "--json-schema")) == _SCHEMA


def test_run_claude_disables_tools_when_tools_empty(tmp_path: Path) -> None:
    cmd = _captured_cmd(
        tmp_path, allowed_tools="", permission_mode="bypassPermissions", tools=""
    )
    # `--tools ""` disables all tools; an empty allowlist is omitted entirely.
    assert flag_value(cmd, "--tools") == ""
    assert "--allowed-tools" not in cmd


def test_run_claude_effort_override(tmp_path: Path) -> None:
    cmd = _captured_cmd(tmp_path, effort="low")
    assert flag_value(cmd, "--effort") == "low"


def test_run_claude_defaults_to_pinned_effort(tmp_path: Path) -> None:
    cmd = _captured_cmd(tmp_path)
    assert flag_value(cmd, "--effort") == CLAUDE_EFFORT


def test_run_claude_omits_tools_flag_by_default(tmp_path: Path) -> None:
    cmd = _captured_cmd(tmp_path)
    assert "--tools" not in cmd
    assert flag_value(cmd, "--allowed-tools") == "Read"


@pytest.mark.parametrize(
    ("returncode", "stdout", "stderr", "match"),
    [
        pytest.param(2, "", "boom", "claude CLI failed", id="nonzero-exit"),
        pytest.param(
            0, "not json", "", "did not return valid JSON", id="invalid-outer-json"
        ),
        pytest.param(0, "[]", "", "not an object", id="non-object-envelope"),
        pytest.param(
            0,
            json.dumps({"type": "result", "result": "[]", "structured_output": []}),
            "",
            "missing 'structured_output'",
            id="non-object-structured-output",
        ),
    ],
)
def test_run_claude_raises_on_a_bad_answer(
    tmp_path: Path, returncode: int, stdout: str, stderr: str, match: str
) -> None:
    mock = MagicMock()
    mock.returncode = returncode
    mock.stdout = stdout
    mock.stderr = stderr
    with (
        patch("functions.claude.subprocess.run", return_value=mock),
        pytest.raises(ReleaseError, match=match),
    ):
        run_claude(
            "p",
            allowed_tools="Read",
            permission_mode="bypassPermissions",
            cwd=tmp_path,
            json_schema=_SCHEMA,
            activity="judging",
        )


def test_run_claude_raises_on_missing_structured_output(tmp_path: Path) -> None:
    # An envelope without structured_output means the CLI never forced the
    # schema (an older CLI, or a run that died before the final answer); the
    # prose result is surfaced so the failure is diagnosable.
    mock = MagicMock()
    mock.returncode = 0
    mock.stdout = json.dumps({"type": "result", "result": "The docs are fine."})
    mock.stderr = ""
    with (
        patch("functions.claude.subprocess.run", return_value=mock),
        pytest.raises(ReleaseError, match="missing 'structured_output'") as excinfo,
    ):
        run_claude(
            "p",
            allowed_tools="Read",
            permission_mode="bypassPermissions",
            cwd=tmp_path,
            json_schema=_SCHEMA,
            activity="judging",
        )
    assert "The docs are fine." in str(excinfo.value)


# --- the heartbeat ---


def test_heartbeat_says_the_minutes_so_far_until_stopped(
    capfd: pytest.CaptureFixture[str],
) -> None:
    stop = MagicMock()
    stop.wait.side_effect = [False, False, True]
    with patch("functions.claude.time.monotonic", side_effect=[70.0, 130.0]):
        _heartbeat("judging the diff", stop, 10.0)

    err = unwrapped(capfd.readouterr().err)
    assert "Still judging the diff (1 min so far)..." in err
    assert "Still judging the diff (2 min so far)..." in err
    stop.wait.assert_called_with(HEARTBEAT_SECONDS)


def test_heartbeat_prints_bracketed_text_of_the_activity_as_it_is(
    capfd: pytest.CaptureFixture[str],
) -> None:
    stop = MagicMock()
    stop.wait.side_effect = [False, True]
    with patch("functions.claude.time.monotonic", return_value=60.0):
        _heartbeat("confirming the gap in ID[/SLOT]", stop, 0.0)

    err = unwrapped(capfd.readouterr().err)
    assert "Still confirming the gap in ID[/SLOT] (1 min so far)..." in err


class _RecordedThread:
    """A stand-in for threading.Thread that records how it was driven."""

    started: ClassVar[list[_RecordedThread]] = []

    def __init__(self, *, target: Any, args: tuple, daemon: bool) -> None:
        self.target = target
        self.args = args
        self.daemon = daemon
        self.running = False
        self.joined = False

    def start(self) -> None:
        self.running = True
        _RecordedThread.started.append(self)

    def join(self) -> None:
        self.joined = True


@pytest.fixture
def recorded_threads() -> list[_RecordedThread]:
    _RecordedThread.started = []
    with patch("functions.claude.threading.Thread", _RecordedThread):
        yield _RecordedThread.started


def test_run_claude_keeps_a_heartbeat_only_while_the_cli_runs(
    tmp_path: Path, recorded_threads: list[_RecordedThread]
) -> None:
    with patch("functions.claude.subprocess.run", side_effect=_mock_run({"ok": True})):
        run_claude(
            "p",
            allowed_tools="Read",
            permission_mode="default",
            cwd=tmp_path,
            json_schema=_SCHEMA,
            activity="judging the diff",
        )

    (thread,) = recorded_threads
    assert thread.target is _heartbeat
    assert thread.daemon
    activity, stop, _started = thread.args
    assert activity == "judging the diff"
    # Stopped and joined once the CLI answered, so no line prints afterwards.
    assert stop.is_set()
    assert thread.joined


def test_run_claude_stops_the_heartbeat_when_the_cli_fails(
    tmp_path: Path, recorded_threads: list[_RecordedThread]
) -> None:
    with (
        patch(
            "functions.claude.subprocess.run",
            side_effect=_mock_run({"ok": True}, returncode=2),
        ),
        pytest.raises(ReleaseError, match="claude CLI failed"),
    ):
        run_claude(
            "p",
            allowed_tools="Read",
            permission_mode="default",
            cwd=tmp_path,
            json_schema=_SCHEMA,
            activity="judging the diff",
        )

    (thread,) = recorded_threads
    assert thread.args[1].is_set()
    assert thread.joined


def test_claude_defaults_to_the_opus_alias_with_xhigh_effort() -> None:
    assert CLAUDE_MODEL == "opus"
    assert CLAUDE_EFFORT == "xhigh"


def test_run_claude_forwards_timeout_and_wraps_expiry(
    tmp_path: Path, recorded_threads: list[_RecordedThread]
) -> None:
    seen_kwargs: list[dict[str, Any]] = []

    def _run(cmd: list[str], **kwargs: Any) -> MagicMock:
        seen_kwargs.append(kwargs)
        return claude_answer({"ok": True})

    with patch("functions.claude.subprocess.run", side_effect=_run):
        run_claude(
            "p",
            allowed_tools="Read",
            permission_mode="default",
            cwd=tmp_path,
            json_schema=_SCHEMA,
            activity="judging",
        )
        run_claude(
            "p",
            allowed_tools="Read",
            permission_mode="default",
            cwd=tmp_path,
            json_schema=_SCHEMA,
            activity="translating",
            timeout=12.5,
        )

    assert "timeout" not in seen_kwargs[0]
    assert seen_kwargs[1]["timeout"] == 12.5

    with (
        patch(
            "functions.claude.subprocess.run",
            side_effect=subprocess.TimeoutExpired(cmd=["claude"], timeout=5.0),
        ),
        pytest.raises(
            ClaudeTimeoutError, match="claude CLI timed out after 5s while translating"
        ),
    ):
        run_claude(
            "p",
            allowed_tools="Read",
            permission_mode="default",
            cwd=tmp_path,
            json_schema=_SCHEMA,
            activity="translating",
            timeout=5.0,
        )

    assert recorded_threads[-1].args[1].is_set()
    assert recorded_threads[-1].joined
