"""Test the Claude boundary without a login, a network call or a clock."""

import json
import os
import subprocess
import unittest
from pathlib import Path
from unittest.mock import patch

import resolve_conflicts as conflicts

BLOCK = (
    "<<<<<<< head\nPR\n"
    "||||||| common\nancestor\n"
    "=======\nbase\n"
    ">>>>>>> main\n"
)

ENVIRONMENT = {
    "HOME": "/home/runner",
    "PATH": "/usr/bin",
    "CLAUDE_CODE_OAUTH_TOKEN": "claude",
    "MERGE_SET_TOKEN": "private",
    "GITHUB_OUTPUT": "workflow",
    "GIT_CONFIG_VALUE_0": "secret",
}


def result(answer, stderr=""):
    return subprocess.CompletedProcess(
        [], 0, json.dumps({"structured_output": answer}), stderr
    )


def failure(stderr="", returncode=1, **envelope):
    """A failed run of the CLI, which prints its JSON result for most faults."""
    stdout = json.dumps({"is_error": True, **envelope}) if envelope else ""
    return subprocess.CompletedProcess([], returncode, stdout, stderr)


class Claude(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch.dict(os.environ, ENVIRONMENT, clear=True))
        self.process = self.enterContext(patch("subprocess.run"))
        self.claude = conflicts.Claude()

    def test_the_installer_and_the_restricted_cli_get_only_their_own_inputs(self):
        self.process.return_value = result(
            {"resolved": True, "replacements": ["both\n"]}
        )
        for _ in range(2):
            self.assertEqual(
                self.claude.resolve({"../../CLAUDE.md": BLOCK}),
                {"../../CLAUDE.md": "both\n"},
            )
        install, first, second = self.process.call_args_list
        self.assertTrue(conflicts.INSTALLER.is_file())
        self.assertEqual(
            install.args[0],
            ["bash", str(conflicts.INSTALLER), "https://claude.ai/install.sh"],
        )
        self.assertEqual(set(install.kwargs["env"]), {"HOME", "PATH"})
        self.assertNotEqual(first.kwargs["cwd"], second.kwargs["cwd"])
        self.assertFalse(first.kwargs["cwd"].exists())
        self.assertEqual(
            set(first.kwargs["env"]), {"HOME", "PATH", "CLAUDE_CODE_OAUTH_TOKEN"}
        )
        self.assertEqual(first.kwargs["env"]["CLAUDE_CODE_OAUTH_TOKEN"], "claude")
        self.assertTrue(first.kwargs["capture_output"])
        args = first.args[0]
        self.assertEqual(Path(args[0]).name, "claude")
        self.assertNotIn("--allowed-tools", args)
        self.assertNotIn("--add-dir", args)
        self.assertEqual(args.count("--tools"), 1)
        self.assertNotIn(BLOCK, " ".join(args))
        self.assertEqual(
            json.loads(first.kwargs["input"].removeprefix(conflicts.PROMPT)),
            [{"path": "../../CLAUDE.md", "conflicts": 1, "text": BLOCK}],
        )
        for flag in (
            "-p",
            "--restricted",
            "--safe-mode",
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--no-session-persistence",
        ):
            self.assertIn(flag, args)
        for option, expected in (
            ("--model", "opus"),
            ("--effort", "xhigh"),
            ("--tools", ""),
            ("--permission-mode", "dontAsk"),
            ("--output-format", "json"),
        ):
            self.assertEqual(args[args.index(option) + 1], expected)
        self.assertEqual(
            json.loads(args[args.index("--json-schema") + 1]), conflicts.SCHEMA
        )

    def test_one_resolution_per_block_preserves_other_text_and_line_endings(self):
        self.process.return_value = result(
            {"resolved": True, "replacements": ["one\n", "two\n"]}
        )
        text = "start\r\n" + BLOCK + "middle\r\n" + BLOCK + "end"
        self.assertEqual(
            self.claude.resolve({"a": text}), {"a": "start\r\none\nmiddle\r\ntwo\nend"}
        )

    def reason(self, files=None):
        with self.assertRaises(conflicts.ConflictError) as error:
            self.claude.resolve(files or {"a": BLOCK})
        return str(error.exception)

    def test_exhausting_the_shared_budget_starts_no_more_processes(self):
        self.claude.remaining = 0
        self.assertEqual(
            self.reason(),
            "Claude used up the 8 minutes that all pull requests of one re-run "
            "share. Re-run later, or merge the base branch manually.",
        )
        self.process.assert_not_called()

    def test_files_above_the_input_limit_of_the_cli_start_no_process(self):
        prompt = conflicts.PROMPT + json.dumps(
            [{"path": "a", "conflicts": 1, "text": BLOCK}]
        )
        self.process.return_value = result(
            {"resolved": True, "replacements": ["both\n"]}
        )
        with patch.object(conflicts, "CLAUDE_INPUT_LIMIT_BYTES", len(prompt) - 1):
            self.assertIn("too large for Claude to read", self.reason())
        self.process.assert_not_called()
        with patch.object(conflicts, "CLAUDE_INPUT_LIMIT_BYTES", len(prompt)):
            self.assertEqual(self.claude.resolve({"a": BLOCK}), {"a": "both\n"})

    def test_a_merge_that_is_too_large_gives_its_size(self):
        files = {
            "private/small": BLOCK + "x" * 400_000,
            "private/large": BLOCK * 2 + "x" * 2_000_000,
        }
        expected = (
            "The files with conflicts are too large for Claude to read (files: 2, "
            "conflicts: 3, total size: 2.4 MB, largest file: 2.0 MB). Merge the "
            "base branch manually."
        )
        self.claude.installed = True
        self.process.return_value = failure(
            result="Prompt is too long", terminal_reason="blocking_limit"
        )
        self.assertEqual(self.reason(files), expected)
        self.process.assert_called_once()
        with patch.object(conflicts, "CLAUDE_INPUT_LIMIT_BYTES", 2_000_000):
            self.assertEqual(self.reason(files), expected)
        self.process.assert_called_once()

    def test_a_failed_installation_is_told_apart_from_a_failed_run(self):
        for fault in (
            subprocess.CalledProcessError(1, "bash", stderr="private"),
            subprocess.TimeoutExpired("bash", 180, output="private"),
            FileNotFoundError("private"),
        ):
            self.process.side_effect = [fault]
            with self.subTest(fault=fault):
                reason = self.reason()
                self.assertIn("could not be installed", reason)
                self.assertNotIn("private", reason)
                self.assertFalse(self.claude.installed)

    def test_a_replacement_cannot_join_the_next_line(self):
        self.process.return_value = result(
            {"resolved": True, "replacements": ["joined"]}
        )
        with self.assertRaises(conflicts.ConflictError):
            self.claude.resolve({"a": BLOCK + "next line"})

    def test_missing_login_or_unsafe_input_starts_no_process(self):
        for text in ("no markers", BLOCK + "\0", BLOCK + "<<<<<<< nested\n"):
            with self.subTest(text=text), self.assertRaises(conflicts.ConflictError):
                self.claude.resolve({"a": text})
        del os.environ["CLAUDE_CODE_OAUTH_TOKEN"]
        self.assertIn("has no Claude login", self.reason())
        self.process.assert_not_called()

    def test_bad_or_uncertain_answers_do_not_leave_resolutions(self):
        self.claude.installed = True
        for answer in (
            None,
            {"resolved": False, "replacements": ["bad"]},
            {"resolved": True},
            {"resolved": True, "replacements": [None]},
            {"resolved": True, "replacements": []},
            {"resolved": True, "replacements": ["one", "two"]},
            {"resolved": True, "replacements": ["<<<<<<< conflict\n"]},
            {"resolved": True, "replacements": ["bad\0"]},
        ):
            self.process.return_value = result(answer)
            with (
                self.subTest(answer=answer),
                self.assertRaises(conflicts.ConflictError),
            ):
                self.claude.resolve({"a": BLOCK})

    def test_each_cli_failure_gives_its_reason_and_never_the_output(self):
        self.claude.installed = True
        answer = {"resolved": True, "replacements": ["private"]}
        for fault, expected in (
            (
                failure(api_error_status=401, result="private"),
                "refused the login of the merge-set bot (HTTP 401)",
            ),
            (
                failure(api_error_status=403, result="private"),
                "refused the login of the merge-set bot (HTTP 403)",
            ),
            (
                failure(api_error_status=429, result="private"),
                "reached its usage limit (HTTP 429)",
            ),
            (
                failure(api_error_status=529, result="private"),
                "service is unavailable (HTTP 529)",
            ),
            (
                failure(
                    api_error_status=404, result="private", terminal_reason="api_error"
                ),
                "(exit code 1, HTTP 404, reason `api_error`)",
            ),
            (
                failure(returncode=0, result="private", terminal_reason="private text"),
                "(exit code 0)",
            ),
            (failure("private", returncode=137), "(exit code 137)"),
            (subprocess.CompletedProcess([], 0, "private", ""), "(exit code 0)"),
            (subprocess.CompletedProcess([], 0, '["private"]', ""), "(exit code 0)"),
            (
                result(answer, "Unknown --effort value private"),
                "does not know the effort `xhigh`",
            ),
            (
                subprocess.TimeoutExpired("claude", 20, output="private"),
                "used up the 8 minutes",
            ),
            (OSError("private"), "did not run to its end"),
            (
                UnicodeDecodeError("utf-8", b"private", 0, 1, "private"),
                "did not run to its end",
            ),
        ):
            self.process.side_effect = [fault]
            with self.subTest(fault=fault):
                reason = self.reason()
                self.assertIn(expected, reason)
                self.assertNotIn("private", reason)
