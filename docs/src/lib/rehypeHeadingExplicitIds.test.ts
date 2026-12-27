import assert from 'node:assert/strict';
import { test } from 'node:test';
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
