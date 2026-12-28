import assert from 'node:assert/strict';
import { test } from 'node:test';
import type { Element, Root } from 'hast';
import { rehypeScrollableTables, tableRegionLabel } from './rehypeScrollableTables.mjs';

const text = (value: string) => ({ type: 'text' as const, value });
const element = (tagName: string, children: Element['children'] = []): Element => ({
	type: 'element',
	tagName,
	properties: {},
	children,
});
// An MDX component such as `<details>`, as @astrojs/mdx hands it to rehype.
// hast types know it only with the MDX augmentation, hence the cast.
const mdxComponent = (name: string, children: Element['children']) =>
	({ type: 'mdxJsxFlowElement', name, attributes: [], children }) as unknown as Element;
const table = (...headers: string[]) =>
	element('table', [
		element('thead', [element('tr', headers.map((header) => element('th', [text(header)])))]),
		element('tbody', [element('tr', [element('td', [text('cell')])])]),
	]);

test('a table region is named after its column headers', () => {
	assert.equal(tableRegionLabel(table('Page', 'Address', 'What it is')), 'Table: Page, Address, What it is');
});

test('a table with empty headers gets a generic name', () => {
	assert.equal(tableRegionLabel(table('', ' ')), 'Table');
});

test('every table, nested ones included, is wrapped in a focusable named region', () => {
	const nested = table('Key');
	const tree: Root = { type: 'root', children: [table('Name'), element('section', [nested])] };

	rehypeScrollableTables()(tree);

	const [first, section] = tree.children as Element[];
	assert.equal(first.tagName, 'div');
	assert.deepEqual(first.properties, {
		className: ['table-scroll'],
		role: 'region',
		tabIndex: 0,
		ariaLabel: 'Table: Name',
	});
	assert.equal((first.children[0] as Element).tagName, 'table');
	const wrapper = section.children[0] as Element;
	assert.equal(wrapper.properties.ariaLabel, 'Table: Key');
	assert.equal(wrapper.children[0], nested);
});

test('a table inside an MDX component is wrapped too', () => {
	const nested = table('Press');
	const component = mdxComponent('details', [element('p'), nested]);
	const tree: Root = { type: 'root', children: [component] };

	rehypeScrollableTables()(tree);

	const wrapper = component.children[1] as Element;
	assert.equal(wrapper.properties.ariaLabel, 'Table: Press');
	assert.equal(wrapper.children[0], nested);
});

test('table region labels localize based on file path locale', () => {
	const frTree: Root = { type: 'root', children: [table('Page', 'Adresse')] };
	rehypeScrollableTables()(frTree, { path: '/docs/src/content/docs/fr/quickstart.mdx' });
	assert.equal((frTree.children[0] as Element).properties.ariaLabel, 'Tableau : Page, Adresse');

	const esTree: Root = { type: 'root', children: [table('Página', 'Dirección')] };
	rehypeScrollableTables()(esTree, { path: '/docs/src/content/docs/es/quickstart.mdx' });
	assert.equal((esTree.children[0] as Element).properties.ariaLabel, 'Tabla: Página, Dirección');

	const koTree: Root = { type: 'root', children: [table('페이지', '주소')] };
	rehypeScrollableTables()(koTree, { path: '/docs/src/content/docs/ko/quickstart.mdx' });
	assert.equal((koTree.children[0] as Element).properties.ariaLabel, '표: 페이지, 주소');
});
