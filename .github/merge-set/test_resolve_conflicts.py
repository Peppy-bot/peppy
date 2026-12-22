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
        self.assertTrue(first.kwargs["check"])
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

    def test_exhausting_the_shared_budget_starts_no_more_processes(self):
        self.claude.remaining = 0
        with self.assertRaises(conflicts.ConflictError):
            self.claude.resolve({"a": BLOCK})
        self.process.assert_not_called()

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
        with self.assertRaises(conflicts.ConflictError):
            self.claude.resolve({"a": BLOCK})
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

    def test_cli_failures_never_echo_the_output(self):
        self.claude.installed = True
        answer = {"resolved": True, "replacements": ["private"]}
        for failure in (
            subprocess.CalledProcessError(1, "claude", stderr="private"),
            subprocess.TimeoutExpired("claude", 20, output="private"),
            subprocess.CompletedProcess([], 0, "private", ""),
            subprocess.CompletedProcess(
                [], 0, '{"is_error":true,"result":"private"}', ""
            ),
            result(answer, "Unknown --effort value private"),
        ):
            self.process.side_effect = [failure]
            with (
                self.subTest(failure=failure),
                self.assertRaises(conflicts.ConflictError) as err,
            ):
                self.claude.resolve({"a": BLOCK})
            self.assertNotIn("private", str(err.exception))
