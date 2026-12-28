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
 * Localized prefixes for scrollable table region labels.
 * @type {Record<string, { named: (cols: string) => string; generic: string }>}
 */
const TABLE_LABELS = {
	en: { named: (cols) => `Table: ${cols}`, generic: 'Table' },
	fr: { named: (cols) => `Tableau : ${cols}`, generic: 'Tableau' },
	es: { named: (cols) => `Tabla: ${cols}`, generic: 'Tabla' },
	'zh-hant': { named: (cols) => `表格：${cols}`, generic: '表格' },
	'zh-hans': { named: (cols) => `表格：${cols}`, generic: '表格' },
	ja: { named: (cols) => `表: ${cols}`, generic: '表' },
	ko: { named: (cols) => `표: ${cols}`, generic: '표' },
};

/**
 * Infers the Starlight locale key from a content file path.
 * @param {string | undefined} filePath
 * @returns {string}
 */
function localeFromFilePath(filePath) {
	if (!filePath) return 'en';
	const normalized = filePath.replaceAll('\\', '/');
	const match = /\/content\/docs\/(fr|es|zh-hant|zh-hans|ja|ko)\//i.exec(normalized);
	return match ? match[1].toLowerCase() : 'en';
}

/**
 * The name of a table's scroll region, from its column headers.
 * @param {Element} table
 * @param {string} [locale]
 */
export function tableRegionLabel(table, locale = 'en') {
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
	const labels = TABLE_LABELS[locale.toLowerCase()] ?? TABLE_LABELS.en;
	return named.length ? labels.named(named.join(', ')) : labels.generic;
}

/**
 * Wraps every table among the descendants of `parent`. The walk descends into
 * any node with children, so it also reaches tables inside MDX components
 * such as `<details>` and `<Tabs>` (`mdxJsxFlowElement` nodes, not elements).
 * @param {{ children: RootContent[] }} parent
 * @param {string} locale
 */
function wrapTables(parent, locale) {
	parent.children = parent.children.map((child) => {
		if (child.type === 'element' && child.tagName === 'table') return scrollRegion(child, locale);
		if ('children' in child) wrapTables(child, locale);
		return child;
	});
}

/**
 * A focusable region named after the table, which scrolls the table.
 * @param {Element} table
 * @param {string} locale
 * @returns {Element}
 */
function scrollRegion(table, locale) {
	return {
		type: 'element',
		tagName: 'div',
		properties: {
			className: ['table-scroll'],
			role: 'region',
			tabIndex: 0,
			ariaLabel: tableRegionLabel(table, locale),
		},
		children: [table],
	};
}

export function rehypeScrollableTables() {
	/** @param {Root} tree @param {{ path?: string }} [file] */
	return (tree, file) => wrapTables(tree, localeFromFilePath(file?.path));
}
