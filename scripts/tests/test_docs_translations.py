"""Tests for functions.docs_translations."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
from unittest.mock import MagicMock, patch

import pytest

from functions.cli import ReleaseError
from functions.docs import EM_DASH, TRANSLATION_LOCALE_KEYS
from functions.docs_translations import (
    _REPAIR_PROMPT,
    _TRANSLATE_PROMPT,
    _TRANSLATION_SCHEMA,
    LOCALE_SPECS,
    SOURCE_HASHES_FILE,
    LocaleSpec,
    OrphanTranslation,
    TranslationFailure,
    TranslationPlan,
    TranslationTarget,
    check_translation_parity,
    extract_english_headings,
    plan_translation_sync,
    sync_translations,
)

from .helpers import claude_answer, unwrapped


def _spec(key: str) -> LocaleSpec:
    return next(spec for spec in LOCALE_SPECS if spec.key == key)


def _sha256(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def _write(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def _git_grep_no_match() -> MagicMock:
    mock = MagicMock()
    mock.returncode = 1
    mock.stdout = b""
    mock.stderr = b""
    return mock


def _seed_synced_repo(repo: Path, pages: dict[str, str]) -> dict[str, dict[str, str]]:
    docs = repo / "docs/src/content/docs"
    hashes: dict[str, dict[str, str]] = {}
    for rel, content in pages.items():
        _write(docs / rel, content)
        digest = _sha256(content)
        hashes[rel] = {}
        for spec in LOCALE_SPECS:
            _write(docs / spec.key / rel, content.replace("/quickstart/", f"/{spec.key}/quickstart/"))
            hashes[rel][spec.key] = digest
    _write(repo / SOURCE_HASHES_FILE, json.dumps(hashes, indent=2) + "\n")
    return hashes


# --- prompts and schema ---


@pytest.mark.parametrize("prompt", [_TRANSLATE_PROMPT, _REPAIR_PROMPT])
def test_translation_prompts_hold_no_em_dash(prompt: str) -> None:
    assert EM_DASH not in prompt


def test_translation_schema_requires_summary() -> None:
    assert _TRANSLATION_SCHEMA["required"] == ["summary"]


def test_locale_specs_match_translation_locale_keys_in_picker_order() -> None:
    assert TRANSLATION_LOCALE_KEYS == ("fr", "es", "zh-hant", "zh-hans", "ja", "ko")
    assert tuple(spec.key for spec in LOCALE_SPECS) == TRANSLATION_LOCALE_KEYS


# --- plan_translation_sync ---


def test_plan_translation_sync_is_empty_when_all_pages_match(tmp_path: Path) -> None:
    _seed_synced_repo(
        tmp_path,
        {
            "index.md": "---\ntitle: Home\n---\n\nSee [Quickstart](/quickstart/).\n",
            "guides/install.mdx": "---\ntitle: Install\n---\n\nRun `peppy info`.\n",
        },
    )
    # Shared snippets are never treated as translatable pages.
    _write(
        tmp_path / "docs/src/content/docs/guides/snippets/example.md",
        "# snippet\n",
    )

    plan = plan_translation_sync(tmp_path)

    assert plan.is_empty


def test_plan_translation_sync_detects_modified_new_missing_and_orphaned_pages(
    tmp_path: Path,
) -> None:
    _seed_synced_repo(
        tmp_path,
        {
            "index.md": "---\ntitle: Home\n---\n\nOriginal.\n",
            "guides/old.mdx": "---\ntitle: Old\n---\n\nOld.\n",
            "guides/stable.mdx": "---\ntitle: Stable\n---\n\nStable.\n",
        },
    )
    docs = tmp_path / "docs/src/content/docs"
    # Edit English index.md (all 6 locales stale).
    _write(docs / "index.md", "---\ntitle: Home\n---\n\nUpdated.\n")
    # Add a brand-new English page (all 6 locales missing).
    _write(docs / "guides/new.mdx", "---\ntitle: New\n---\n\nBrand new.\n")
    # Delete a single locale copy of an unchanged page.
    (docs / "ja/guides/stable.mdx").unlink()
    # Delete English guides/old.mdx (all 6 locale copies become orphans).
    (docs / "guides/old.mdx").unlink()

    plan = plan_translation_sync(tmp_path)

    stale_pairs = {(t.page, t.locale.key, t.is_new) for t in plan.stale}
    assert stale_pairs == {
        ("index.md", "fr", False),
        ("index.md", "es", False),
        ("index.md", "zh-hant", False),
        ("index.md", "zh-hans", False),
        ("index.md", "ja", False),
        ("index.md", "ko", False),
        ("guides/new.mdx", "fr", True),
        ("guides/new.mdx", "es", True),
        ("guides/new.mdx", "zh-hant", True),
        ("guides/new.mdx", "zh-hans", True),
        ("guides/new.mdx", "ja", True),
        ("guides/new.mdx", "ko", True),
        ("guides/stable.mdx", "ja", True),
    }
    orphan_pairs = {(o.page, o.locale.key) for o in plan.orphans}
    assert orphan_pairs == {
        ("guides/old.mdx", spec.key) for spec in LOCALE_SPECS
    }


def test_plan_translation_sync_rejects_malformed_hashes_file(tmp_path: Path) -> None:
    _write(tmp_path / SOURCE_HASHES_FILE, "{not-json")

    with pytest.raises(ReleaseError, match="cannot read"):
        plan_translation_sync(tmp_path)


# --- check_translation_parity ---


def test_check_translation_parity_accepts_valid_translation(tmp_path: Path) -> None:
    docs = tmp_path / "docs/src/content/docs"
    snippet = docs / "guides/snippets/hello.py"
    _write(snippet, "print('hi')\n")
    en = (
        "---\ntitle: Demo\n---\n\n"
        "import hello from './snippets/hello.py?raw';\n\n"
        "## Getting started\n\n"
        "Run `peppy info` and see [Quickstart](/quickstart/) and [feed](/changelog.xml).\n\n"
        "```sh title=\"run.sh\"\npeppy info\n```\n\n"
        "<Code code={hello} lang=\"python\" title=\"hello.py\" />\n"
    )
    fr = (
        "---\ntitle: Démo\n---\n\n"
        "import hello from '../../guides/snippets/hello.py?raw';\n\n"
        "## Premiers pas [#getting-started]\n\n"
        "Exécutez `peppy info` et consultez le [démarrage](/fr/quickstart/) et le [flux](/changelog.xml).\n\n"
        "```sh title=\"run.sh\"\npeppy info\n```\n\n"
        "<Code code={hello} lang=\"python\" title=\"hello.py\" />\n"
    )
    fr_path = docs / "fr/guides/demo.mdx"
    _write(fr_path, fr)

    errors = check_translation_parity(
        english_source=en,
        english_rel="guides/demo.mdx",
        translated_source=fr,
        translated_rel="fr/guides/demo.mdx",
        locale_key="fr",
        translated_path=fr_path,
    )
    assert errors == []


def test_check_translation_parity_catches_code_command_heading_link_import_and_em_dash_errors(
    tmp_path: Path,
) -> None:
    docs = tmp_path / "docs/src/content/docs"
    en = (
        "---\ntitle: Demo\n---\n\n"
        "## Getting started\n\n"
        "Run `peppy info` and check [Guide](/guides/first_node/).\n\n"
        "```sh\npeppy info\n```\n"
    )
    fr = (
        "---\ntitle: Démo\n---\n\n"
        "import missing from './nope.py?raw';\n\n"
        "### Premiers pas\n\n"
        f"Exécutez `peppy status` {EM_DASH} voir [Guide](/guides/first_node/).\n\n"
        "```sh\npeppy status\n```\n"
    )
    fr_path = docs / "fr/guides/demo.mdx"
    _write(fr_path, fr)

    errors = check_translation_parity(
        english_source=en,
        english_rel="guides/demo.mdx",
        translated_source=fr,
        translated_rel="fr/guides/demo.mdx",
        locale_key="fr",
        translated_path=fr_path,
    )
    joined = "\n".join(errors)
    assert "em-dash" in joined
    assert "body differs" in joined
    assert "inline command mismatch" in joined
    assert "heading #1 level mismatch" in joined
    assert "heading #1 anchor mismatch" in joined
    assert "unlocalized internal links" in joined
    assert "broken relative imports" in joined


# --- sync_translations ---


def test_sync_translations_updates_stale_removes_orphans_and_writes_hashes(
    tmp_path: Path,
) -> None:
    docs = tmp_path / "docs/src/content/docs"
    en_text = "---\ntitle: Home\n---\n\nRun `peppy info`.\n\n```sh\npeppy info\n```\n"
    _write(docs / "index.md", en_text)
    _write(docs / "fr/old/deleted.mdx", "old\n")
    _write(
        tmp_path / SOURCE_HASHES_FILE,
        json.dumps({"old/deleted.mdx": {"fr": "deadbeef"}}, indent=2) + "\n",
    )

    fr_spec = _spec("fr")
    plan = TranslationPlan(
        stale=(
            TranslationTarget(
                page="index.md",
                locale=fr_spec,
                english_sha256=_sha256(en_text),
                is_new=True,
            ),
        ),
        orphans=(OrphanTranslation(page="old/deleted.mdx", locale=fr_spec),),
    )

    def fake_run(cmd: list[str], *args: object, **kwargs: object) -> MagicMock:
        if cmd[:2] == ["git", "grep"]:
            return _git_grep_no_match()
        assert cmd[0] == "claude"
        _write(
            docs / "fr/index.md",
            "---\ntitle: Accueil\n---\n\nExécutez `peppy info`.\n\n```sh\npeppy info\n```\n",
        )
        return claude_answer({"summary": "translated index.md into fr"})

    with (
        patch("functions.claude.subprocess.run", side_effect=fake_run),
        patch("functions.docs.subprocess.run", side_effect=fake_run),
    ):
        result = sync_translations(tmp_path, plan)

    assert result.changed
    assert result.updated == plan.stale
    assert result.removed == plan.orphans
    assert not (docs / "fr/old/deleted.mdx").exists()
    assert not (docs / "fr/old").exists()
    saved = json.loads((tmp_path / SOURCE_HASHES_FILE).read_text(encoding="utf-8"))
    assert saved == {"index.md": {"fr": _sha256(en_text)}}


def test_sync_translations_collects_failures_restores_failed_file_and_keeps_succeeded_ones(
    tmp_path: Path,
) -> None:
    docs = tmp_path / "docs/src/content/docs"
    en_text = "---\ntitle: Home\n---\n\n```sh\npeppy info\n```\n"
    _write(docs / "index.md", en_text)
    prior_fr = "---\ntitle: Ancien\n---\n\n```sh\npeppy old\n```\n"
    _write(docs / "fr/index.md", prior_fr)
    _write(
        tmp_path / SOURCE_HASHES_FILE,
        json.dumps({"index.md": {"fr": "oldhash"}}, indent=2) + "\n",
    )

    fr_spec = _spec("fr")
    ja_spec = _spec("ja")
    fr_target = TranslationTarget(
        page="index.md",
        locale=fr_spec,
        english_sha256=_sha256(en_text),
        is_new=False,
    )
    ja_target = TranslationTarget(
        page="index.md",
        locale=ja_spec,
        english_sha256=_sha256(en_text),
        is_new=True,
    )
    plan = TranslationPlan(stale=(fr_target, ja_target))

    fr_calls = 0

    def fake_run(cmd: list[str], *args: object, **kwargs: object) -> MagicMock:
        nonlocal fr_calls
        if cmd[:2] == ["git", "grep"]:
            return _git_grep_no_match()
        prompt = str(kwargs.get("input", ""))
        if "fr/index.md" in prompt:
            fr_calls += 1
            # Both initial pass and repair pass leave a broken code block.
            _write(
                docs / "fr/index.md",
                "---\ntitle: Accueil\n---\n\n```sh\npeppy wrong\n```\n",
            )
            return claude_answer({"summary": "attempted"})
        _write(
            docs / "ja/index.md",
            "---\ntitle: ホーム\n---\n\n```sh\npeppy info\n```\n",
        )
        return claude_answer({"summary": "translated ja"})

    with (
        patch("functions.claude.subprocess.run", side_effect=fake_run),
        patch("functions.docs.subprocess.run", side_effect=fake_run),
    ):
        result = sync_translations(tmp_path, plan)

    assert fr_calls == 2
    assert result.updated == (ja_target,)
    assert len(result.failed) == 1
    assert isinstance(result.failed[0], TranslationFailure)
    assert result.failed[0].target == fr_target
    assert "still fails parity checks" in result.failed[0].reason
    # Failed target was restored to its previous contents and kept its old hash;
    # succeeded target kept its new file and updated hash.
    assert (docs / "fr/index.md").read_text(encoding="utf-8") == prior_fr
    assert (docs / "ja/index.md").exists()
    saved = json.loads((tmp_path / SOURCE_HASHES_FILE).read_text(encoding="utf-8"))
    assert saved == {"index.md": {"fr": "oldhash", "ja": _sha256(en_text)}}


def test_extract_english_headings_preserves_inline_code_angle_brackets_dunders_and_links() -> None:
    md = (
        "---\ntitle: CLI\n---\n\n"
        "## `peppy node add <path>`\n"
        "### `__init__`\n"
        "### `--detach`\n"
        "## [`foo`](/guides/x/)\n"
    )
    assert extract_english_headings(md) == [
        (2, "peppy-node-add-path"),
        (3, "__init__"),
        (3, "--detach"),
        (2, "foo"),
    ]


def test_check_translation_parity_requires_backticks_for_special_heading_ids(
    tmp_path: Path,
) -> None:
    docs = tmp_path / "docs/src/content/docs"
    en = "---\ntitle: CLI\n---\n\n### `__init__`\n### `--detach`\n"
    fr = "---\ntitle: CLI\n---\n\n### `__init__` `[#__init__]`\n### `--detach` `[#--detach]`\n"
    fr_path = docs / "fr/cli.mdx"
    _write(fr_path, fr)

    assert (
        check_translation_parity(
            english_source=en,
            english_rel="cli.mdx",
            translated_source=fr,
            translated_rel="fr/cli.mdx",
            locale_key="fr",
            translated_path=fr_path,
        )
        == []
    )

    bare = "---\ntitle: CLI\n---\n\n### `__init__` [#__init__]\n### `--detach`\n"
    errors = check_translation_parity(
        english_source=en,
        english_rel="cli.mdx",
        translated_source=bare,
        translated_rel="fr/cli.mdx",
        locale_key="fr",
        translated_path=fr_path,
    )
    assert any("expected `[#__init__]`, got [#__init__]" in err for err in errors)
    assert any("expected `[#--detach]`, got missing explicit ID" in err for err in errors)


def test_sync_translations_prints_bracketed_text_of_a_failure_as_it_is(
    tmp_path: Path, capfd: pytest.CaptureFixture[str]
) -> None:
    target = TranslationTarget(
        page="index.md", locale=_spec("fr"), english_sha256="new", is_new=True
    )
    with (
        patch(
            "functions.docs_translations._translate_one",
            side_effect=ReleaseError("the code `ID[/SLOT]` is missing"),
        ),
        patch("functions.docs.subprocess.run", return_value=_git_grep_no_match()),
    ):
        result = sync_translations(tmp_path, TranslationPlan(stale=(target,)))

    assert [failure.target for failure in result.failed] == [target]
    assert "the code `ID[/SLOT]` is missing" in unwrapped(capfd.readouterr().err)


def test_sync_translations_prints_bracketed_text_of_the_last_checks_as_it_is(
    tmp_path: Path, capfd: pytest.CaptureFixture[str]
) -> None:
    docs = tmp_path / "docs/src/content/docs"
    page = "---\ntitle: Home\n---\n\n```sh\npeppy node free ID[/SLOT]\n```\n"
    _write(docs / "index.md", page)
    _write(docs / "fr/index.md", page)
    target = TranslationTarget(
        page="index.md", locale=_spec("fr"), english_sha256=_sha256(page), is_new=True
    )
    with (
        patch("functions.docs_translations._translate_one", return_value=target),
        patch(
            "functions.docs_translations.reword_added_em_dashes",
            side_effect=ReleaseError("a line holds ID[/SLOT]"),
        ),
        patch(
            "functions.docs_translations.check_translation_parity",
            return_value=["the code block of FREED[/SLOT] differs"],
        ),
        patch("functions.docs.subprocess.run", return_value=_git_grep_no_match()),
    ):
        result = sync_translations(tmp_path, TranslationPlan(stale=(target,)))

    assert [failure.target for failure in result.failed] == [target]
    err = unwrapped(capfd.readouterr().err)
    assert "a line holds ID[/SLOT]" in err
    assert "the code block of FREED[/SLOT] differs" in err


def test_sync_translations_removes_copied_snippets_dir_without_aborting_other_targets(
    tmp_path: Path,
) -> None:
    docs = tmp_path / "docs/src/content/docs"
    _write(docs / "guides/snippets/hello.py", "print('hi')\n")
    en_text = (
        "---\ntitle: Demo\n---\n\n"
        "import hello from './snippets/hello.py?raw';\n\n"
        "<Code code={hello} lang=\"python\" title=\"hello.py\" />\n"
    )
    _write(docs / "guides/demo.mdx", en_text)
    fr_target = TranslationTarget(
        page="guides/demo.mdx",
        locale=_spec("fr"),
        english_sha256=_sha256(en_text),
        is_new=True,
    )
    ja_target = TranslationTarget(
        page="guides/demo.mdx",
        locale=_spec("ja"),
        english_sha256=_sha256(en_text),
        is_new=True,
    )
    plan = TranslationPlan(stale=(fr_target, ja_target))

    def fake_run(cmd: list[str], *args: object, **kwargs: object) -> MagicMock:
        if cmd[:2] == ["git", "grep"]:
            return _git_grep_no_match()
        prompt = str(kwargs.get("input", ""))
        if "fr/guides/demo.mdx" in prompt:
            # Simulates a stray copied snippet left behind even after the import is repaired.
            _write(docs / "fr/guides/snippets/hello.py", "print('hi')\n")
            _write(
                docs / "fr/guides/demo.mdx",
                "---\ntitle: Démo\n---\n\n"
                "import hello from '../../guides/snippets/hello.py?raw';\n\n"
                "<Code code={hello} lang=\"python\" title=\"hello.py\" />\n",
            )
            return claude_answer({"summary": "fr"})
        _write(
            docs / "ja/guides/demo.mdx",
            "---\ntitle: デモ\n---\n\n"
            "import hello from '../../guides/snippets/hello.py?raw';\n\n"
            "<Code code={hello} lang=\"python\" title=\"hello.py\" />\n",
        )
        return claude_answer({"summary": "ja"})

    with (
        patch("functions.claude.subprocess.run", side_effect=fake_run),
        patch("functions.docs.subprocess.run", side_effect=fake_run),
    ):
        result = sync_translations(tmp_path, plan)

    assert not (docs / "fr/guides/snippets").exists()
    assert result.failed == ()
    assert set(result.updated) == {fr_target, ja_target}


def test_sync_translations_stops_queue_after_consecutive_claude_failures_and_respects_budget(
    tmp_path: Path,
) -> None:
    docs = tmp_path / "docs/src/content/docs"
    en_text = "---\ntitle: Home\n---\n\nHello.\n"
    _write(docs / "index.md", en_text)
    targets = tuple(
        TranslationTarget(
            page="index.md",
            locale=spec,
            english_sha256=_sha256(en_text),
            is_new=True,
        )
        for spec in LOCALE_SPECS
    )
    plan = TranslationPlan(stale=targets)

    # 1. Consecutive Claude CLI outage stops remaining targets after threshold.
    claude_calls = 0

    def failing_run(cmd: list[str], *args: object, **kwargs: object) -> MagicMock:
        nonlocal claude_calls
        if cmd[:2] == ["git", "grep"]:
            return _git_grep_no_match()
        claude_calls += 1
        mock = MagicMock()
        mock.returncode = 1
        mock.stdout = ""
        mock.stderr = "API outage"
        return mock

    with (
        patch("functions.docs_translations._TRANSLATION_CONCURRENCY", 1),
        patch("functions.claude.subprocess.run", side_effect=failing_run),
        patch("functions.docs.subprocess.run", side_effect=failing_run),
    ):
        result = sync_translations(
            tmp_path, plan, max_consecutive_claude_failures=2
        )

    assert claude_calls == 2
    assert result.updated == ()
    assert len(result.failed) == 6
    assert sum("consecutive Claude CLI failures" in f.reason for f in result.failed) == 4

    # 2. Time budget cutoff preserves completed targets, caps per-run timeout,
    # and skips remaining targets.
    ticks = iter([0.0, 4.0, 20.0, 20.0, 20.0, 20.0, 20.0, 20.0])
    seen_timeouts: list[float | None] = []

    def budget_run(cmd: list[str], *args: object, **kwargs: object) -> MagicMock:
        if cmd[:2] == ["git", "grep"]:
            return _git_grep_no_match()
        seen_timeouts.append(kwargs.get("timeout"))
        _write(docs / "fr/index.md", "---\ntitle: Accueil\n---\n\nBonjour.\n")
        return claude_answer({"summary": "fr"})

    with (
        patch("functions.docs_translations._TRANSLATION_CONCURRENCY", 1),
        patch("functions.claude.subprocess.run", side_effect=budget_run),
        patch("functions.docs.subprocess.run", side_effect=budget_run),
    ):
        budget_result = sync_translations(
            tmp_path,
            plan,
            time_budget_seconds=10.0,
            per_run_timeout_seconds=300.0,
            clock=lambda: next(ticks),
        )

    # Remaining budget at start of first run was 10.0 - 4.0 = 6.0s (< 300s cap).
    assert seen_timeouts == [6.0]
    assert budget_result.updated == (targets[0],)
    assert len(budget_result.failed) == 5
    assert all("time budget reached" in f.reason for f in budget_result.failed)


def test_sync_translations_does_not_trip_outage_breaker_when_one_page_times_out(
    tmp_path: Path,
) -> None:
    import subprocess

    docs = tmp_path / "docs/src/content/docs"
    _write(docs / "a_long.md", "---\ntitle: Long\n---\n\nLong body.\n")
    _write(docs / "b_short.md", "---\ntitle: Short\n---\n\nShort body.\n")

    plan = plan_translation_sync(tmp_path)
    assert len(plan.stale) == 12

    def fake_run(cmd: list[str], *args: object, **kwargs: object) -> MagicMock:
        if cmd[:2] == ["git", "grep"]:
            return _git_grep_no_match()
        prompt = str(kwargs.get("input", ""))
        if "a_long.md" in prompt:
            raise subprocess.TimeoutExpired(cmd=cmd, timeout=kwargs.get("timeout", 1.0))
        for spec in LOCALE_SPECS:
            if f"`docs/src/content/docs/{spec.key}/b_short.md`" in prompt:
                _write(
                    docs / spec.key / "b_short.md",
                    f"---\ntitle: Short ({spec.key})\n---\n\nTranslated.\n",
                )
        return claude_answer({"summary": "ok"})

    with patch("subprocess.run", side_effect=fake_run):
        result = sync_translations(
            tmp_path,
            plan,
            time_budget_seconds=1800.0,
            per_run_timeout_seconds=120.0,
            clock=lambda: 0.0,
            max_consecutive_claude_failures=3,
        )

    assert len(result.failed) == 6
    assert all(f.target.page == "a_long.md" for f in result.failed)
    assert all("timed out" in f.reason for f in result.failed)
    assert len(result.updated) == 6
    assert all(t.page == "b_short.md" for t in result.updated)
