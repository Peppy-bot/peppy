// @ts-check
/**
 * Rehype plugin that extracts an explicit `[#id]` suffix at the end of a
 * Markdown or MDX heading and assigns it to `node.properties.id` before Astro's
 * `rehypeHeadingIds` collects headings. Using square brackets keeps the syntax
 * valid in both `.md` and `.mdx` without colliding with JSX expressions.
 */

/** @typedef {import('hast').Root} Root */
/** @typedef {import('hast').Element} Element */
/** @typedef {import('hast').RootContent} RootContent */

const HEADING_RE = /^h[1-6]$/;
const EXPLICIT_ID_RE = /\s+\[#([a-z0-9][a-z0-9_-]*)\]$/;

/** @param {Element} heading */
function applyExplicitId(heading) {
	const children = heading.children;
	if (!children || children.length === 0) return;
	const last = children[children.length - 1];
	if (last.type !== 'text') return;
	const match = EXPLICIT_ID_RE.exec(last.value);
	if (!match) return;

	heading.properties = heading.properties ?? {};
	heading.properties.id = match[1];
	const trimmed = last.value.slice(0, match.index);
	if (trimmed) {
		last.value = trimmed;
	} else {
		children.pop();
	}
}

/** @param {{ children: RootContent[] }} parent */
function walk(parent) {
	for (const child of parent.children) {
		if (child.type === 'element' && HEADING_RE.test(child.tagName)) {
			applyExplicitId(child);
		}
		if ('children' in child && Array.isArray(child.children)) {
			walk(child);
		}
	}
}

export function rehypeHeadingExplicitIds() {
	/** @param {Root} tree */
	return (tree) => walk(tree);
}
