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
const EXPLICIT_ID_RE = /\s+\[#([A-Za-z0-9_-]+)\]$/;
const CODE_EXPLICIT_ID_RE = /^\[#([A-Za-z0-9_-]+)\]$/;

/** @param {Element} heading */
function applyExplicitId(heading) {
	const children = heading.children;
	if (!children || children.length === 0) return;
	const last = children[children.length - 1];

	// Accept `[#id]` wrapped in inline code (immune to Markdown bold and SmartyPants).
	if (
		children.length >= 2 &&
		last.type === 'element' &&
		last.tagName === 'code' &&
		last.children.length === 1 &&
		last.children[0].type === 'text'
	) {
		const prev = children[children.length - 2];
		if (prev.type === 'text' && /\s+$/.test(prev.value)) {
			const codeMatch = CODE_EXPLICIT_ID_RE.exec(last.children[0].value);
			if (codeMatch) {
				heading.properties = heading.properties ?? {};
				heading.properties.id = codeMatch[1];
				children.pop();
				const trimmed = prev.value.replace(/\s+$/, '');
				if (trimmed) prev.value = trimmed;
				else children.pop();
				return;
			}
		}
	}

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
