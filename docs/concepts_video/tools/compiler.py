"""Compiles the compositions of the video into a HyperFrames project.

`compositions/` holds the composition of each segment, the composition of the
splash screen and the root composition, as Jinja templates. A composition
holds the layout and the animation, and no text of its own: each text comes
from the transcript as `screen.<key>`, and each time comes from the timeline as
`at.<sentence id>.start` and `at.<sentence id>.end`, in seconds from the
start of the segment. `acts` holds the acts of the video with their chapters,
and `act` is the act of the segment. `navigation` and `shelf` hold the content
of the bars at the top and at the bottom of the page. The compiled project has
these values as plain HTML, which HyperFrames checks and renders.
"""

from dataclasses import dataclass
from itertools import groupby
from pathlib import Path
import re
import shutil
from typing import Collection, Iterator, Mapping

import jinja2
from markupsafe import Markup, escape

from tools import markup, mix, music, paths
from tools.footage import FootageFile
from tools.timing import FRAMES_PER_SECOND, SegmentSlot, Timeline, nearest_frame
from tools.transcript import SPLASH_ID, Act, CodeBlock, ScreenText, Segment, Splash, Transcript, screen_leaves

ROOT_TEMPLATE = "index.html.j2"
TEMPLATE_SUFFIX = ".html.j2"
# The voice and the music of the video, in the compiled project. The
# repository does not hold them: the build makes them.
VOICE_TRACK = "assets/voice.wav"
MUSIC_TRACK = "assets/music.wav"
# The templates that a composition imports. They are not compositions.
SHARED_PREFIX = "_"
# The animation functions that each composition uses.
MOTION_SCRIPT = paths.COMPOSITIONS / "motion.js"
GSAP = paths.NODE_MODULES / "gsap" / "dist" / "gsap.min.js"

# The kinds of token that a code window gives a colour, for each language.
STRING_TOKEN = r"""(?P<string>b?"(?:\\.|[^"\\])*"|b?'(?:\\.|[^'\\])*')"""
NUMBER_TOKEN = r"(?P<number>\b\d+(?:\.\d+)?\b)"
CODE_TOKENS = {
    "python": re.compile(
        STRING_TOKEN
        + r"|(?P<keyword>\b(?:async|def|with|as|await|assert|return|import|from|if|else|for|in|not)\b)|"
        + NUMBER_TOKEN
    ),
    "json5": re.compile(STRING_TOKEN + r"|(?P<key>\b[A-Za-z_]\w*(?=\s*:))|" + NUMBER_TOKEN),
}

JINJA_TAG = re.compile(r"\{\{.*?\}\}|\{%.*?%\}|\{#.*?#\}", re.DOTALL)
SCRIPT_OR_STYLE = re.compile(r"<(script|style)\b.*?</\1>", re.DOTALL | re.IGNORECASE)
HTML_TAG = re.compile(r"<[^<>]*>")
HTML_ENTITY = re.compile(r"&#?\w+;")
CLIP = re.compile(r'<video id="(?P<id>[^"]+)"[^>]* data-start="(?P<start>[^"]+)" data-duration="(?P<seconds>[^"]+)"')


class CompileError(Exception):
    """A composition and the transcript do not agree."""


@dataclass(frozen=True)
class ShelfSquare:
    """One concept in the bar at the bottom of the page: its square, which is full when the voice introduced it."""

    # The place of the concept in the video, from 1.
    number: int
    concept: str
    is_known: bool
    # The time at which this composition introduces the concept, in seconds. None when it does not.
    at: float | None


@dataclass(frozen=True)
class Shelf:
    """One act in the bar at the bottom of the page."""

    act: Act
    squares: tuple[ShelfSquare, ...]


@dataclass(frozen=True)
class Progress:
    """The place of a composition in the bar at the top of the page."""

    # The place of the current title in the bar, from 1, and 0 for the splash screen.
    place: int
    # How much of the line below the title is drawn at the start and at the end of the composition, from 0 to 1.
    start: float
    end: float


class TrackedTable:
    """A table of the screen texts of a segment, which records each text that a composition reads."""

    def __init__(self, table: Mapping[str, ScreenText], path: str, read_paths: set[str]) -> None:
        self._table = table
        self._path = path
        self._read_paths = read_paths

    def __getattr__(self, key: str) -> object:
        return self[key]

    def __getitem__(self, key: str) -> object:
        if key not in self._table:
            raise CompileError(f"the transcript has no text `{self._path}.{key}`")
        return _tracked(self._table[key], f"{self._path}.{key}", self._read_paths)

    def __contains__(self, key: str) -> bool:
        return key in self._table

    def items(self) -> Iterator[tuple[str, object]]:
        for key in self._table:
            yield key, self[key]


def _tracked(value: ScreenText, path: str, read_paths: set[str]) -> object:
    if isinstance(value, (str, CodeBlock)):
        read_paths.add(path)
        return value
    if isinstance(value, tuple):
        return [_tracked(item, f"{path}[{index}]", read_paths) for index, item in enumerate(value)]
    return TrackedTable(value, path, read_paths)


def compile_project(
    transcript: Transcript, timeline: Timeline, footage: tuple[FootageFile, ...], destination: Path
) -> None:
    """Write the HyperFrames project of the video into `destination`, which it replaces."""
    if destination.exists():
        shutil.rmtree(destination)
    (destination / "compositions").mkdir(parents=True)
    environment = _environment(transcript, footage)
    for segment, slot in zip(transcript.segments, timeline.segments, strict=True):
        composition = _compact_lines(_render_composition(environment, transcript, segment, slot))
        (destination / "compositions" / f"{segment.id}.html").write_text(composition, encoding="utf-8")
    if transcript.splash is not None:
        splash = _compact_lines(_render_splash(environment, transcript, transcript.splash, timeline.splash_duration))
        (destination / "compositions" / f"{SPLASH_ID}.html").write_text(splash, encoding="utf-8")
    root = environment.get_template(ROOT_TEMPLATE).render(
        splash_id=SPLASH_ID,
        splash_duration=timeline.splash_duration,
        segments=timeline.segments,
        duration=timeline.duration,
        frames_per_second=FRAMES_PER_SECOND,
        voice_track=VOICE_TRACK,
        music_track=MUSIC_TRACK,
        music_automation=mix.volume_automation(mix.music_levels(timeline)),
    )
    (destination / "index.html").write_text(root, encoding="utf-8")
    shutil.copytree(paths.ASSETS, destination / "assets")
    shutil.copytree(paths.STYLES, destination / "styles")
    (destination / "lib").mkdir()
    shutil.copyfile(GSAP, destination / "lib" / GSAP.name)
    shutil.copyfile(MOTION_SCRIPT, destination / "lib" / MOTION_SCRIPT.name)


def link_footage(footage: tuple[FootageFile, ...], destination: Path) -> None:
    """Put each footage file of the cache into the compiled project."""
    folder = destination / "assets" / "footage"
    folder.mkdir(parents=True, exist_ok=True)
    for file in footage:
        shutil.copyfile(file.cache_path, folder / file.name)


def composition_templates() -> list[Path]:
    """The template of each composition: of each segment, of the splash screen and of the root."""
    return sorted(
        path for path in paths.COMPOSITIONS.glob(f"*{TEMPLATE_SUFFIX}") if not path.name.startswith(SHARED_PREFIX)
    )


def literal_text_of_template(source: str) -> str:
    """The text that a template shows by itself, with no value of the transcript."""
    without_code = SCRIPT_OR_STYLE.sub(" ", JINJA_TAG.sub(" ", source))
    return HTML_ENTITY.sub(" ", HTML_TAG.sub(" ", without_code))


def _compact_lines(source: str) -> str:
    """Drop blank lines that Jinja macros and control blocks leave in compiled HTML."""
    return "\n".join(line for line in source.splitlines() if line.strip()) + "\n"


def _environment(transcript: Transcript, footage: tuple[FootageFile, ...]) -> jinja2.Environment:
    environment = jinja2.Environment(
        loader=jinja2.FileSystemLoader(paths.COMPOSITIONS),
        autoescape=True,
        undefined=jinja2.StrictUndefined,
        trim_blocks=True,
        lstrip_blocks=True,
    )
    environment.filters["rich"] = _rich
    environment.filters["plain"] = markup.without_marks
    environment.filters["code"] = highlighted_code_line
    environment.filters["on_frame"] = _on_frame
    environment.globals["labels"] = transcript.labels
    environment.globals["acts"] = transcript.acts
    environment.globals["navigation"] = navigation(transcript)
    environment.globals["footage"] = _footage_path_function(footage)
    return environment


def navigation(transcript: Transcript) -> list[str]:
    """The titles of the bar at the top of the page: each act, and each segment that is in no act."""
    return [title for title, _ in groupby(transcript.titles)]


def _render_composition(
    environment: jinja2.Environment, transcript: Transcript, segment: Segment, slot: SegmentSlot
) -> str:
    name = f"{segment.id}{TEMPLATE_SUFFIX}"
    try:
        template = environment.get_template(name)
    except jinja2.TemplateNotFound:
        raise CompileError(f"the segment `{segment.id}` has no composition compositions/{name}") from None
    act = None if segment.act is None else transcript.act(segment.act)
    introduced_at = {
        sentence.introduces: slot.sentence(sentence.id).start
        for sentence in segment.voice
        if sentence.introduces is not None
    }
    return _render_with_each_text(
        template,
        segment.screen,
        f"the segment `{segment.id}`",
        id=segment.id,
        chapter=segment.chapter,
        act=act,
        progress=progress_of(transcript, segment),
        shelf=shelf_of(transcript.acts, act, segment.known_concepts, introduced_at),
        duration=slot.duration,
        at={sentence.id: {"start": sentence.start, "end": sentence.end} for sentence in slot.sentences},
    )


def _render_splash(environment: jinja2.Environment, transcript: Transcript, splash: Splash, duration: float) -> str:
    return _render_with_each_text(
        environment.get_template(f"{SPLASH_ID}{TEMPLATE_SUFFIX}"),
        splash.screen,
        "the splash screen",
        id=SPLASH_ID,
        progress=Progress(place=0, start=0.0, end=0.0),
        shelf=shelf_of(transcript.acts, None, known=(), introduced_at={}),
        duration=duration,
        bells=music.opening_bell_seconds(),
    )


def progress_of(transcript: Transcript, segment: Segment) -> Progress:
    """The place of a segment in the bar at the top: each chapter of an act draws its share of the line."""
    title = transcript.titles[segment.number - 1]
    place = navigation(transcript).index(title) + 1
    if segment.act is None:
        return Progress(place=place, start=0.0, end=1.0)
    act = transcript.act(segment.act)
    index = act.chapter_index(segment.id)
    count = len(act.chapters)
    return Progress(place=place, start=round(index / count, 4), end=round((index + 1) / count, 4))


def shelf_of(
    acts: tuple[Act, ...], current: Act | None, known: Collection[str], introduced_at: Mapping[str, float]
) -> list[Shelf]:
    """The content of the bar at the bottom: the current act, or each act of the video when there is none."""
    numbers = {concept: number for number, concept in enumerate((c for act in acts for c in act.concepts), start=1)}
    return [
        Shelf(
            act=act,
            squares=tuple(
                ShelfSquare(numbers[concept], concept, concept in known, introduced_at.get(concept))
                for concept in act.concepts
            ),
        )
        for act in (acts if current is None else (current,))
    ]


def _render_with_each_text(
    template: jinja2.Template, screen: Mapping[str, ScreenText], owner: str, duration: float, **values: object
) -> str:
    """Render a composition with the texts of `screen`.

    Refuse a composition that does not show each text, or that ends before one of its clips.
    """
    read_paths: set[str] = set()
    rendered = template.render(screen=TrackedTable(screen, "screen", read_paths), duration=duration, **values)
    not_shown = [path for path, _ in screen_leaves(screen) if path not in read_paths]
    if not_shown:
        raise CompileError(f"the composition of {owner} does not show {', '.join(not_shown)}")
    for clip in CLIP.finditer(rendered):
        clip_end = round(float(clip["start"]) + float(clip["seconds"]), 3)
        if nearest_frame(clip_end) > nearest_frame(duration):
            raise CompileError(
                f"the composition of {owner} ends at {duration} s, before its clip `{clip['id']}` ends at {clip_end} s"
            )
    return rendered


def _on_frame(seconds: float) -> float:
    """The time of the frame nearest to `seconds`, with the digits that HyperFrames needs to find this frame."""
    return round(nearest_frame(seconds) / FRAMES_PER_SECOND, 6)


def _rich(text: str) -> Markup:
    """Prose as HTML, with each technical name in a `<code>` element."""
    html = [
        Markup("<code>{}</code>").format(part) if is_technical_name else escape(part)
        for is_technical_name, part in markup.parts(text)
    ]
    return Markup("").join(html)


def highlighted_code_line(line: str, language: str) -> Markup:
    """One line of code as HTML, with a colour class for each kind of token."""
    tokens = CODE_TOKENS.get(language)
    if tokens is None:
        return escape(line)
    html: list[Markup] = []
    position = 0
    for token in tokens.finditer(line):
        html.append(escape(line[position : token.start()]))
        html.append(Markup('<span class="code-{}">{}</span>').format(token.lastgroup, token.group()))
        position = token.end()
    html.append(escape(line[position:]))
    return Markup("").join(html)


def _footage_path_function(footage: tuple[FootageFile, ...]):
    listed = {file.name for file in footage}

    def footage_path(name: str) -> str:
        if name not in listed:
            raise CompileError(f"a composition names the footage file `{name}`, which is not in footage.json")
        return f"assets/footage/{name}"

    return footage_path
