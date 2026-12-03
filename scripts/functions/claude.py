"""Shared helper for driving the ``claude`` CLI from the release scripts.

Both the docs freshness pipeline (``docs.py``) and the release-notes
generator (``release_summary.py``) invoke Claude the same way: run
``claude -p`` with a pinned model and effort, a JSON Schema for the response,
and capture the schema-validated structured output from the JSON envelope.
This module is the single source of truth for that invocation so the model pin
and response parsing live in one place.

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

from .cli import ReleaseError, console

# Pinned for reproducibility. The prompt and its inputs are already
# deterministic for a given input, so the only sources of run-to-run drift are
# which model answers and at what effort. Pinning both removes that systematic
# drift: the same input feeds the same model at the same effort every time,
# instead of silently changing behaviour whenever the CLI's default model or
# effort is bumped.
#
# This is not bit-for-bit determinism (unattainable with an LLM: sampling is
# never fully reproducible and temperature is not configurable on Opus 4.7+).
# Callers are built to tolerate the residual variance.
#
# Use the full model id (not the "opus" alias) so the pin does not follow the
# moving "latest" pointer. "xhigh" is a high effort tier, just below "max" (the
# "ultracode" tier).
CLAUDE_MODEL = "claude-opus-4-8"
CLAUDE_EFFORT = "xhigh"

# How often, while ``claude`` runs, the log says it is still at work. A run
# prints nothing of its own until it answers, and a large task keeps it busy
# for many minutes.
HEARTBEAT_SECONDS = 60.0


def _heartbeat(activity: str, stop: threading.Event, started: float) -> None:
    """Say every HEARTBEAT_SECONDS that *activity* goes on, until *stop* is set."""
    while not stop.wait(HEARTBEAT_SECONDS):
        minutes = round((time.monotonic() - started) / 60)
        console.print(f"[dim]Still {activity} ({minutes} min so far)...[/dim]")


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
        result = subprocess.run(
            cmd, cwd=cwd, input=prompt, capture_output=True, text=True, check=False
        )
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
