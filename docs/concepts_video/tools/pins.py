"""The pinned tools and files that the build gets by itself.

pixi.toml and package.json pin Node.js, FFmpeg, Python, HyperFrames, GSAP,
Puppeteer and three.js. pins.toml pins the Chrome that renders on x86_64 Linux and the
model of the voice. On Linux ARM64, where HyperFrames has no bundled Chrome
Headless Shell download, `ensure_chrome` uses `HYPERFRAMES_BROWSER_PATH` or a
local Chromium binary.
"""

from dataclasses import dataclass
from importlib import metadata
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tomllib

from tools import files, hyperframes, paths

# The Python packages that turn the model into a voice.
VOICE_PACKAGES = ("kokoro-onnx", "onnxruntime")
ARM64_MACHINES = frozenset({"aarch64", "arm64"})


class WrongChrome(Exception):
    """HyperFrames renders with another Chrome than the pinned one, or none is found."""


@dataclass(frozen=True)
class VoiceModelFile:
    # Below the cache of HyperFrames.
    cache_path: str
    url: str
    sha256: str


@dataclass(frozen=True)
class Pins:
    chrome_version: str
    voice_model_files: tuple[VoiceModelFile, ...]


def read_pins(path: Path) -> Pins:
    with path.open("rb") as file:
        document = tomllib.load(file)
    return Pins(
        chrome_version=document["chrome"]["version"],
        voice_model_files=tuple(
            VoiceModelFile(cache_path=entry["cache_path"], url=entry["url"], sha256=entry["sha256"])
            for entry in document["voice_model_file"]
        ),
    )


def voice_tools_identity(pins: Pins) -> str:
    """What makes the voice: the files of the model and the packages that run it.

    Two builds with the same identity give the same voice for the same text.
    """
    identity = {
        "model_files": {file.cache_path: file.sha256 for file in pins.voice_model_files},
        "packages": {package: metadata.version(package) for package in VOICE_PACKAGES},
    }
    return json.dumps(identity, sort_keys=True)


def ensure_voice_model(pins: Pins) -> None:
    """Get each file of the model that the cache does not hold with its hash."""
    for file in pins.voice_model_files:
        destination = paths.HYPERFRAMES_CACHE / file.cache_path
        if destination.is_file() and files.sha256_of(destination) == file.sha256:
            continue
        print(f"Getting {file.url}")
        files.download(file.url, destination, file.sha256)


def ensure_chrome(pins: Pins) -> Path:
    """Get the Chrome that renders and that the checks use.

    On Linux x86_64, it is the pinned Chrome of HyperFrames, and another one is
    refused. On Linux ARM64, where no Chrome is pinned, it is a Chromium of
    the machine, and the command says which one.
    """
    if platform.machine().lower() in ARM64_MACHINES:
        chrome = _arm64_chrome()
        print(f"No Chrome is pinned for Linux on arm64: this run uses {chrome}")
        return chrome

    hyperframes.run(["browser", "ensure"])
    chrome = Path(hyperframes.output_of(["browser", "path"]).strip().splitlines()[-1])
    reported = subprocess.run([str(chrome), "--version"], check=True, capture_output=True, text=True).stdout
    if pins.chrome_version not in reported.split():
        raise WrongChrome(
            f"HyperFrames renders with `{reported.strip()}`, and pins.toml pins Chrome {pins.chrome_version}"
        )
    return chrome


def chrome_environment(chrome: Path) -> dict[str, str]:
    """The variables that give HyperFrames the Chrome that renders."""
    return {"HYPERFRAMES_BROWSER_PATH": str(chrome), "PRODUCER_HEADLESS_SHELL_PATH": str(chrome)}


def _arm64_chrome() -> Path:
    """The Chromium that `HYPERFRAMES_BROWSER_PATH` names, else the one of Playwright, else the one of the machine."""
    named = os.environ.get("HYPERFRAMES_BROWSER_PATH")
    if named:
        chrome = Path(named)
        if not chrome.is_file():
            raise WrongChrome(f"HYPERFRAMES_BROWSER_PATH points to `{chrome}`, which does not exist")
        return chrome

    playwright_cache = Path.home() / ".cache" / "ms-playwright"
    if playwright_cache.is_dir():
        candidates = sorted(
            playwright_cache.glob("chromium_headless_shell-*/chrome-headless-shell-linux-arm64/chrome-headless-shell"),
            reverse=True,
        )
        for candidate in candidates:
            if candidate.is_file():
                return candidate
    for binary in ("chromium-browser", "chromium", "google-chrome"):
        found = shutil.which(binary)
        if found:
            return Path(found)
    raise WrongChrome(
        "No Chromium binary found on Linux ARM64. Install Chromium or set HYPERFRAMES_BROWSER_PATH."
    )
