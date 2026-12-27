import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { describe, it } from 'node:test';
import { fileURLToPath } from 'node:url';
import {
	checkDocsTreeTranslations,
	checkTranslationParity,
	EM_DASH,
	extractEnglishHeadings,
	extractFencedCodeBlocks,
	extractInlineCommands,
	extractSnippetEmbeds,
	listEnglishDocPages,
	sha256,
	type SourceHashMap,
} from './translations.ts';

const here = dirname(fileURLToPath(import.meta.url));
const docsRoot = resolve(here, '../content/docs');
const hashesPath = resolve(here, '../content/i18n/source-hashes.json');

function writeTreeFile(root: string, rel: string, content: string) {
	const full = join(root, rel);
	mkdirSync(dirname(full), { recursive: true });
	writeFileSync(full, content, 'utf8');
}

describe('translation parity checks', () => {
	it('accepts a valid translation with identical code blocks, shared snippet imports, and commands', () => {
		const english = `---
title: Demo
---

import demoPy from './snippets/demo.py?raw';

Run \`peppy info\` or \`cargo test --locked\`, then see [Quickstart](/quickstart/#step-1-install-peppy) and [Atom](/changelog.xml).

\`\`\`sh title="demo.sh"
peppy stack launch openarm_simulation --with mujoco
\`\`\`

<Code code={demoPy} lang="python" title="demo.py" />
`;

		const french = `---
title: Démo
---

import demoPy from '../../guides/snippets/demo.py?raw';

Lancez \`cargo test --locked\` ou \`peppy info\`, puis consultez le [Démarrage rapide](/fr/quickstart/#step-1-install-peppy) et [Atom](/changelog.xml).

\`\`\`sh title="demo.sh"
peppy stack launch openarm_simulation --with mujoco
\`\`\`

<Code code={demoPy} lang="python" title="demo.py" />
`;

		assert.deepEqual(
			checkTranslationParity({
				englishSource: english,
				englishRelativePath: 'guides/demo.mdx',
				translatedSource: french,
				translatedRelativePath: 'fr/guides/demo.mdx',
				localeKey: 'fr',
			}),
			[]
		);
		assert.equal(extractFencedCodeBlocks(english).length, 1);
		assert.deepEqual(extractSnippetEmbeds(english, 'guides/demo.mdx'), [
			{ resolvedImportPath: 'guides/snippets/demo.py?raw', lang: 'python', title: 'demo.py' },
		]);
		assert.deepEqual(extractInlineCommands(english), ['cargo test --locked', 'peppy info']);
	});

	it('rejects altered code blocks, altered snippet imports, altered commands, missing heading anchors, unlocalized links, and em-dashes', () => {
		const english = `---
title: Demo
---

import demoPy from './snippets/demo.py?raw';

## Getting started

Run \`peppy info\` and read [Guide](/guides/first_node/).

\`\`\`sh
peppy info
\`\`\`

<Code code={demoPy} lang="python" title="demo.py" />
`;

		const broken = `---
title: Démo
---

import demoPy from './snippets/other.py?raw';

### Premiers pas

Exécutez \`peppy status\` ${EM_DASH} lisez [Guide](/guides/first_node/).

\`\`\`sh
peppy status
\`\`\`

<Code code={demoPy} lang="python" title="other.py" />
`;

		const errors = checkTranslationParity({
			englishSource: english,
			englishRelativePath: 'guides/demo.mdx',
			translatedSource: broken,
			translatedRelativePath: 'fr/guides/demo.mdx',
			localeKey: 'fr',
		});
		const combined = errors.join('\n');
		assert.match(combined, /em-dash/);
		assert.match(combined, /code block #1 body differs/);
		assert.match(combined, /<Code> snippet #1 mismatch/);
		assert.match(combined, /inline command mismatch/);
		assert.match(combined, /unlocalized internal links/);
		assert.match(combined, /heading #1 level mismatch/);
		assert.match(combined, /heading #1 anchor mismatch/);
	});

	it('does not fail CI when an author edits only an English page or adds a new English page', () => {
		const root = mkdtempSync(join(tmpdir(), 'peppy-i18n-test-'));
		try {
			const originalEnglish = '---\ntitle: Home\n---\n\n```sh\npeppy info\n```\n';
			const editedEnglish = '---\ntitle: Home\n---\n\n```sh\npeppy info --verbose\n```\n';
			const french = '---\ntitle: Accueil\n---\n\n```sh\npeppy info\n```\n';

			writeTreeFile(root, 'index.md', editedEnglish);
			writeTreeFile(root, 'fr/index.md', french);
			writeTreeFile(root, 'guides/brand_new.mdx', '---\ntitle: New\n---\n\nNew page.\n');

			const hashes: SourceHashMap = {
				'index.md': { fr: sha256(originalEnglish) },
			};
			const result = checkDocsTreeTranslations({ docsRoot: root, sourceHashes: hashes });
			assert.deepEqual(result.errors, []);
			assert.equal(result.checkedInSync, 0);
			assert.equal(result.skippedOutOfDate, 1);
		} finally {
			rmSync(root, { recursive: true, force: true });
		}
	});

	it('fails when snippets are duplicated into a locale directory', () => {
		const root = mkdtempSync(join(tmpdir(), 'peppy-i18n-dup-'));
		try {
			writeTreeFile(root, 'index.md', '---\ntitle: Home\n---\n\nHello.\n');
			writeTreeFile(root, 'ja/guides/snippets/dup.py', 'print(1)\n');
			const result = checkDocsTreeTranslations({ docsRoot: root, sourceHashes: {} });
			assert.match(result.errors.join('\n'), /duplicated snippets directory/);
		} finally {
			rmSync(root, { recursive: true, force: true });
		}
	});

	it('preserves literal <...>, __...__, dollar patterns, and links around inline code in heading slugs', () => {
		const md = [
			'---',
			'title: CLI',
			'---',
			'',
			'## `peppy node add <path>`',
			'### `__init__`',
			'### `--detach`',
			'## [`foo`](/guides/x/)',
			"## The `$&` and `$'` variables",
		].join('\n');
		assert.deepEqual(
			extractEnglishHeadings(md).map((h) => [h.level, h.slug]),
			[
				[2, 'peppy-node-add-path'],
				[3, '__init__'],
				[3, '--detach'],
				[2, 'foo'],
				[2, 'the--and--variables'],
			]
		);

		const translated = [
			'---',
			'title: CLI',
			'---',
			'',
			'## `peppy node add <path>` [#peppy-node-add-path]',
			'### `__init__` `[#__init__]`',
			'### `--detach` `[#--detach]`',
			'## [`foo`](/fr/guides/x/) [#foo]',
			"## Les variables `$&` et `$'` `[#the--and--variables]`",
		].join('\n');
		assert.deepEqual(
			checkTranslationParity({
				englishSource: md,
				englishRelativePath: 'cli.mdx',
				translatedSource: translated,
				translatedRelativePath: 'fr/cli.mdx',
				localeKey: 'fr',
			}),
			[]
		);

		const bareSpecial = [
			'---',
			'title: CLI',
			'---',
			'',
			'## `peppy node add <path>` [#peppy-node-add-path]',
			'### `__init__` [#__init__]',
			'### `--detach`',
			'## [`foo`](/fr/guides/x/) [#foo]',
			"## Les variables `$&` et `$'` `[#the--and--variables]`",
		].join('\n');
		const bareErrors = checkTranslationParity({
			englishSource: md,
			englishRelativePath: 'cli.mdx',
			translatedSource: bareSpecial,
			translatedRelativePath: 'fr/cli.mdx',
			localeKey: 'fr',
		});
		assert.ok(bareErrors.some((e) => e.includes('expected `[#__init__]`, got [#__init__]')));
		assert.ok(bareErrors.some((e) => e.includes('expected `[#--detach]`, got missing explicit ID')));
	});

	it('verifies every in-sync translated docs page matches its English code blocks and commands', () => {
		const sourceHashes = JSON.parse(readFileSync(hashesPath, 'utf8')) as SourceHashMap;
		const englishPages = listEnglishDocPages(docsRoot);
		const result = checkDocsTreeTranslations({ docsRoot, sourceHashes });

		assert.deepEqual(result.errors, []);
		assert.ok(englishPages.length > 0, 'expected English documentation pages');
		assert.ok(
			result.checkedInSync > 0,
			'expected synced translations to be verified for code-block parity'
		);
	});
});
