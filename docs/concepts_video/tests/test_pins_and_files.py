"""The pinned files that the build gets, and the lint findings that are faults."""

import hashlib
import json
from pathlib import Path
import platform
import re
import subprocess
import sys

import pytest

from tools import files, hyperframes, paths
from tools.pins import WrongChrome, ensure_chrome, read_pins, voice_tools_identity

SHA256 = re.compile(r"^[0-9a-f]{64}$")


def test_the_pins_give_a_version_of_chrome_and_a_hash_for_each_file() -> None:
    pins = read_pins(paths.PINS)

    assert re.fullmatch(r"\d+\.\d+\.\d+\.\d+", pins.chrome_version)
    assert len(pins.voice_model_files) == 2
    assert all(SHA256.match(file.sha256) and file.url.startswith("https://") for file in pins.voice_model_files)


def test_a_person_can_name_the_chrome_that_renders_on_arm64(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    chrome = tmp_path / "chrome"
    monkeypatch.setattr(platform, "machine", lambda: "aarch64")
    monkeypatch.setenv("HYPERFRAMES_BROWSER_PATH", str(chrome))

    with pytest.raises(WrongChrome, match="which does not exist"):
        ensure_chrome(read_pins(paths.PINS))

    chrome.touch()
    assert ensure_chrome(read_pins(paths.PINS)) == chrome
    assert f"No Chrome is pinned for Linux on arm64: this run uses {chrome}" in capsys.readouterr().out


@pytest.mark.parametrize("version", ["1.2.3.4", None])
def test_only_the_pinned_chrome_renders_on_x86_64(
    version: str | None, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """HyperFrames gives the Chrome that the variable names, with its version."""
    pinned = read_pins(paths.PINS)
    chrome = tmp_path / "chrome"
    chrome.write_text(f"#!/bin/sh\necho Chrome {version or pinned.chrome_version}\n", encoding="utf-8")
    chrome.chmod(0o755)
    monkeypatch.setattr(platform, "machine", lambda: "x86_64")
    monkeypatch.setenv("HYPERFRAMES_BROWSER_PATH", str(chrome))
    monkeypatch.setattr(hyperframes, "run", lambda arguments: None)
    monkeypatch.setattr(hyperframes, "output_of", lambda arguments: f"{chrome}\n")

    if version is None:
        assert ensure_chrome(pinned) == chrome
        return
    with pytest.raises(WrongChrome, match=r"renders with `Chrome 1\.2\.3\.4`"):
        ensure_chrome(pinned)


def test_the_identity_of_the_voice_tools_names_the_model_files_and_the_packages() -> None:
    pins = read_pins(paths.PINS)

    identity = json.loads(voice_tools_identity(pins))

    assert identity["model_files"] == {file.cache_path: file.sha256 for file in pins.voice_model_files}
    assert set(identity["packages"]) == {"kokoro-onnx", "onnxruntime"}
    assert voice_tools_identity(pins) == voice_tools_identity(pins)


def test_a_download_writes_the_file_with_the_recorded_hash(tmp_path: Path) -> None:
    source = tmp_path / "source.bin"
    source.write_bytes(b"the content")

    files.download(source.as_uri(), tmp_path / "cache" / "file.bin", hashlib.sha256(b"the content").hexdigest())

    assert (tmp_path / "cache" / "file.bin").read_bytes() == b"the content"


def test_a_download_refuses_content_with_another_hash_and_leaves_no_file(tmp_path: Path) -> None:
    source = tmp_path / "source.bin"
    source.write_bytes(b"other content")

    with pytest.raises(files.WrongContent):
        files.download(source.as_uri(), tmp_path / "cache" / "file.bin", hashlib.sha256(b"the content").hexdigest())

    assert list((tmp_path / "cache").iterdir()) == []


def finding(code: str, severity: str) -> dict:
    return {"code": code, "severity": severity, "file": "index.html", "message": "A message."}


def test_each_error_and_each_warning_of_the_lint_is_a_fault() -> None:
    findings = [finding("clip_ends_past_root_duration", "warning"), finding("media_missing_id", "error"), finding("a_hint", "info")]

    assert hyperframes.lint_faults(findings, media_are_present=True) == findings[:2]


def test_an_absent_media_file_is_a_fault_only_when_the_media_are_present() -> None:
    findings = [finding("audio_src_not_found", "error"), finding("video_src_not_found", "error")]

    assert hyperframes.lint_faults(findings, media_are_present=True) == findings
    assert hyperframes.lint_faults(findings, media_are_present=False) == []


def test_a_run_of_the_lint_that_gives_no_findings_fails_with_what_it_said() -> None:
    def run(output: str, error: str = "") -> subprocess.CompletedProcess[str]:
        return subprocess.CompletedProcess(["hyperframes", "lint"], 1, stdout=output, stderr=error)

    assert hyperframes.findings_of(run('{"findings": []}')) == []
    with pytest.raises(hyperframes.LintFailed, match="exit code 1: no such folder"):
        hyperframes.findings_of(run("", "no such folder"))


def test_the_number_of_lines_of_a_compiled_composition_is_not_a_fault() -> None:
    findings = [finding("composition_file_too_large", "warning"), finding("clip_ends_past_root_duration", "warning")]

    assert hyperframes.lint_faults(findings, media_are_present=True) == findings[1:]


def test_hyperframes_gets_the_path_of_the_ffmpeg_of_the_pixi_environment() -> None:
    environment = hyperframes.environment()

    pixi_programs = Path(sys.executable).parent
    assert environment["HYPERFRAMES_FFMPEG_PATH"] == str(pixi_programs / "ffmpeg")
    assert environment["HYPERFRAMES_FFPROBE_PATH"] == str(pixi_programs / "ffprobe")
    assert environment["HYPERFRAMES_PYTHON"] == sys.executable


def test_an_environment_with_no_ffmpeg_is_refused(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(sys, "executable", str(tmp_path / "python"))

    with pytest.raises(hyperframes.MissingProgram, match="has no `ffmpeg`"):
        hyperframes.environment()


def test_the_headless_environment_omits_display_and_vulkan_driver_variables(monkeypatch: pytest.MonkeyPatch) -> None:
    for name in hyperframes.HEADLESS_OMITTED_VARIABLES:
        monkeypatch.setenv(name, "set-by-host")
    monkeypatch.setenv("CONCEPTS_VIDEO_TEST_KEEP", "kept")

    headless = hyperframes.headless_environment()
    run_env = hyperframes.environment()

    for name in hyperframes.HEADLESS_OMITTED_VARIABLES:
        assert name not in headless
        assert name not in run_env
    assert headless["CONCEPTS_VIDEO_TEST_KEEP"] == "kept"
    assert run_env["CONCEPTS_VIDEO_TEST_KEEP"] == "kept"
