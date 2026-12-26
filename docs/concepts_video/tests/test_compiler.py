"""The compile step of the compositions."""

from dataclasses import replace
import html
import json
from pathlib import Path
import re

import pytest

from tests.factories import act_table, concept_sentence, segment_table, transcript_of
from tools import build, compiler, mix, paths
from tools.compiler import CompileError, Progress, ShelfSquare, TrackedTable
from tools.footage import FootageFile
from tools.project import timeline_of
from tools.timing import Timeline
from tools.transcript import SPLASH_ID, Transcript, read_transcript
from tools.voice_durations import read_voice_durations

# HyperFrames gives a time to a frame when the two are at most this share of a frame apart.
HYPERFRAMES_FRAME_TOLERANCE = 0.001


@pytest.fixture(scope="module")
def transcript() -> Transcript:
    return read_transcript(paths.TRANSCRIPT)


def timeline(transcript: Transcript) -> Timeline:
    return timeline_of(transcript, read_voice_durations(paths.VOICE_DURATIONS))


def compiled_root(transcript: Transcript, destination: Path) -> str:
    """Compile the video of `transcript` with the compositions of the project, and give its root composition."""
    compiler.compile_project(transcript, timeline(transcript), (), destination)
    return (destination / "index.html").read_text(encoding="utf-8")


def test_the_literal_text_of_a_template_has_no_value_no_script_and_no_style() -> None:
    template = """{# A comment #}
<style>#root { color: red; }</style>
<div class="label">{{ screen.title }}</div>
{% for step in screen.steps %}<li>{{ step | rich }}</li>{% endfor %}
<script>const words = "not on the screen";</script>
<span>&nbsp;01</span>"""

    assert compiler.literal_text_of_template(template).split() == ["01"]


def test_a_tracked_table_records_each_text_that_a_composition_reads() -> None:
    read_paths: set[str] = set()
    screen = TrackedTable({"title": "A title", "cards": {"node": {"term": "Node"}}, "steps": ("One", "Two")}, "screen", read_paths)

    assert screen.cards.node.term == "Node"
    assert screen["steps"] == ["One", "Two"]

    assert read_paths == {"screen.cards.node.term", "screen.steps[0]", "screen.steps[1]"}
    assert "title" in screen and "absent" not in screen


def test_a_tracked_table_refuses_a_text_that_the_transcript_does_not_have() -> None:
    screen = TrackedTable({"cards": {}}, "screen", set())

    with pytest.raises(CompileError, match="the transcript has no text `screen.cards.node`"):
        screen.cards.node


@pytest.mark.parametrize(
    ("line", "language", "html"),
    [
        ("async with harness.start(setup) as h:", "python", '<span class="code-keyword">async</span> <span class="code-keyword">with</span> harness.start(setup) <span class="code-keyword">as</span> h:'),
        ('name: "camera", size: 640,', "json5", '<span class="code-key">name</span>: <span class="code-string">&#34;camera&#34;</span>, <span class="code-key">size</span>: <span class="code-number">640</span>,'),
        ("peppy stack launch <launcher>", "sh", "peppy stack launch &lt;launcher&gt;"),
    ],
)
def test_a_code_line_has_a_colour_class_for_each_kind_of_token(line: str, language: str, html: str) -> None:
    assert str(compiler.highlighted_code_line(line, language)) == html


def test_a_composition_names_only_the_footage_of_the_list() -> None:
    listed = (FootageFile(name="opening_two_arms.mp4", sha256="a" * 64, key="a" * 64 + "/opening_two_arms.mp4"),)
    footage_path = compiler._footage_path_function(listed)

    assert footage_path("opening_two_arms.mp4") == "assets/footage/opening_two_arms.mp4"
    with pytest.raises(CompileError, match="`absent.mp4`, which is not in footage.json"):
        footage_path("absent.mp4")


def test_a_video_with_a_splash_screen_shows_it_before_the_first_segment(transcript: Transcript, tmp_path: Path) -> None:
    root = compiled_root(transcript, tmp_path / "project")

    splash = (tmp_path / "project" / "compositions" / f"{SPLASH_ID}.html").read_text(encoding="utf-8")
    assert all(text in splash for text in transcript.splash.screen.values())
    assert f'data-composition-src="compositions/{SPLASH_ID}.html"' in root
    assert f'data-duration="{timeline(transcript).splash_duration}"' in root


def test_the_video_of_one_segment_has_no_splash_screen(transcript: Transcript, tmp_path: Path) -> None:
    root = compiled_root(transcript.part(transcript.segments[0].id), tmp_path / "project")

    assert SPLASH_ID not in root
    assert not (tmp_path / "project" / "compositions" / f"{SPLASH_ID}.html").exists()


def test_a_text_of_the_splash_screen_that_its_composition_does_not_show_is_refused(
    transcript: Transcript, tmp_path: Path
) -> None:
    splash = replace(transcript.splash, screen={**transcript.splash.screen, "extra": "Not on the screen"})

    with pytest.raises(CompileError, match="the composition of the splash screen does not show screen.extra"):
        compiled_root(replace(transcript, splash=splash), tmp_path / "project")


def test_the_root_composition_plays_the_voice_and_the_music_with_its_levels(
    transcript: Transcript, tmp_path: Path
) -> None:
    root = compiled_root(transcript, tmp_path / "project")

    automation = json.loads(html.unescape(re.search(r'data-automation="([^"]*)"', root).group(1)))
    points = [(point["t"], point["v"]) for point in automation["lanes"][0]["points"]]
    assert points == mix.music_levels(timeline(transcript))
    assert f'src="{compiler.VOICE_TRACK}"' in root and f'src="{compiler.MUSIC_TRACK}"' in root


def transcript_of_two_acts() -> Transcript:
    """An opening, then an act with two chapters, then an act with one chapter."""
    return transcript_of(
        [
            segment_table("opening", chapter="Why"),
            segment_table("node", [concept_sentence("a", "node"), concept_sentence("b", "topic")], act="one_node"),
            segment_table("test", [{"id": "c", "text": "First."}, concept_sentence("d", "mock")], act="one_node"),
            segment_table("stack", [concept_sentence("e", "daemon")], act="stack"),
        ],
        act=[
            act_table("one_node", title="One node", concepts=["node", "topic", "mock"]),
            act_table("stack", title="The stack", concepts=["daemon"]),
        ],
    )


def test_the_bar_at_the_top_has_one_title_for_each_act_and_each_chapter_in_no_act() -> None:
    assert compiler.navigation(transcript_of_two_acts()) == ["Why", "One node", "The stack"]


def test_each_chapter_of_an_act_draws_its_share_of_the_line_of_the_act() -> None:
    transcript = transcript_of_two_acts()

    places = [compiler.progress_of(transcript, segment) for segment in transcript.segments]

    assert places == [Progress(1, 0.0, 1.0), Progress(2, 0.0, 0.5), Progress(2, 0.5, 1.0), Progress(3, 0.0, 1.0)]


def test_the_video_of_one_segment_has_the_bar_of_the_full_video() -> None:
    part = transcript_of_two_acts().part("test")

    assert compiler.navigation(part) == ["Why", "One node", "The stack"]
    assert compiler.progress_of(part, part.segments[0]) == Progress(2, 0.5, 1.0)


def test_the_shelf_of_an_act_holds_its_concepts_with_the_time_of_each_new_one() -> None:
    transcript = transcript_of_two_acts()
    segment = transcript.segment("test")

    shelf = compiler.shelf_of(transcript.acts, transcript.act("one_node"), segment.known_concepts, {"mock": 2.5})

    assert [group.act.id for group in shelf] == ["one_node"]
    assert shelf[0].squares == (
        ShelfSquare(1, "node", True, None),
        ShelfSquare(2, "topic", True, None),
        ShelfSquare(3, "mock", False, 2.5),
    )


def test_the_shelf_of_a_segment_with_no_act_holds_each_act_of_the_video() -> None:
    transcript = transcript_of_two_acts()

    shelf = compiler.shelf_of(transcript.acts, None, known=(), introduced_at={})

    assert [(group.act.id, len(group.squares)) for group in shelf] == [("one_node", 3), ("stack", 1)]


def test_a_composition_that_ends_before_its_clip_is_refused() -> None:
    environment = compiler._environment(transcript_of_two_acts(), ())
    template = environment.from_string(
        '{% from "_parts.html.j2" import clip %}{{ clip("robot", "clear", 1.5, 2) }}{{ screen.title }}'
    )

    def render(duration: float) -> str:
        return compiler._render_with_each_text(template, {"title": "A title"}, "the segment `one`", duration)

    assert "A title" in render(3.5)
    with pytest.raises(CompileError, match="ends at 3.4 s, before its clip `robot` ends at 3.5 s"):
        render(3.4)


def test_a_clip_starts_and_ends_on_a_frame_of_the_timeline() -> None:
    environment = compiler._environment(transcript_of_two_acts(), ())
    template = environment.from_string('{% from "_parts.html.j2" import clip %}{{ clip("robot", "clear", 42.3667, 4.615) }}')

    rendered = template.render()

    assert 'data-start="42.366667" data-duration="4.6"' in rendered


def test_each_segment_and_each_clip_starts_and_ends_on_a_frame_of_the_video(transcript: Transcript, tmp_path: Path) -> None:
    root = compiled_root(transcript, tmp_path)
    segments = re.findall(r'data-composition-src="([^"]+)"\s+data-start="([^"]+)"\s+data-duration="([^"]+)"', root)

    times: dict[str, float] = {}
    for composition, start, duration in segments:
        times[f"{composition} starts"] = float(start)
        times[f"{composition} ends"] = float(start) + float(duration)
        for clip in compiler.CLIP.finditer((tmp_path / composition).read_text(encoding="utf-8")):
            times[f"{clip['id']} starts"] = float(start) + float(clip["start"])
            times[f"{clip['id']} ends"] = float(start) + float(clip["start"]) + float(clip["seconds"])

    assert len(segments) == len(transcript.segments) + 1
    assert "simulation-wish-clip starts" in times
    frames = {name: seconds * build.VIDEO_FRAMES_PER_SECOND for name, seconds in times.items()}
    assert not {name: frame for name, frame in frames.items() if abs(frame - round(frame)) > HYPERFRAMES_FRAME_TOLERANCE}


def test_compiled_compositions_have_no_blank_lines(transcript: Transcript, tmp_path: Path) -> None:
    compiled_root(transcript, tmp_path / "project")

    for file in (tmp_path / "project" / "compositions").glob("*.html"):
        lines = file.read_text(encoding="utf-8").splitlines()
        assert all(line.strip() for line in lines), f"{file.name} has blank lines"
