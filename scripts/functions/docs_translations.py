"""Sync translated documentation pages with their English sources via Claude.

Every page under ``docs/src/content/docs/`` is authored in English; regular
pull requests edit English pages alone without updating translations. During a
release, ``plan_translation_sync`` compares each English page's SHA-256 against
``docs/src/content/i18n/source-hashes.json`` and lists every missing, outdated,
or orphaned translation across the six non-default locales (``fr``, ``es``,
``zh-hant``, ``zh-hans``, ``ja``, ``ko``).

``sync_translations`` removes orphaned translations, asks Claude to translate
or update each stale target while preserving every code block, shared snippet
import, command, flag, file name, schema identifier, heading anchor, and
product name verbatim, verifies parity and em-dash absence on disk, and records
updated hashes in ``source-hashes.json`` only for targets that pass. Any target
that fails is restored to its prior state and reported in
``TranslationSyncResult.failed`` so finished translations, docs fixes, and
video updates still reach the pull request.
"""

from __future__ import annotations

import hashlib
import json
import posixpath
import re
import shutil
import threading
import time
import unicodedata
from collections import Counter
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path

from rich.markup import escape

from .claude import ClaudeTimeoutError, run_claude
from .cli import ReleaseError, console
from .docs import (
    DOCS_DIR,
    EM_DASH,
    NO_EM_DASH_PATTERN,
    TRANSLATION_LOCALE_KEYS,
    USER_DOCS_PREFIX,
    em_dash_lines,
    reword_added_em_dashes,
)

SOURCE_HASHES_FILE = f"{DOCS_DIR}/src/content/i18n/source-hashes.json"

_TRANSLATION_CONCURRENCY = 4
# Default translation sync budget when called standalone. In a release,
# release_docs_gate measures the remaining budget from the start of
# verify_docs_gate so earlier docs/video work is counted against the 60-minute
# prepare job timeout and 1-hour GitHub App token.
_SYNC_TIME_BUDGET_SECONDS = 35 * 60.0
# Cap any single translation or repair Claude run so a stalled process cannot
# monopolize the worker pool, while giving long pages (1,000+ lines at xhigh
# effort) room to finish. Each run is also capped to the remaining gate budget.
_PER_TRANSLATION_TIMEOUT_SECONDS = 15 * 60.0
# Stop starting new runs when consecutive Claude CLI calls fail (for example an
# API outage or exhausted quota), without tripping on per-page parity failures.
_MAX_CONSECUTIVE_CLAUDE_FAILURES = 3

_NON_LOCALIZED_LINK_PREFIXES: tuple[str, ...] = (
    "/releases/",
    "/changelog.xml",
    "/llms.txt",
    "/llms-full.txt",
    "/llms-small.txt",
)

_COMMAND_PREFIX_RE = re.compile(
    r"^(?:peppy|curl|cargo|uv|git|pixi|docker|podman|sudo|apt|apt-get|systemctl|"
    r"journalctl|cd|source|mkdir|chmod|tail|cat|ls|cp|rm|mv|export|python3?|"
    r"pytest|npm|npx|ros2|colcon|rosdep|apptainer)\b"
)

_TRANSLATION_SCHEMA: dict = {
    "type": "object",
    "properties": {
        "summary": {"type": "string", "pattern": NO_EM_DASH_PATTERN},
    },
    "required": ["summary"],
    "additionalProperties": False,
}


@dataclass(frozen=True)
class LocaleSpec:
    """One translated locale of the documentation site."""

    key: str
    bcp47: str
    name: str
    style_note: str


LOCALE_SPECS: tuple[LocaleSpec, ...] = (
    LocaleSpec(
        key="fr",
        bcp47="fr",
        name="French",
        style_note="natural technical French with proper accents and standard French punctuation",
    ),
    LocaleSpec(
        key="es",
        bcp47="es",
        name="Spanish",
        style_note="natural neutral technical Spanish with proper accents and standard Spanish punctuation",
    ),
    LocaleSpec(
        key="zh-hant",
        bcp47="zh-Hant",
        name="Traditional Chinese",
        style_note="natural Taiwan and Hong Kong technical Traditional Chinese terminology",
    ),
    LocaleSpec(
        key="zh-hans",
        bcp47="zh-Hans",
        name="Simplified Chinese",
        style_note="natural Mainland technical Simplified Chinese terminology",
    ),
    LocaleSpec(
        key="ja",
        bcp47="ja",
        name="Japanese",
        style_note="natural polite technical Japanese (desu/masu style)",
    ),
    LocaleSpec(
        key="ko",
        bcp47="ko",
        name="Korean",
        style_note="natural polite technical Korean (hamnida/haeyo style)",
    ),
)


@dataclass(frozen=True)
class TranslationTarget:
    """One translated page that is missing or lags behind its English source."""

    page: str
    locale: LocaleSpec
    english_sha256: str
    is_new: bool

    @property
    def translated_rel(self) -> str:
        return f"{self.locale.key}/{self.page}"

    @property
    def repo_path(self) -> str:
        return f"{USER_DOCS_PREFIX}{self.translated_rel}"


@dataclass(frozen=True)
class OrphanTranslation:
    """A translated page whose English source page no longer exists."""

    page: str
    locale: LocaleSpec

    @property
    def translated_rel(self) -> str:
        return f"{self.locale.key}/{self.page}"

    @property
    def repo_path(self) -> str:
        return f"{USER_DOCS_PREFIX}{self.translated_rel}"


@dataclass(frozen=True)
class TranslationPlan:
    """All missing, outdated, and orphaned translations found in the checkout."""

    stale: tuple[TranslationTarget, ...] = ()
    orphans: tuple[OrphanTranslation, ...] = ()

    @property
    def is_empty(self) -> bool:
        return not self.stale and not self.orphans


@dataclass(frozen=True)
class TranslationFailure:
    """A stale translation target that could not be synced cleanly."""

    target: TranslationTarget
    reason: str


@dataclass(frozen=True)
class TranslationSyncResult:
    """What ``sync_translations`` updated, removed, and left for the next run."""

    updated: tuple[TranslationTarget, ...] = ()
    removed: tuple[OrphanTranslation, ...] = ()
    failed: tuple[TranslationFailure, ...] = ()

    @property
    def changed(self) -> bool:
        return bool(self.updated or self.removed)


_TRANSLATE_PROMPT = """\
You are synchronizing one translated Peppy documentation page with its English
source.

- English source: `{english_path}`
- Target file: `{target_path}` ({action})
- Target locale: {locale_name} (key `{locale_key}`, BCP 47 `{locale_bcp47}`)
- Style: {style_note}

Read `{english_path}`{read_existing} and write `{target_path}` following every
rule below:
1. Translate frontmatter `title`, `description`, `hero.*`, and `sidebar.label`
   (if present). Keep `sidebar.order`, `template`, `editUrl`, `pagefind`, and
   other structural frontmatter fields unchanged. For `404.md`, set the hero
   action `link` to `/{locale_key}/`.
2. Keep EVERY fenced code block (its opening fence line including any
   `title="..."`, its entire body including code comments, and its closing
   fence) 100% character-for-character identical to English.
3. Keep EVERY `<Code ... />` embed (`code={{...}}`, `lang`, `title`) identical
   to English. Adjust relative `import` paths and relative image paths for the
   extra `{locale_key}/` directory depth (for example `./snippets/...` becomes
   `../../guides/snippets/...` and `../guides/snippets/...` becomes
   `../../guides/snippets/...`). Never copy files into
   `{locale_key}/guides/snippets/`.
4. Keep ALL inline backtick commands (`peppy ...`, `cargo ...`, `curl ...`,
   `git ...`, `docker ...`, etc.), CLI flags, file names, schema identifiers,
   API identifiers, `<Tabs syncKey="...">`, and product names (`Peppy`,
   `Peppy Platform`, `RoboCloud`, `Router`, `Stack`, `Simulator`, `Node`,
   `OpenArm`) verbatim. Never drop, alter, or add inline CLI commands.
5. Keep stable English heading anchors by preserving exact heading levels and
   appending ` [#<english-slug>]` to every Markdown heading (`##`, `###`, etc.)
   in document order. Wrap anchors containing `--` or `__` in backticks
   (for example `` `[#--detach]` `` or `` `[#__init__]` ``) so Markdown bold
   and SmartyPants leave them intact. Expected headings for this page:
{headings}
6. Prefix internal Markdown links (`](/...)`) with `/{locale_key}/...`, keeping
   `#fragment` anchors identical to English. Leave `/releases/...`,
   `/changelog.xml`, `/llms.txt`, `/llms-full.txt`, `/llms-small.txt`, and
   external `https://...` URLs unprefixed.
7. Never write an em-dash (U+2014): use colons, commas, parentheses, or
   separate sentences instead.
8. Edit ONLY `{target_path}` and touch no other file.
"""

_REPAIR_PROMPT = """\
The translated page `{target_path}` failed automated parity verification
against its English source `{english_path}`:

{errors}

Read `{english_path}` and `{target_path}` and fix ONLY the reported issues in
`{target_path}` without breaking the {locale_name} translation or adding any
em-dash (U+2014). Touch no other file.
"""


def _sha256_text(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def _strip_frontmatter(source: str) -> str:
    return re.sub(r"^---\r?\n[\s\S]*?\r?\n---\r?\n?", "", source, count=1)


def _dedent(lines: list[str]) -> str:
    non_empty = [line for line in lines if line.strip()]
    if not non_empty:
        return "\n".join(lines)
    indent = min(len(re.match(r"^[ \t]*", line).group(0)) for line in non_empty)  # type: ignore[union-attr]
    return "\n".join(line[min(indent, len(line)) :] for line in lines)


def extract_fenced_code_blocks(source: str) -> list[tuple[str, str]]:
    """Extract every fenced code block in document order as ``(info, body)``."""
    lines = _strip_frontmatter(source).splitlines()
    blocks: list[tuple[str, str]] = []
    in_fence = False
    fence_char = ""
    fence_len = 0
    info = ""
    buf: list[str] = []
    for line in lines:
        if not in_fence:
            match = re.match(r"^\s*(`{3,}|~{3,})(.*)$", line)
            if match:
                in_fence = True
                fence_char = match.group(1)[0]
                fence_len = len(match.group(1))
                info = match.group(2).strip()
                buf = []
            continue
        match = re.match(r"^\s*(`{3,}|~{3,})\s*$", line)
        if (
            match
            and match.group(1)[0] == fence_char
            and len(match.group(1)) >= fence_len
        ):
            blocks.append((info, _dedent(buf)))
            in_fence = False
            continue
        buf.append(line)
    return blocks


def _strip_fenced_code_blocks(source: str) -> str:
    lines = _strip_frontmatter(source).splitlines()
    out: list[str] = []
    in_fence = False
    fence_char = ""
    fence_len = 0
    for line in lines:
        if not in_fence:
            match = re.match(r"^\s*(`{3,}|~{3,})", line)
            if match:
                in_fence = True
                fence_char = match.group(1)[0]
                fence_len = len(match.group(1))
                continue
            out.append(line)
            continue
        match = re.match(r"^\s*(`{3,}|~{3,})\s*$", line)
        if (
            match
            and match.group(1)[0] == fence_char
            and len(match.group(1)) >= fence_len
        ):
            in_fence = False
    return "\n".join(out)


def _strip_prose_markdown(segment: str) -> str:
    segment = re.sub(r"!\[([^\]]*)\]\([^)]*\)", r"\1", segment)
    segment = re.sub(r"\[([^\]]+)\]\([^)]*\)", r"\1", segment)
    segment = re.sub(r"\*\*([^*]+)\*\*", r"\1", segment)
    segment = re.sub(r"__([^_]+)__", r"\1", segment)
    segment = re.sub(r"(?<!\*)\*([^*]+)\*(?!\*)", r"\1", segment)
    segment = re.sub(r"<[^>]+>", "", segment)
    return segment


def _strip_markdown_inline(text: str) -> str:
    # Replace inline code spans with placeholders first so literal `<...>` and
    # `__...__` inside code stay intact while links around code spans
    # (for example `[`foo`](/guides/x/)`) still match as a whole.
    code_spans: list[str] = []

    def _stash(match: re.Match[str]) -> str:
        index = len(code_spans)
        code_spans.append(match.group(2))
        return f"\x00CODE{index}\x00"

    masked = re.sub(r"(`+)([^`]+?)\1", _stash, text)
    stripped = _strip_prose_markdown(masked)
    for index, span in enumerate(code_spans):
        stripped = stripped.replace(f"\x00CODE{index}\x00", span)
    return stripped.strip()


def github_slug(text: str, seen: dict[str, int]) -> str:
    """Compute the GitHub/Starlight anchor slug for an English heading."""
    cleaned: list[str] = []
    for ch in _strip_markdown_inline(text).lower():
        if ch in (" ", "-", "_"):
            cleaned.append(ch)
        else:
            category = unicodedata.category(ch)
            if category[0] in ("L", "M", "N"):
                cleaned.append(ch)
    base = "".join(cleaned).replace(" ", "-")
    count = seen.get(base, 0)
    seen[base] = count + 1
    return base if count == 0 else f"{base}-{count}"


def extract_english_headings(source: str) -> list[tuple[int, str]]:
    """Return ``[(level, slug), ...]`` for all H2-H6 headings in an English page."""
    prose = _strip_fenced_code_blocks(source)
    seen: dict[str, int] = {}
    headings: list[tuple[int, str]] = []
    for line in prose.splitlines():
        match = re.match(r"^(#{2,6})\s+(.+?)\s*$", line)
        if not match:
            continue
        headings.append((len(match.group(1)), github_slug(match.group(2), seen)))
    return headings


def _needs_backticked_heading_id(slug: str) -> bool:
    return "--" in slug or "__" in slug


def _format_explicit_heading_id(slug: str) -> str:
    return f"`[#{slug}]`" if _needs_backticked_heading_id(slug) else f"[#{slug}]"


def extract_translated_headings(source: str) -> list[tuple[int, str | None, bool]]:
    """Return ``[(level, explicit_slug_or_none, backticked), ...]`` for H2-H6 headings."""
    prose = _strip_fenced_code_blocks(source)
    headings: list[tuple[int, str | None, bool]] = []
    for line in prose.splitlines():
        match = re.match(r"^(#{2,6})\s+(.+?)\s*$", line)
        if not match:
            continue
        id_match = re.search(r"\s+(`?)\[#([A-Za-z0-9_-]+)\]\1\s*$", match.group(2))
        if id_match:
            headings.append(
                (len(match.group(1)), id_match.group(2), id_match.group(1) == "`")
            )
        else:
            headings.append((len(match.group(1)), None, False))
    return headings


def extract_snippet_embeds(source: str, rel_path: str) -> list[tuple[str, str, str]]:
    """Extract ``<Code code={ident} ... />`` embeds resolved relative to docs root."""
    imports: dict[str, str] = {}
    page_dir = posixpath.dirname(rel_path)
    for match in re.finditer(
        r"^import\s+([A-Za-z_$][\w$]*)\s+from\s+['\"]([^'\"]+)['\"]\s*;?",
        source,
        re.MULTILINE,
    ):
        ident, spec = match.group(1), match.group(2)
        if spec.startswith("."):
            parts = spec.split("?", 1)
            resolved = posixpath.normpath(posixpath.join(page_dir, parts[0]))
            imports[ident] = f"{resolved}?{parts[1]}" if len(parts) == 2 else resolved
        else:
            imports[ident] = spec

    prose = _strip_fenced_code_blocks(source)
    embeds: list[tuple[str, str, str]] = []
    for match in re.finditer(r"<Code\b([^>]*?)\/>", prose, re.DOTALL):
        attrs = match.group(1)
        code_attr = re.search(r"\bcode=\{([A-Za-z_$][\w$]*)\}", attrs)
        if not code_attr:
            continue
        lang_attr = re.search(r'\blang=["\']([^"\']+)["\']', attrs)
        title_attr = re.search(r'\btitle=["\']([^"\']+)["\']', attrs)
        embeds.append(
            (
                imports.get(code_attr.group(1), f"unresolved:{code_attr.group(1)}"),
                lang_attr.group(1) if lang_attr else "",
                title_attr.group(1) if title_attr else "",
            )
        )
    return embeds


def extract_inline_commands(source: str) -> list[str]:
    """Extract sorted inline CLI commands from non-code prose."""
    prose = _strip_fenced_code_blocks(source)
    commands: list[str] = []
    for match in re.finditer(r"(?<!`)(`+)([^`\n]+?)\1(?!`)", prose):
        code = match.group(2).strip()
        if _COMMAND_PREFIX_RE.match(code):
            commands.append(code)
    return sorted(commands)


def find_unlocalized_internal_links(source: str, locale_key: str) -> list[str]:
    """Return internal Markdown links missing the ``/{locale_key}/`` prefix."""
    prose = _strip_fenced_code_blocks(source)
    expected_prefix = f"/{locale_key}/"
    bad: list[str] = []
    for match in re.finditer(r"\]\((\/[^)\s]*)\)", prose):
        href = match.group(1)
        if href == f"/{locale_key}" or href.startswith(expected_prefix):
            continue
        if any(
            href == prefix or href.startswith(prefix)
            for prefix in _NON_LOCALIZED_LINK_PREFIXES
        ):
            continue
        bad.append(href)
    return bad


def find_missing_relative_imports(source: str, file_path: Path) -> list[str]:
    """Return relative ES/MDX import specifiers that do not resolve on disk."""
    missing: list[str] = []
    for match in re.finditer(
        r"^import\s+[\s\S]*?\s+from\s+['\"](\.[^'\"]+)['\"]\s*;?",
        source,
        re.MULTILINE,
    ):
        spec = match.group(1).split("?", 1)[0]
        target = (file_path.parent / spec).resolve()
        if not target.exists():
            missing.append(match.group(1))
    return missing


def check_translation_parity(
    *,
    english_source: str,
    english_rel: str,
    translated_source: str,
    translated_rel: str,
    locale_key: str,
    translated_path: Path,
) -> list[str]:
    """Verify code blocks, snippet embeds, commands, headings, links, imports, and em-dashes."""
    errors: list[str] = []
    if EM_DASH in translated_source:
        errors.append(f"{translated_rel}: contains forbidden em-dash (U+2014)")

    en_blocks = extract_fenced_code_blocks(english_source)
    tr_blocks = extract_fenced_code_blocks(translated_source)
    if len(en_blocks) != len(tr_blocks):
        errors.append(
            f"{translated_rel}: fenced code block count mismatch "
            f"(expected {len(en_blocks)}, got {len(tr_blocks)})"
        )
    else:
        for index, (en_block, tr_block) in enumerate(
            zip(en_blocks, tr_blocks, strict=True), 1
        ):
            if en_block[0] != tr_block[0]:
                errors.append(
                    f"{translated_rel}: code block #{index} fence info mismatch "
                    f"(expected {en_block[0]!r}, got {tr_block[0]!r})"
                )
            if en_block[1] != tr_block[1]:
                errors.append(
                    f"{translated_rel}: code block #{index} body differs from {english_rel}"
                )

    en_embeds = extract_snippet_embeds(english_source, english_rel)
    tr_embeds = extract_snippet_embeds(translated_source, translated_rel)
    if en_embeds != tr_embeds:
        errors.append(
            f"{translated_rel}: <Code> snippet embed mismatch "
            f"(expected {en_embeds!r}, got {tr_embeds!r})"
        )

    en_cmds = extract_inline_commands(english_source)
    tr_cmds = extract_inline_commands(translated_source)
    if en_cmds != tr_cmds:
        diff = Counter(en_cmds)
        diff.subtract(Counter(tr_cmds))
        parts = [
            f"missing {cmd!r} (x{count})"
            if count > 0
            else f"extra {cmd!r} (x{-count})"
            for cmd, count in sorted(diff.items())
            if count != 0
        ]
        errors.append(
            f"{translated_rel}: inline command mismatch ({', '.join(parts)})"
        )

    en_headings = extract_english_headings(english_source)
    tr_headings = extract_translated_headings(translated_source)
    if len(en_headings) != len(tr_headings):
        errors.append(
            f"{translated_rel}: heading count mismatch "
            f"(expected {len(en_headings)}, got {len(tr_headings)})"
        )
    else:
        for index, ((en_level, en_slug), (tr_level, tr_slug, tr_backticked)) in enumerate(
            zip(en_headings, tr_headings, strict=True), 1
        ):
            if en_level != tr_level:
                errors.append(
                    f"{translated_rel}: heading #{index} level mismatch "
                    f"(expected h{en_level}, got h{tr_level})"
                )
            needs_backticks = _needs_backticked_heading_id(en_slug)
            if tr_slug != en_slug or (needs_backticks and not tr_backticked):
                if tr_slug is None:
                    got = "missing explicit ID"
                else:
                    got = f"`[#{tr_slug}]`" if tr_backticked else f"[#{tr_slug}]"
                errors.append(
                    f"{translated_rel}: heading #{index} anchor mismatch "
                    f"(expected {_format_explicit_heading_id(en_slug)}, got {got})"
                )

    unlocalized = find_unlocalized_internal_links(translated_source, locale_key)
    if unlocalized:
        errors.append(
            f"{translated_rel}: unlocalized internal links ({', '.join(unlocalized[:5])})"
        )

    if english_rel == "404.md" and f"link: /{locale_key}/" not in translated_source:
        errors.append(
            f"{translated_rel}: hero action link must point to /{locale_key}/"
        )

    missing_imports = find_missing_relative_imports(translated_source, translated_path)
    if missing_imports:
        errors.append(
            f"{translated_rel}: broken relative imports ({', '.join(missing_imports)})"
        )

    return errors


def list_english_doc_pages(docs_root: Path) -> list[str]:
    """Return sorted POSIX paths of English doc pages relative to *docs_root*."""
    if not docs_root.is_dir():
        return []
    locale_set = set(TRANSLATION_LOCALE_KEYS)
    pages: list[str] = []
    for path in docs_root.rglob("*"):
        if not path.is_file() or path.suffix not in (".md", ".mdx"):
            continue
        rel = path.relative_to(docs_root)
        if rel.parts[0] in locale_set or "snippets" in rel.parts:
            continue
        pages.append(rel.as_posix())
    return sorted(pages)


def load_source_hashes(repo_root: Path) -> dict[str, dict[str, str]]:
    """Read ``docs/src/content/i18n/source-hashes.json``, or empty dict if absent."""
    path = repo_root / SOURCE_HASHES_FILE
    if not path.exists():
        return {}
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as err:
        raise ReleaseError(f"cannot read {SOURCE_HASHES_FILE}: {err}") from err
    if not isinstance(raw, dict):
        raise ReleaseError(f"{SOURCE_HASHES_FILE} must be a JSON object")
    parsed: dict[str, dict[str, str]] = {}
    for page, locales in raw.items():
        if not isinstance(page, str) or not isinstance(locales, dict):
            raise ReleaseError(
                f"{SOURCE_HASHES_FILE} entry for {page!r} must map locale keys to hashes"
            )
        parsed[page] = {
            str(locale_key): str(digest)
            for locale_key, digest in locales.items()
            if isinstance(locale_key, str) and isinstance(digest, str)
        }
    return parsed


def write_source_hashes(
    repo_root: Path, hashes: dict[str, dict[str, str]]
) -> None:
    """Write ``source-hashes.json`` deterministically with sorted keys."""
    path = repo_root / SOURCE_HASHES_FILE
    path.parent.mkdir(parents=True, exist_ok=True)
    ordered = {
        page: {
            locale_key: hashes[page][locale_key]
            for locale_key in TRANSLATION_LOCALE_KEYS
            if locale_key in hashes[page]
        }
        for page in sorted(hashes)
    }
    path.write_text(
        json.dumps(ordered, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )


def plan_translation_sync(repo_root: Path) -> TranslationPlan:
    """Find every missing, outdated, or orphaned translation in *repo_root*."""
    docs_root = repo_root / USER_DOCS_PREFIX
    english_pages = list_english_doc_pages(docs_root)
    english_set = set(english_pages)
    recorded = load_source_hashes(repo_root)

    stale: list[TranslationTarget] = []
    for page in english_pages:
        en_content = (docs_root / page).read_text(encoding="utf-8")
        en_hash = _sha256_text(en_content)
        page_hashes = recorded.get(page, {})
        for spec in LOCALE_SPECS:
            target_path = docs_root / spec.key / page
            is_new = not target_path.exists()
            if is_new or page_hashes.get(spec.key) != en_hash:
                stale.append(
                    TranslationTarget(
                        page=page,
                        locale=spec,
                        english_sha256=en_hash,
                        is_new=is_new,
                    )
                )

    orphans: list[OrphanTranslation] = []
    for spec in LOCALE_SPECS:
        locale_root = docs_root / spec.key
        if not locale_root.is_dir():
            continue
        for path in sorted(locale_root.rglob("*")):
            if not path.is_file() or path.suffix not in (".md", ".mdx"):
                continue
            rel = path.relative_to(locale_root)
            if "snippets" in rel.parts:
                continue
            page = rel.as_posix()
            if page not in english_set:
                orphans.append(OrphanTranslation(page=page, locale=spec))

    return TranslationPlan(stale=tuple(stale), orphans=tuple(orphans))


def _remove_orphan(repo_root: Path, orphan: OrphanTranslation) -> None:
    docs_root = repo_root / USER_DOCS_PREFIX
    locale_root = docs_root / orphan.locale.key
    target = locale_root / orphan.page
    if target.exists():
        target.unlink()
    parent = target.parent
    while parent != locale_root and parent.exists():
        try:
            parent.rmdir()
        except OSError:
            break
        parent = parent.parent


def _restore_file(path: Path, locale_root: Path, previous: bytes | None) -> None:
    """Restore *path* to *previous* bytes, or remove it if it did not exist."""
    if previous is not None:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(previous)
        return
    if path.exists():
        path.unlink()
    parent = path.parent
    while parent != locale_root and parent.exists():
        try:
            parent.rmdir()
        except OSError:
            break
        parent = parent.parent


def _format_expected_headings(english_source: str) -> str:
    headings = extract_english_headings(english_source)
    if not headings:
        return "   (none)"
    return "\n".join(
        f"   - {'#' * level} ... {_format_explicit_heading_id(slug)}"
        for level, slug in headings
    )


class _ClaudeRunError(ReleaseError):
    """Raised when the Claude CLI itself fails, distinct from parity errors."""


class _SyncGuard:
    """Thread-safe budget and outage guard for concurrent translation runs."""

    def __init__(
        self,
        *,
        time_budget_seconds: float,
        per_run_timeout_seconds: float,
        clock: Callable[[], float],
        max_consecutive_claude_failures: int,
    ) -> None:
        self._lock = threading.Lock()
        self._clock = clock
        self._deadline = clock() + max(0.0, time_budget_seconds)
        self._per_run_timeout = per_run_timeout_seconds
        self._max_failures = max_consecutive_claude_failures
        self._consecutive_claude_failures = 0
        self._abort_reason: str | None = None

    def next_run_timeout(self) -> tuple[float | None, str | None]:
        """Return ``(timeout_seconds, None)`` if a run may start, else ``(None, reason)``."""
        with self._lock:
            if self._abort_reason is not None:
                return None, self._abort_reason
            remaining = self._deadline - self._clock()
            if remaining <= 0:
                return (
                    None,
                    "skipped: translation sync time budget reached; remaining "
                    "pages will sync on the next run",
                )
            return min(self._per_run_timeout, remaining), None

    def record_claude_success(self) -> None:
        with self._lock:
            self._consecutive_claude_failures = 0

    def record_claude_failure(self) -> None:
        with self._lock:
            self._consecutive_claude_failures += 1
            if (
                self._abort_reason is None
                and self._consecutive_claude_failures >= self._max_failures
            ):
                self._abort_reason = (
                    f"skipped: stopped after {self._max_failures} consecutive "
                    f"Claude CLI failures"
                )


def _invoke_claude(
    prompt: str, *, repo_root: Path, activity: str, timeout: float
) -> None:
    try:
        run_claude(
            prompt,
            allowed_tools="Read Edit Write",
            permission_mode="acceptEdits",
            cwd=repo_root,
            json_schema=_TRANSLATION_SCHEMA,
            activity=activity,
            tools="Read Edit Write",
            timeout=timeout,
        )
    except ClaudeTimeoutError:
        raise
    except ReleaseError as err:
        raise _ClaudeRunError(str(err)) from err


def _translate_one(
    repo_root: Path,
    target: TranslationTarget,
    guard: _SyncGuard,
    initial_timeout: float,
) -> TranslationTarget:
    docs_root = repo_root / USER_DOCS_PREFIX
    english_path = docs_root / target.page
    target_path = docs_root / target.locale.key / target.page
    target_path.parent.mkdir(parents=True, exist_ok=True)

    english_source = english_path.read_text(encoding="utf-8")
    action = "create this new translation" if target.is_new else "update in place"
    read_existing = (
        "" if target.is_new else f" and the existing `{target.repo_path}`"
    )
    prompt = _TRANSLATE_PROMPT.format(
        english_path=f"{USER_DOCS_PREFIX}{target.page}",
        target_path=target.repo_path,
        action=action,
        locale_name=target.locale.name,
        locale_key=target.locale.key,
        locale_bcp47=target.locale.bcp47,
        style_note=target.locale.style_note,
        read_existing=read_existing,
        headings=_format_expected_headings(english_source),
    )
    console.print(
        f"Asking Claude to translate {target.page} into {target.locale.key}..."
    )
    _invoke_claude(
        prompt,
        repo_root=repo_root,
        activity=f"translating {target.page} ({target.locale.key})",
        timeout=initial_timeout,
    )
    guard.record_claude_success()

    if not target_path.exists():
        raise ReleaseError(
            f"Claude finished translating {target.page} into {target.locale.key}, "
            f"but '{target.repo_path}' does not exist."
        )

    translated_source = target_path.read_text(encoding="utf-8")
    errors = check_translation_parity(
        english_source=english_source,
        english_rel=target.page,
        translated_source=translated_source,
        translated_rel=target.translated_rel,
        locale_key=target.locale.key,
        translated_path=target_path,
    )
    if errors:
        repair_timeout, stop_reason = guard.next_run_timeout()
        if stop_reason is not None or repair_timeout is None:
            raise ReleaseError(
                f"translation '{target.repo_path}' failed parity checks and "
                f"repair was {stop_reason}:\n"
                + "\n".join(f"- {error}" for error in errors)
            )
        console.print(
            f"[yellow]{target.translated_rel} failed parity check; asking Claude "
            f"to repair {len(errors)} issue(s)...[/yellow]"
        )
        repair_prompt = _REPAIR_PROMPT.format(
            target_path=target.repo_path,
            english_path=f"{USER_DOCS_PREFIX}{target.page}",
            errors="\n".join(f"- {error}" for error in errors),
            locale_name=target.locale.name,
        )
        _invoke_claude(
            repair_prompt,
            repo_root=repo_root,
            activity=f"repairing {target.translated_rel}",
            timeout=repair_timeout,
        )
        guard.record_claude_success()
        translated_source = target_path.read_text(encoding="utf-8")
        errors = check_translation_parity(
            english_source=english_source,
            english_rel=target.page,
            translated_source=translated_source,
            translated_rel=target.translated_rel,
            locale_key=target.locale.key,
            translated_path=target_path,
        )
        if errors:
            raise ReleaseError(
                f"translation '{target.repo_path}' still fails parity checks:\n"
                + "\n".join(f"- {error}" for error in errors)
            )
    return target


def _translate_one_resilient(
    repo_root: Path,
    target: TranslationTarget,
    previous: bytes | None,
    guard: _SyncGuard,
) -> TranslationTarget | TranslationFailure:
    """Translate *target*, restoring its prior file state if it fails."""
    timeout, stop_reason = guard.next_run_timeout()
    if stop_reason is not None or timeout is None:
        return TranslationFailure(target=target, reason=stop_reason or "skipped")

    docs_root = repo_root / USER_DOCS_PREFIX
    locale_root = docs_root / target.locale.key
    target_path = locale_root / target.page
    try:
        return _translate_one(repo_root, target, guard, timeout)
    except _ClaudeRunError as err:
        guard.record_claude_failure()
        _restore_file(target_path, locale_root, previous)
        console.print(
            f"[yellow]Leaving {target.translated_rel} for the next run: "
            f"{escape(str(err))}[/yellow]"
        )
        return TranslationFailure(target=target, reason=str(err))
    except ReleaseError as err:
        _restore_file(target_path, locale_root, previous)
        console.print(
            f"[yellow]Leaving {target.translated_rel} for the next run: "
            f"{escape(str(err))}[/yellow]"
        )
        return TranslationFailure(target=target, reason=str(err))


def sync_translations(
    repo_root: Path,
    plan: TranslationPlan,
    *,
    time_budget_seconds: float = _SYNC_TIME_BUDGET_SECONDS,
    per_run_timeout_seconds: float = _PER_TRANSLATION_TIMEOUT_SECONDS,
    clock: Callable[[], float] = time.monotonic,
    max_consecutive_claude_failures: int = _MAX_CONSECUTIVE_CLAUDE_FAILURES,
) -> TranslationSyncResult:
    """Update every stale translation and remove every orphan in *plan*.

    Failures are collected per target: failed targets are restored to their
    prior state on disk and left out of ``source-hashes.json``, while every
    target that passes verification is kept and recorded so partial progress
    and earlier docs or video updates reach the pull request. Consecutive
    Claude CLI failures or exceeding *time_budget_seconds* stops queueing new
    runs, and each run is capped to *per_run_timeout_seconds* or the remaining
    budget so in-flight runs cannot push past the job deadline.
    """
    if plan.is_empty:
        return TranslationSyncResult()

    docs_root = repo_root / USER_DOCS_PREFIX
    em_dashes_before = em_dash_lines(repo_root)
    for orphan in plan.orphans:
        _remove_orphan(repo_root, orphan)

    snapshots: dict[TranslationTarget, bytes | None] = {}
    for target in plan.stale:
        target_path = docs_root / target.locale.key / target.page
        snapshots[target] = target_path.read_bytes() if target_path.exists() else None

    guard = _SyncGuard(
        time_budget_seconds=time_budget_seconds,
        per_run_timeout_seconds=per_run_timeout_seconds,
        clock=clock,
        max_consecutive_claude_failures=max_consecutive_claude_failures,
    )

    succeeded: list[TranslationTarget] = []
    failed: list[TranslationFailure] = []
    if plan.stale:
        with ThreadPoolExecutor(max_workers=_TRANSLATION_CONCURRENCY) as pool:
            futures = [
                pool.submit(
                    _translate_one_resilient,
                    repo_root,
                    target,
                    snapshots[target],
                    guard,
                )
                for target in plan.stale
            ]
        for future in futures:
            outcome = future.result()
            if isinstance(outcome, TranslationFailure):
                failed.append(outcome)
            else:
                succeeded.append(outcome)

    if succeeded:
        reword_timeout, stop_reason = guard.next_run_timeout()
        if stop_reason is None and reword_timeout is not None:
            try:
                reword_added_em_dashes(
                    em_dashes_before, repo_root, timeout=reword_timeout
                )
            except ReleaseError as err:
                console.print(
                    f"[yellow]Em-dash cleanup left unresolved lines: "
                    f"{escape(str(err))}[/yellow]"
                )

    for locale_key in TRANSLATION_LOCALE_KEYS:
        duplicated = docs_root / locale_key / "guides" / "snippets"
        if duplicated.exists():
            console.print(
                f"[yellow]Removing forbidden duplicated directory "
                f"'{USER_DOCS_PREFIX}{locale_key}/guides/snippets'.[/yellow]"
            )
            shutil.rmtree(duplicated)

    verified: list[TranslationTarget] = []
    for target in succeeded:
        english_source = (docs_root / target.page).read_text(encoding="utf-8")
        locale_root = docs_root / target.locale.key
        target_path = locale_root / target.page
        translated_source = target_path.read_text(encoding="utf-8")
        errors = check_translation_parity(
            english_source=english_source,
            english_rel=target.page,
            translated_source=translated_source,
            translated_rel=target.translated_rel,
            locale_key=target.locale.key,
            translated_path=target_path,
        )
        if errors:
            _restore_file(target_path, locale_root, snapshots[target])
            reason = "failed parity after em-dash cleanup: " + "; ".join(errors)
            console.print(
                f"[yellow]Leaving {target.translated_rel} for the next run: "
                f"{escape(reason)}[/yellow]"
            )
            failed.append(TranslationFailure(target=target, reason=reason))
            continue
        verified.append(target)

    if verified or plan.orphans:
        english_set = set(list_english_doc_pages(docs_root))
        hashes = {
            page: dict(locales)
            for page, locales in load_source_hashes(repo_root).items()
            if page in english_set
        }
        for target in verified:
            hashes.setdefault(target.page, {})[target.locale.key] = (
                target.english_sha256
            )
        write_source_hashes(repo_root, hashes)

    return TranslationSyncResult(
        updated=tuple(verified),
        removed=plan.orphans,
        failed=tuple(failed),
    )
