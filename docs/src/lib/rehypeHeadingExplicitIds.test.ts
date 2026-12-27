import assert from 'node:assert/strict';
import { test } from 'node:test';
import { createMarkdownProcessor } from '@astrojs/markdown-remark';
import type { Element, Root } from 'hast';
import { rehypeHeadingExplicitIds } from './rehypeHeadingExplicitIds.mjs';

test('extracts trailing [#id] from headings and strips it from visible text', () => {
	const heading: Element = {
		type: 'element',
		tagName: 'h2',
		properties: {},
		children: [{ type: 'text', value: 'ステップ 1: peppy をインストールする [#step-1-install-peppy]' }],
	};
	const tree: Root = { type: 'root', children: [heading] };

	rehypeHeadingExplicitIds()(tree);

	assert.equal(heading.properties.id, 'step-1-install-peppy');
	assert.deepEqual(heading.children, [{ type: 'text', value: 'ステップ 1: peppy をインストールする' }]);
});

test('handles headings ending with inline code followed by [#id]', () => {
	const heading: Element = {
		type: 'element',
		tagName: 'h3',
		properties: {},
		children: [
			{ type: 'text', value: 'Inspecter avec ' },
			{ type: 'element', tagName: 'code', properties: {}, children: [{ type: 'text', value: 'peppy node info' }] },
			{ type: 'text', value: ' [#inspecting-a-node-with-peppy-node-info]' },
		],
	};
	const tree: Root = { type: 'root', children: [heading] };

	rehypeHeadingExplicitIds()(tree);

	assert.equal(heading.properties.id, 'inspecting-a-node-with-peppy-node-info');
	assert.equal(heading.children.length, 2);
});

test('accepts explicit IDs starting with hyphens or underscores', () => {
	const flagHeading: Element = {
		type: 'element',
		tagName: 'h3',
		properties: {},
		children: [
			{ type: 'element', tagName: 'code', properties: {}, children: [{ type: 'text', value: '--detach' }] },
			{ type: 'text', value: ' [#--detach]' },
		],
	};
	const dunderHeading: Element = {
		type: 'element',
		tagName: 'h3',
		properties: {},
		children: [
			{ type: 'element', tagName: 'code', properties: {}, children: [{ type: 'text', value: '__init__' }] },
			{ type: 'text', value: ' [#__init__]' },
		],
	};
	const tree: Root = { type: 'root', children: [flagHeading, dunderHeading] };

	rehypeHeadingExplicitIds()(tree);

	assert.equal(flagHeading.properties.id, '--detach');
	assert.equal(flagHeading.children.length, 1);
	assert.equal(dunderHeading.properties.id, '__init__');
	assert.equal(dunderHeading.children.length, 1);
});

test('leaves headings without [#id] untouched', () => {
	const heading: Element = {
		type: 'element',
		tagName: 'h2',
		properties: {},
		children: [{ type: 'text', value: 'Step 1: Install peppy' }],
	};
	const tree: Root = { type: 'root', children: [heading] };

	rehypeHeadingExplicitIds()(tree);

	assert.equal(heading.properties.id, undefined);
	assert.deepEqual(heading.children, [{ type: 'text', value: 'Step 1: Install peppy' }]);
});

test('does not strip a standalone `[#id]` heading with no title text', () => {
	const heading: Element = {
		type: 'element',
		tagName: 'h2',
		properties: {},
		children: [
			{ type: 'element', tagName: 'code', properties: {}, children: [{ type: 'text', value: '[#only]' }] },
		],
	};
	const tree: Root = { type: 'root', children: [heading] };

	rehypeHeadingExplicitIds()(tree);

	assert.equal(heading.properties.id, undefined);
	assert.equal(heading.children.length, 1);
});

test('preserves backticked `[#id]` with `--` and `__` through the Astro Markdown processor', async () => {
	const processor = await createMarkdownProcessor({
		rehypePlugins: [rehypeHeadingExplicitIds],
	});
	const rendered = await processor.render(
		[
			'## `--detach` `[#--detach]`',
			'',
			'### `__init__` `[#__init__]`',
			'',
			'## Construire et exécuter `[#build--run]`',
			'',
			'## Normal [#normal-slug]',
		].join('\n')
	);

	assert.deepEqual(
		rendered.metadata.headings.map((h) => ({ depth: h.depth, slug: h.slug, text: h.text })),
		[
			{ depth: 2, slug: '--detach', text: '--detach' },
			{ depth: 3, slug: '__init__', text: '__init__' },
			{ depth: 2, slug: 'build--run', text: 'Construire et exécuter' },
			{ depth: 2, slug: 'normal-slug', text: 'Normal' },
		]
	);
	assert.doesNotMatch(rendered.code, /\[#/);
	assert.match(rendered.code, /<h2 id="--detach"><code>--detach<\/code><\/h2>/);
	assert.match(rendered.code, /<h3 id="__init__"><code>__init__<\/code><\/h3>/);
	assert.match(rendered.code, /<h2 id="build--run">Construire et exécuter<\/h2>/);
});
