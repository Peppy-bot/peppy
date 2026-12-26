"""Draws the clips and the pictures of the OpenArm: `pixi run arm-media <folder>`.

They come from the 3D scene of https://peppy.bot, so the video shows the arm
that the landing page shows. `<folder>` is a checkout of the repository of
that page. The command writes `assets/openarm/`, which the repository holds: a
build of the video does not draw the arm again.
"""

import argparse
from contextlib import contextmanager
from dataclasses import asdict, dataclass
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
from typing import Iterator

from tools import hyperframes, paths, pins, project
from tools.composition_page import served

PAGE = Path(__file__).with_name("arm_page.html")
SCRIPT = Path(__file__).with_name("arm_frames.mjs")
# The deck under the arm, and the licence of the model.
COPIED_FILES = ("deck.svg", "LICENSE-OpenArm.txt")
# The clips have the frame rate of the video, and two pixels or more across
# each pixel of the largest size at which a composition shows the arm.
FRAMES_PER_SECOND = 60
WIDTH = 1600
# The angle from which the landing page shows the arm, in degrees.
HOME_ANGLE = 320.0
CLEAR_SECONDS = 6
TURN_SECONDS = 2.6
# The turn stays away from 390 degrees, where the flat metal of the cart
# reflects a light of the scene and is white.
TURN_DEGREES = 45.0


@dataclass(frozen=True)
class Shot:
    file: str
    task: str
    seconds: float
    angle: float = HOME_ANGLE
    width: int = WIDTH


def clear_clip() -> list[Shot]:
    """The arm clears the table."""
    return [
        Shot(f"clear_{frame:03}.png", "clear", frame / FRAMES_PER_SECOND)
        for frame in range(CLEAR_SECONDS * FRAMES_PER_SECOND + 1)
    ]


def turn_clip() -> list[Shot]:
    """The arm turns to the angle of the landing page, and comes to rest."""
    frames = round(TURN_SECONDS * FRAMES_PER_SECOND)
    return [
        Shot(f"turn_{frame:03}.png", "clear", 0.0, HOME_ANGLE + TURN_DEGREES * (1 - frame / frames) ** 3)
        for frame in range(frames + 1)
    ]


CLIPS = {"clear": clear_clip(), "turn": turn_clip()}
STILLS = {
    "table_full": Shot("table_full.png", "clear", 0.0),
    "table_clear": Shot("table_clear.png", "clear", float(CLEAR_SECONDS)),
}


def main() -> None:
    parser = argparse.ArgumentParser(description="Draw the clips and the pictures of the OpenArm.")
    parser.add_argument("landing_page", type=Path, help="a checkout of the repository of https://peppy.bot")
    landing_page = parser.parse_args().landing_page.resolve()
    pictures = landing_page / "src" / "img" / "openarm"
    if not pictures.is_dir():
        raise SystemExit(f"{landing_page} does not hold src/img/openarm.")

    destination = paths.ASSETS / "openarm"
    destination.mkdir(exist_ok=True)
    for name in COPIED_FILES:
        shutil.copyfile(pictures / name, destination / name)
    with tempfile.TemporaryDirectory() as folder:
        _draw([shot for clip in CLIPS.values() for shot in clip] + list(STILLS.values()), landing_page, Path(folder))
        for name in CLIPS:
            _encode(
                ["-framerate", str(FRAMES_PER_SECOND), "-i", f"{folder}/{name}_%03d.png"],
                ["-c:v", "libvpx-vp9", "-pix_fmt", "yuva420p", "-crf", "36", "-b:v", "0", "-g", "30", "-row-mt", "1"],
                destination / f"{name}.webm",
            )
        for name, shot in STILLS.items():
            _encode(
                ["-i", f"{folder}/{shot.file}"], ["-c:v", "libwebp", "-quality", "88"], destination / f"{name}.webp"
            )


@contextmanager
def _scene_address(landing_page: Path) -> Iterator[str]:
    """Serve the page of the scene with the landing page and three.js beside it, and give its address."""
    with tempfile.TemporaryDirectory() as name:
        folder = Path(name)
        shutil.copyfile(PAGE, folder / PAGE.name)
        (folder / "landing-page").symlink_to(landing_page)
        (folder / "three").symlink_to(paths.NODE_MODULES / "three")
        with served(folder) as address:
            yield f"{address}/{PAGE.name}"


def _draw(shots: list[Shot], landing_page: Path, folder: Path) -> None:
    _, pinned, _ = project.read_project()
    with _scene_address(landing_page) as address:
        subprocess.run(
            ["node", str(SCRIPT), str(pins.ensure_chrome(pinned)), address, str(folder)],
            input=json.dumps([asdict(shot) for shot in shots]),
            env=hyperframes.headless_environment(),
            check=True,
            text=True,
        )


def _encode(source: list[str], codec: list[str], destination: Path) -> None:
    subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", *source, *codec, str(destination)], check=True)
    print(f"{destination.relative_to(paths.PROJECT_ROOT)}: {destination.stat().st_size / 1024:.0f} KiB")


if __name__ == "__main__":
    main()
