"""Shared helper for driving the ``claude`` CLI from the release scripts.

The docs and concepts video checks and the release notes generator run
``claude -p`` with the Opus alias, an explicit effort and a JSON Schema.
They read the structured output from the CLI's JSON envelope.

The run starts no MCP server (``--strict-mcp-config``): a ``claude -p`` run
starts each server of a ``.mcp.json`` in its working directory with no
approval, and the scripts run it in the checkout of the release.

Requires ``claude`` on PATH, already authenticated in the invoking environment.
"""

from __future__ import annotations

import json
import subprocess
import threading
import time
from pathlib import Path

from rich.markup import escape

from .cli import ReleaseError, console

CLAUDE_MODEL = "opus"
CLAUDE_EFFORT = "xhigh"


class ClaudeTimeoutError(ReleaseError):
    """Raised when ``claude -p`` exceeds its caller-supplied timeout."""

# How often, while ``claude`` runs, the log says it is still at work. A run
# prints nothing of its own until it answers, and a large task keeps it busy
# for many minutes.
HEARTBEAT_SECONDS = 60.0


def _heartbeat(activity: str, stop: threading.Event, started: float) -> None:
    """Say every HEARTBEAT_SECONDS that *activity* goes on, until *stop* is set."""
    while not stop.wait(HEARTBEAT_SECONDS):
        minutes = round((time.monotonic() - started) / 60)
        console.print(
            f"[dim]Still {escape(activity)} ({minutes} min so far)...[/dim]"
        )


def run_claude(
    prompt: str,
    *,
    allowed_tools: str,
    permission_mode: str,
    cwd: Path,
    json_schema: dict,
    activity: str,
    tools: str | None = None,
    effort: str = CLAUDE_EFFORT,
    timeout: float | None = None,
) -> dict:
    """Run ``claude -p`` and return its schema-validated structured output.

    ``activity`` names what the run does, as a verb phrase ("judging the
    diff"): while the CLI runs, a line every HEARTBEAT_SECONDS says it is
    still at it, with the minutes elapsed, so a long run reads as work rather
    than a hang.

    ``json_schema`` is passed to the CLI via ``--json-schema``, which forces
    the final response through a validated structured-output tool call: a
    prose-only answer cannot reach the caller, and the parsed object arrives
    in the envelope's ``structured_output`` field. Callers still validate the
    object's contents: the CLI is not pinned, so its enforcement is a
    convenience, not a contract.

    ``tools`` controls which built-in tools exist for the run: pass "" to
    disable all tools (a pure text transformation), or a space/comma list to
    restrict them. When None, the CLI's default tool set is available.
    ``allowed_tools`` is the auto-approve allowlist and is omitted when empty.
    ``effort`` defaults to the pinned CLAUDE_EFFORT; callers may pass a lower
    tier (for example "low") for latency-sensitive, low-complexity tasks.
    """
    # Prompt is piped via stdin rather than passed as an argv element: prompts
    # can embed large diffs or changelogs that exceed ARG_MAX on Linux
    # (~128KB) and would trigger E2BIG.
    cmd = [
        "claude",
        "-p",
        "--model",
        CLAUDE_MODEL,
        "--effort",
        effort,
        "--output-format",
        "json",
        "--permission-mode",
        permission_mode,
        "--json-schema",
        json.dumps(json_schema),
        "--strict-mcp-config",
    ]
    if tools is not None:
        cmd += ["--tools", tools]
    if allowed_tools:
        cmd += ["--allowed-tools", allowed_tools]
    stop = threading.Event()
    ticker = threading.Thread(
        target=_heartbeat, args=(activity, stop, time.monotonic()), daemon=True
    )
    ticker.start()
    try:
        run_kwargs: dict = {
            "cwd": cwd,
            "input": prompt,
            "capture_output": True,
            "text": True,
            "check": False,
        }
        if timeout is not None:
            run_kwargs["timeout"] = timeout
        result = subprocess.run(cmd, **run_kwargs)
    except subprocess.TimeoutExpired as e:
        raise ClaudeTimeoutError(
            f"claude CLI timed out after {timeout:.0f}s while {activity}"
        ) from e
    finally:
        stop.set()
        ticker.join()
    if result.returncode != 0:
        raise ReleaseError(
            f"claude CLI failed (exit {result.returncode}): "
            f"{result.stderr.strip() or result.stdout.strip()}"
        )
    try:
        payload = json.loads(result.stdout)
    except json.JSONDecodeError as e:
        raise ReleaseError(
            f"claude did not return valid JSON ({e}); stdout={result.stdout[:500]!r}"
        ) from e
    if not isinstance(payload, dict):
        raise ReleaseError(f"claude response is not an object: {payload!r}")
    structured = payload.get("structured_output")
    if not isinstance(structured, dict):
        text = payload.get("result")
        raise ReleaseError(
            f"claude response missing 'structured_output' object; "
            f"result text={str(text)[:500]!r}"
        )
    return structured
