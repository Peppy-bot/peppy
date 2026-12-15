// @ts-check
/**
 * Rehype plugin that wraps every Markdown table in a scroll region: a `<div>`
 * that scrolls a wide table on its own, is focusable so keyboard users can
 * scroll it, and is named after the table's column headers so screen reader
 * users know which table the region holds.
 */

/** @typedef {import('hast').Root} Root */
/** @typedef {import('hast').Element} Element */
/** @typedef {import('hast').RootContent} RootContent */

/**
 * The text of a node and its descendants.
 * @param {RootContent | Root} node
 * @returns {string}
 */
function textOf(node) {
	if (node.type === 'text') return node.value;
	if ('children' in node) return node.children.map(textOf).join('');
	return '';
}

/**
 * The name of a table's scroll region, from its column headers.
 * @param {Element} table
 */
export function tableRegionLabel(table) {
	/** @type {string[]} */
	const headers = [];
	/** @param {Element} element */
	const collect = (element) => {
		for (const child of element.children) {
			if (child.type !== 'element') continue;
			if (child.tagName === 'th') headers.push(textOf(child).trim());
			else if (child.tagName === 'thead' || child.tagName === 'tr') collect(child);
		}
	};
	collect(table);
	const named = headers.filter(Boolean);
	return named.length ? `Table: ${named.join(', ')}` : 'Table';
}

/**
 * Wraps every table among the descendants of `parent`. The walk descends into
 * any node with children, so it also reaches tables inside MDX components
 * such as `<details>` and `<Tabs>` (`mdxJsxFlowElement` nodes, not elements).
 * @param {{ children: RootContent[] }} parent
 */
function wrapTables(parent) {
	parent.children = parent.children.map((child) => {
		if (child.type === 'element' && child.tagName === 'table') return scrollRegion(child);
		if ('children' in child) wrapTables(child);
		return child;
	});
}

/**
 * A focusable region named after the table, which scrolls the table.
 * @param {Element} table
 * @returns {Element}
 */
function scrollRegion(table) {
	return {
		type: 'element',
		tagName: 'div',
		properties: {
			className: ['table-scroll'],
			role: 'region',
			tabIndex: 0,
			ariaLabel: tableRegionLabel(table),
		},
		children: [table],
	};
}

export function rehypeScrollableTables() {
	/** @param {Root} tree */
	return (tree) => wrapTables(tree);
}
