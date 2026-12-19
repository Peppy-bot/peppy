"""Tests for the test-input detection.

The detection decides which suites a pull request runs, so a defect here is
wasted compute at best and a silently skipped suite at worst. These cases run
against this repository's real manifests: what they assert is what the
selection has to do about the layout, never a second copy of the layout. The
cases of the change set run git in a scratch repository instead, because what
they hold is how the detection reads what git prints. The changes job of
tests.yml runs them before it trusts what the detection says.
"""

import contextlib
import io
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import detect


def select(*files):
    """The selection for a change set naming `files`."""
    return detect.select(list(files))


def cargo_packages(selection):
    """The peppy-shared packages a selection names, without the `-p` flags."""
    return [word for word in selection["peppy_shared_packages"].split() if word != "-p"]


def selected(selection):
    """Every output of a selection that names something to run."""
    return {
        gate: value for gate, value in selection.items() if value not in ("", "false")
    }


def declared_outputs():
    """The output names action.yml declares, read without a yaml parser.

    The changes job runs these cases with the system python3 and nothing
    installed, so this walks the indentation rather than importing PyYAML.
    """
    path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "action.yml")
    with open(path) as handle:
        lines = handle.readlines()
    names, inside = [], False
    for line in lines:
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        if not line[0].isspace():
            inside = line.startswith("outputs:")
            continue
        if inside and line.startswith("  ") and not line.startswith("   "):
            key = line.strip()
            if key.endswith(":"):
                names.append(key[:-1])
    return names


def peppy_shared_directories():
    """Directory of every package of the peppy-shared workspace, by name."""
    manifest = os.path.join(detect.ROOT, detect.PEPPY_SHARED, "Cargo.toml")
    directories, _, manifests = detect.crate_graph([manifest])
    return {
        name: directories[package]
        for name, package in manifests.items()
        if directories[package].startswith(detect.PEPPY_SHARED + "/")
    }


def workspace_member_directories(members):
    """Directory of every named package of the peppy workspace, by name."""
    directories, _, manifests = detect.crate_graph(
        [os.path.join(detect.ROOT, "Cargo.toml")]
    )
    return {name: directories[manifests[name]] for name in members}


class Detection(unittest.TestCase):
    def assert_every_peppy_shared_package_runs(self, selection):
        """The whole workspace selected: every cargo package by name, and
        peppylib-py through the gate of its own."""
        self.assertEqual(selection["peppy_shared_peppylib_py"], "true")
        self.assertEqual(
            sorted(cargo_packages(selection)),
            sorted(
                name
                for name in peppy_shared_directories()
                if name != detect.PEPPYLIB_PY
            ),
        )

    def test_a_change_outside_every_suite_runs_nothing(self):
        self.assertEqual(selected(select("Readme.md")), {})

    def test_every_peppy_shared_package_is_selected_by_its_own_change(self):
        for name, directory in peppy_shared_directories().items():
            with self.subTest(package=name):
                selection = select(directory + "/src/lib.rs")
                if name == detect.PEPPYLIB_PY:
                    self.assertEqual(selection["peppy_shared_peppylib_py"], "true")
                    self.assertEqual(cargo_packages(selection), [])
                else:
                    self.assertIn(name, cargo_packages(selection))

    def test_a_package_is_selected_by_a_change_to_what_it_depends_on(self):
        # peppylib-rs takes peppy-messaging-interface by path, so a change to
        # the latter has to run the former's suite too.
        selection = select(
            f"{detect.PEPPY_SHARED}/peppy-messaging-interface/src/lib.rs"
        )
        self.assertIn("peppylib-rs", cargo_packages(selection))

    def test_the_peppy_workspace_cannot_reach_the_sealed_tree(self):
        selection = select(
            "Cargo.toml",
            "Cargo.lock",
            ".cargo/config.toml",
            "crates/daemon-internal/src/lib.rs",
        )
        self.assertEqual(selection["peppy_shared_packages"], "")
        self.assertEqual(selection["peppy_shared_peppylib_py"], "false")

    def test_the_sealed_tree_reaches_the_peppy_workspace(self):
        # The peppy crates take the tree by path, so a change to one of its
        # packages has to run the suites of crates/ that compile it.
        selection = select(
            f"{detect.PEPPY_SHARED}/peppy-messaging-interface/src/lib.rs"
        )
        self.assertEqual(selection["container_e2e"], "true")

    def test_the_workspace_lockfile_selects_every_package_of_it(self):
        self.assert_every_peppy_shared_package_runs(
            select(detect.PEPPY_SHARED + "/Cargo.lock")
        )

    def test_the_ci_plumbing_runs_the_suites_that_use_it(self):
        # The install tests start for install.sh alone. The docs site runs
        # in the Playwright image independently of the Rust environment.
        suites = detect.select_everything().keys() - {detect.INSTALL_SCRIPT_SUITE}
        for path, expected in (
            (".github/workflows/tests.yml", suites),
            (".github/actions/rust-build-env/action.yml", suites - {"docs_site"}),
        ):
            with self.subTest(path=path):
                selection = select(path)
                self.assert_every_peppy_shared_package_runs(selection)
                self.assertEqual(selected(selection).keys(), expected)

    def test_a_change_to_the_cargo_plumbing_runs_the_cargo_suites(self):
        # The release scripts load honez_source.py for the honez commit of a
        # release, so it runs their mocked half too.
        for path, scripts in (
            (".github/actions/cargo-cache/action.yml", "false"),
            (".github/actions/sticky-disk-report/report.py", "false"),
            (".github/actions/cargo-suite/action.yml", "false"),
            (".github/actions/honez-source/honez_source.py", "true"),
            (".github/actions/honez-source/apply/action.yml", "false"),
        ):
            with self.subTest(path=path):
                selection = select(path)
                self.assert_every_peppy_shared_package_runs(selection)
                self.assertEqual(selection["workspace"], "true")
                self.assertEqual(selection["container_e2e"], "true")
                self.assertEqual(selection["multi_daemon_e2e"], "true")
                self.assertEqual(selection["docs_integration"], "true")
                self.assertEqual(selection["cross_check"], "true")
                self.assertEqual(selection["lint"], "true")
                self.assertEqual(selection["scripts"], scripts)
                self.assertEqual(selection["install_script"], "false")

    def test_the_detection_and_the_release_plumbing_gate_no_suite(self):
        # The detection decides what runs, never how a suite runs, and the
        # changes job tests it before trusting it; release-host-env is the
        # release workflow's.
        for path in (
            ".github/actions/changed-test-inputs/detect.py",
            ".github/actions/changed-test-inputs/test_detect.py",
            ".github/actions/changed-test-inputs/action.yml",
            ".github/actions/release-host-env/action.yml",
        ):
            with self.subTest(path=path):
                self.assertEqual(selected(select(path)), {})

    def test_the_hub_ci_action_gates_no_suite(self):
        # The hubs' CI runs it, and no job of tests.yml does; the changes job
        # runs its cases on every change.
        for path in (
            ".github/actions/hub-ci-peppy/action.yml",
            ".github/actions/hub-ci-peppy/test_resolve.py",
        ):
            with self.subTest(path=path):
                self.assertEqual(selected(select(path)), {})

    def test_the_hub_ci_resolution_runs_the_mocked_release_scripts(self):
        # The release scripts load resolve.py for their model of the hubs.
        self.assertEqual(
            selected(select(".github/actions/hub-ci-peppy/resolve.py")),
            {"scripts": "true"},
        )

    def test_the_merge_set_bot_runs_the_mocked_release_scripts(self):
        # The release scripts load honez_source.py, which imports merge_set.py.
        self.assertEqual(
            selected(select(".github/merge-set/merge_set.py")),
            {"scripts": "true"},
        )

    def test_the_tasks_of_the_concepts_video_run_the_mocked_release_scripts(self):
        # The docs gate of a release runs tasks of the video project by name,
        # and a test of the release scripts holds those names to its manifest.
        self.assertEqual(
            selected(select("docs/concepts_video/pixi.toml")),
            {"scripts": "true", "concepts_video": "true"},
        )

    def test_the_workspace_manifests_run_the_suites_of_crates_alone(self):
        for path in ("Cargo.toml", "Cargo.lock", ".cargo/config.toml"):
            with self.subTest(path=path):
                self.assertEqual(
                    selected(select(path)).keys(),
                    {detect.WORKSPACE_SUITE, detect.LINT_SUITE, *detect.SUITES},
                )

    def test_the_lint_runs_for_every_crate_of_the_two_workspaces(self):
        directories, _, _ = detect.crate_graph(
            [
                os.path.join(detect.ROOT, "Cargo.toml"),
                os.path.join(detect.ROOT, detect.PEPPY_SHARED, "Cargo.toml"),
            ]
        )
        crates = set(directories.values())
        # A member that the workspace suite does not build, and a crate of
        # the sealed tree.
        self.assertIn("docs/tests/integration", crates)
        self.assertIn(detect.PEPPY_SHARED + "/peppylib-py", crates)
        for directory in sorted(crates):
            with self.subTest(crate=directory):
                self.assertEqual(select(directory + "/src/lib.rs")["lint"], "true")

    def test_the_lint_runs_for_what_decides_the_lints(self):
        for path in (
            "clippy.toml",
            detect.PEPPY_SHARED + "/clippy.toml",
            detect.PEPPY_SHARED + "/Cargo.toml",
            detect.PEPPY_SHARED + "/Cargo.lock",
            ".github/actions/cargo-lint/action.yml",
        ):
            with self.subTest(path=path):
                self.assertEqual(select(path)["lint"], "true")

    def test_the_lint_stays_off_for_what_no_crate_compiles(self):
        for path in (
            "docs/src/content/docs/guides/quickstart.mdx",
            "scripts/install.sh",
            ".github/actions/hub-ci-peppy/resolve.py",
        ):
            with self.subTest(path=path):
                self.assertEqual(select(path)["lint"], "false")

    def test_the_workspace_suite_runs_for_every_default_member(self):
        root_manifest = os.path.join(detect.ROOT, "Cargo.toml")
        members = detect.workspace_default_members(root_manifest)
        self.assertIn("peppy", members)
        self.assertNotIn("docs-integration-tests", members)
        for name, directory in workspace_member_directories(members).items():
            with self.subTest(package=name):
                self.assertEqual(select(directory + "/src/lib.rs")["workspace"], "true")

    def test_the_workspace_suite_stays_off_for_what_no_member_compiles(self):
        for path in (
            "docs/src/content/docs/guides/quickstart.mdx",
            "docs/tests/integration/tests/rust_snippets.rs",
            "scripts/install.sh",
        ):
            with self.subTest(path=path):
                self.assertEqual(select(path)["workspace"], "false")

    def test_the_multi_daemon_suite_runs_for_the_launcher_it_drives(self):
        launchers = "docs/src/content/docs/guides/snippets/launchers"
        selection = select(launchers + "/split_compute_manipulation.json5")
        self.assertEqual(selection["multi_daemon_e2e"], "true")
        self.assertEqual(selection["workspace"], "false")
        self.assertEqual(selection["cross_check"], "false")

    def test_the_peppy_binary_suites_run_for_what_the_binary_compiles(self):
        # Both build the `peppy` package, which reaches the sealed tree.
        for path in (
            "crates/daemon-internal/src/lib.rs",
            f"{detect.PEPPY_SHARED}/peppy-messaging-interface/src/lib.rs",
        ):
            with self.subTest(path=path):
                selection = select(path)
                self.assertEqual(selection["multi_daemon_e2e"], "true")
                self.assertEqual(selection["cross_check"], "true")

    def test_the_mocked_release_scripts_run_for_any_change_under_scripts(self):
        # The cheap half costs about a second, so it is gated on the whole
        # tree and nothing about a change has to be understood to run it.
        for path in (
            "scripts/functions/docs.py",
            "scripts/functions/release_notes.py",
            "scripts/tests/test_github.py",
            "scripts/install.sh",
        ):
            with self.subTest(path=path):
                self.assertEqual(select(path)["scripts"], "true")

    def test_the_docs_site_excludes_the_video_and_rust_projects(self):
        for path in (
            "docs/package-lock.json",
            "docs/astro.config.mjs",
            "docs/src/content/docs/quickstart.mdx",
            "docs/src/content/docs/guides/snippets/python/standalone/params.json",
            "docs/tests/browser/visual.spec.ts",
        ):
            with self.subTest(path=path):
                self.assertEqual(select(path)["docs_site"], "true")

        video = "docs/concepts_video/transcript.toml"
        integration = "docs/tests/integration/tests/rust_snippets.rs"
        separate_projects = select(video, integration)
        self.assertEqual(separate_projects["docs_site"], "false")
        self.assertEqual(separate_projects["concepts_video"], "true")
        self.assertEqual(separate_projects["docs_integration"], "true")
        self.assertEqual(
            select(video, integration, "docs/README.md")["docs_site"], "true"
        )

    def test_the_concepts_video_checks_run_for_the_video_project(self):
        for path in (
            "docs/concepts_video/transcript.toml",
            "docs/concepts_video/upload.json",
            "docs/concepts_video/compositions/opening.html.j2",
            "docs/concepts_video/pixi.lock",
        ):
            with self.subTest(path=path):
                self.assertEqual(select(path)["concepts_video"], "true")

    def test_the_concepts_video_checks_do_not_run_for_the_docs_site(self):
        # The docs gate of a release holds the transcript of the video to the
        # docs content, so a change of a docs page starts no check of the
        # video.
        for path in (
            "docs/src/content/docs/reference/concepts.mdx",
            "docs/src/content/docs/quickstart.mdx",
            "docs/src/content/docs/guides/snippets/python/standalone/params.json",
            "docs/astro.config.mjs",
            "docs/src/components/YouTubeEmbed.astro",
            "docs/src/content/releases/v0.36.4.html",
            "scripts/install.sh",
        ):
            with self.subTest(path=path):
                self.assertEqual(select(path)["concepts_video"], "false")

    def test_the_install_tests_run_for_install_sh(self):
        self.assertEqual(select("scripts/install.sh")["install_script"], "true")
        self.assertEqual(
            select("Readme.md", "scripts/install.sh")["install_script"], "true"
        )

    def test_the_install_tests_stay_off_for_every_other_file(self):
        # What drives install.sh, what builds the archive that it installs and
        # the workflows that run the tests: the release runs the install
        # tests before it publishes, and that run is the first install test of
        # a change to one of these.
        for path in (
            "scripts/build_release.sh",
            "scripts/run_installer.sh",
            "scripts/run_tests.sh",
            "scripts/tests/conftest.py",
            "scripts/tests/install_helpers.py",
            "scripts/tests/raspberry_pi_os.py",
            "scripts/tests/test_install.py",
            "scripts/tests/test_install_in_docker.py",
            "scripts/tests/test_install_raspberry_pi.py",
            "scripts/functions/build.py",
            "scripts/functions/build_release.py",
            "scripts/functions/verify_release.py",
            "scripts/functions/parallel_release.py",
            "scripts/pixi.toml",
            "scripts/pixi.lock",
        ):
            with self.subTest(path=path):
                selection = select(path)
                self.assertEqual(selection["install_script"], "false")
                self.assertEqual(selection["scripts"], "true")
        for path in (
            ".github/actions/install-test/action.yml",
            ".github/workflows/install-tests.yml",
            ".github/workflows/parallel-release.yml",
            "crates/peppy/src/main.rs",
            "Cargo.lock",
        ):
            with self.subTest(path=path):
                self.assertEqual(select(path)["install_script"], "false")

    def test_an_unknowable_change_set_runs_everything(self):
        selection = detect.select_everything()
        self.assertEqual(
            selection["peppy_shared_packages"],
            "--workspace --exclude " + detect.PEPPYLIB_PY,
        )
        self.assertEqual(selected(selection).keys(), selection.keys())

    def test_falling_open_emits_the_same_outputs_as_detecting(self):
        # An output the fail-open path forgot would read as the empty string
        # in the workflow, which is how a skipped job is spelled: the path
        # that exists to run everything would skip a suite instead.
        self.assertEqual(
            set(detect.select_everything()),
            set(select("Readme.md")),
        )

    def test_every_output_the_workflow_reads_is_emitted(self):
        # The gates tests.yml reads through the changes job's outputs. An
        # output that stops being emitted silently skips a suite, because an
        # unset output is the empty string.
        emitted = set(select("Readme.md"))
        for gates in detect.JOBS.values():
            self.assertLessEqual(set(gates), emitted)

    def test_the_action_declares_every_output_the_detection_emits(self):
        # A composite action forwards only what it declares. An output the
        # detection emits and action.yml does not reaches the workflow as the
        # empty string, which is how a skipped job is spelled, so the suite is
        # silently gated off and nothing anywhere is red.
        self.assertEqual(sorted(declared_outputs()), sorted(select("Readme.md")))


class ChangedFiles(unittest.TestCase):
    """The change set of a scratch repository whose base commit holds one
    fixture. git reads no configuration of the host, whose settings would
    change what `git diff` prints."""

    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.repository = Path(scratch.name)
        hermetic_git = mock.patch.dict(
            os.environ, {"GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"}
        )
        hermetic_git.start()
        self.addCleanup(hermetic_git.stop)
        self.git("init", "--quiet", "--initial-branch=main")
        self.commit_new_file("crates/a/fixture.json")
        self.base = self.git("rev-parse", "HEAD").strip()

    def git(self, *arguments):
        return subprocess.run(
            [
                "git",
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                *arguments,
            ],
            cwd=self.repository,
            check=True,
            capture_output=True,
            text=True,
        ).stdout

    def commit_new_file(self, relative):
        path = self.repository / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("{}\n")
        self.git("add", relative)
        self.git("commit", "--quiet", "--message", f"Add {relative}")

    def changed_files(self):
        with contextlib.chdir(self.repository):
            return detect.changed_files(self.base)

    def test_a_moved_file_counts_at_both_of_its_paths(self):
        # The suite that read the file at its old path lost an input.
        (self.repository / "docs").mkdir()
        self.git("mv", "crates/a/fixture.json", "docs/fixture.json")
        self.git("commit", "--quiet", "--message", "Move the fixture")
        self.assertEqual(
            sorted(self.changed_files()),
            ["crates/a/fixture.json", "docs/fixture.json"],
        )

    def test_a_path_git_would_quote_is_read_as_it_is(self):
        # git quotes a path with a byte outside printable ASCII, and the
        # quoted form matches no glob and no crate directory.
        self.commit_new_file("docs/café.md")
        self.assertEqual(self.changed_files(), ["docs/café.md"])


class FilesTheRunChanges(unittest.TestCase):
    """The files that the run itself changes before it builds: the lockfiles
    that the honez-source/apply action rewrites when the run builds with
    honez's branch of a set."""

    LOCKFILES = "Cargo.lock peppy-shared/Cargo.lock"

    def test_they_join_the_files_of_the_diff(self):
        self.assertEqual(
            detect.with_files_the_run_changes(["docs/index.md"], self.LOCKFILES),
            ["docs/index.md", "Cargo.lock", "peppy-shared/Cargo.lock"],
        )

    def test_a_file_of_the_diff_counts_once(self):
        self.assertEqual(
            detect.with_files_the_run_changes(["Cargo.lock"], self.LOCKFILES),
            ["Cargo.lock", "peppy-shared/Cargo.lock"],
        )

    def test_a_run_that_changes_no_file_keeps_the_diff(self):
        self.assertEqual(
            detect.with_files_the_run_changes(["docs/index.md"], ""),
            ["docs/index.md"],
        )

    def test_an_unknowable_diff_stays_unknowable(self):
        # Every suite then runs.
        self.assertIsNone(detect.with_files_the_run_changes(None, self.LOCKFILES))

    def test_the_lockfiles_run_every_suite_that_builds_from_them(self):
        # A pull request that changes the docs alone, in a set with a change
        # of honez, still builds and tests peppy with that honez.
        docs_alone = select("docs/src/content/docs/index.mdx")
        self.assertEqual(docs_alone[detect.WORKSPACE_SUITE], "false")
        selection = detect.select(
            detect.with_files_the_run_changes(
                ["docs/src/content/docs/index.mdx"], self.LOCKFILES
            )
        )
        for suite in (detect.WORKSPACE_SUITE, detect.LINT_SUITE, *detect.SUITES):
            with self.subTest(suite=suite):
                self.assertEqual(selection[suite], "true")
        self.assertEqual(selection["peppy_shared_peppylib_py"], "true")
        self.assertTrue(selection["peppy_shared_packages"])
        self.assertEqual(selection[detect.INSTALL_SCRIPT_SUITE], "false")

    def test_the_action_gives_the_script_the_files(self):
        action = (Path(detect.__file__).parent / "action.yml").read_text()
        self.assertIn("INPUT_ALSO_CHANGED: ${{ inputs.also-changed }}", action)

    def test_the_run_reads_the_files_from_its_environment(self):
        selections = []
        with (
            mock.patch.dict(
                os.environ,
                {"INPUT_BASE": "b" * 40, "INPUT_ALSO_CHANGED": self.LOCKFILES},
            ),
            mock.patch.dict(os.environ, clear=False) as environment,
            mock.patch.object(detect, "changed_files", return_value=["README.md"]),
            mock.patch.object(
                detect,
                "select",
                side_effect=lambda files: selections.append(files) or {},
            ),
            mock.patch.object(detect, "report"),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            environment.pop("GITHUB_OUTPUT", None)
            detect.main()
        self.assertEqual(
            selections, [["README.md", "Cargo.lock", "peppy-shared/Cargo.lock"]]
        )


class Report(unittest.TestCase):
    """What the detection tells the workflow and the reader of its run."""

    def run_in_step(self, function, *arguments, **environment):
        """Run `function` as the step does, with scratch files for the step
        summary and the outputs. Returns what it wrote to each, and to
        stdout."""
        with tempfile.TemporaryDirectory() as scratch:
            summary = Path(scratch) / "summary.md"
            outputs = Path(scratch) / "outputs"
            summary.touch()
            outputs.touch()
            environment = {
                "GITHUB_STEP_SUMMARY": str(summary),
                "GITHUB_OUTPUT": str(outputs),
                **environment,
            }
            stdout = io.StringIO()
            with (
                mock.patch.dict(os.environ, environment),
                contextlib.redirect_stdout(stdout),
            ):
                function(*arguments)
            return summary.read_text(), outputs.read_text(), stdout.getvalue()

    def test_the_summary_names_what_each_job_runs_and_why_one_is_skipped(self):
        selection = {
            output: "false" for outputs in detect.JOBS.values() for output in outputs
        }
        selection["workspace"] = "true"
        selection["peppy_shared_packages"] = "-p json5-pretty"
        summary, _, stdout = self.run_in_step(
            detect.report, selection, "0123456789abcdef"
        )
        self.assertIn("Measured against the diff vs `0123456789ab`.\n", summary)
        self.assertIn("- **workspace-tests** runs\n", summary)
        self.assertIn("- **peppy-shared** runs: `-p json5-pretty`\n", summary)
        self.assertIn(
            "- **container-e2e** is skipped: nothing it builds from or reads changed\n",
            summary,
        )
        self.assertIn(
            '::notice::Skipped "container-e2e": none of the files it builds from '
            "or reads changed vs 0123456789ab\n",
            stdout,
        )
        self.assertNotIn('Skipped "workspace-tests"', stdout)

    def test_an_unknowable_change_set_writes_every_output_selected(self):
        _, outputs, stdout = self.run_in_step(detect.main, INPUT_BASE="")
        self.assertIn("running every suite", stdout)
        self.assertEqual(len(outputs.splitlines()), len(detect.select_everything()))
        self.assertIn("workspace=true\n", outputs)
        self.assertIn(
            "peppy_shared_packages=--workspace --exclude peppylib-py\n", outputs
        )


if __name__ == "__main__":
    unittest.main()
