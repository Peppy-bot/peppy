import { createHash } from 'node:crypto';
import { existsSync, readdirSync, readFileSync } from 'node:fs';
import { dirname, posix, relative, resolve, sep } from 'node:path';
import { NON_DEFAULT_LOCALE_KEYS } from './locale.ts';

export const EM_DASH = '\u2014';

export type SourceHashMap = Record<string, Record<string, string>>;

export interface FencedCodeBlock {
	info: string;
	body: string;
}

export interface SnippetCodeEmbed {
	resolvedImportPath: string;
	lang: string;
	title: string;
}

export interface HeadingAnchor {
	level: number;
	slug: string | null;
	raw: string;
	backticked?: boolean;
}

function needsBacktickedHeadingId(slug: string): boolean {
	return slug.includes('--') || slug.includes('__');
}

function formatExplicitHeadingId(slug: string): string {
	return needsBacktickedHeadingId(slug) ? `\`[#${slug}]\`` : `[#${slug}]`;
}

function stripProseMarkdown(segment: string): string {
	return segment
		.replace(/!\[([^\]]*)\]\([^)]*\)/g, '$1')
		.replace(/\[([^\]]+)\]\([^)]*\)/g, '$1')
		.replace(/\*\*([^*]+)\*\*/g, '$1')
		.replace(/__([^_]+)__/g, '$1')
		.replace(/(?<!\*)\*([^*]+)\*(?!\*)/g, '$1')
		.replace(/<[^>]+>/g, '');
}

function stripMarkdownInline(text: string): string {
	// Replace inline code spans with placeholders first so literal `<...>` and
	// `__...__` inside code stay intact while links around code spans
	// (e.g. `[`foo`](/guides/x/)`) still match as a whole.
	const codeSpans: string[] = [];
	const masked = text.replace(/(`+)([^`]+?)\1/g, (_full, _ticks: string, body: string) => {
		const idx = codeSpans.length;
		codeSpans.push(body);
		return `\x00CODE${idx}\x00`;
	});
	let stripped = stripProseMarkdown(masked);
	for (let i = 0; i < codeSpans.length; i += 1) {
		stripped = stripped.replaceAll(`\x00CODE${i}\x00`, () => codeSpans[i]);
	}
	return stripped.trim();
}

export function githubSlug(text: string, seen: Map<string, number>): string {
	const cleaned = stripMarkdownInline(text)
		.toLowerCase()
		.replace(/[^\p{L}\p{M}\p{N} _-]/gu, '')
		.replaceAll(' ', '-');
	const count = seen.get(cleaned) ?? 0;
	seen.set(cleaned, count + 1);
	return count === 0 ? cleaned : `${cleaned}-${count}`;
}

export function extractEnglishHeadings(source: string): HeadingAnchor[] {
	const prose = stripFencedCodeBlocks(source);
	const seen = new Map<string, number>();
	const headings: HeadingAnchor[] = [];
	for (const line of prose.split(/\r?\n/)) {
		const match = /^(#{2,6})\s+(.+?)\s*$/.exec(line);
		if (!match) continue;
		headings.push({
			level: match[1].length,
			slug: githubSlug(match[2], seen),
			raw: match[2],
		});
	}
	return headings;
}

export function extractTranslatedHeadings(source: string): HeadingAnchor[] {
	const prose = stripFencedCodeBlocks(source);
	const headings: HeadingAnchor[] = [];
	for (const line of prose.split(/\r?\n/)) {
		const match = /^(#{2,6})\s+(.+?)\s*$/.exec(line);
		if (!match) continue;
		const idMatch = /\s+(`?)\[#([A-Za-z0-9_-]+)\]\1\s*$/.exec(match[2]);
		headings.push({
			level: match[1].length,
			slug: idMatch ? idMatch[2] : null,
			raw: match[2],
			backticked: idMatch ? idMatch[1] === '`' : false,
		});
	}
	return headings;
}

const NON_LOCALIZED_PREFIXES = ['/releases/', '/changelog.xml', '/llms.txt', '/llms-full.txt', '/llms-small.txt'];

const COMMAND_PREFIX_RE =
	/^(?:peppy|curl|cargo|uv|git|pixi|docker|podman|sudo|apt|apt-get|systemctl|journalctl|cd|source|mkdir|chmod|tail|cat|ls|cp|rm|mv|export|python3?|pytest|npm|npx|ros2|colcon|rosdep|apptainer)\b/;

export function sha256(content: string): string {
	return createHash('sha256').update(content, 'utf8').digest('hex');
}

function stripFrontmatter(source: string): string {
	return source.replace(/^---\r?\n[\s\S]*?\r?\n---\r?\n?/, '');
}

function dedent(lines: string[]): string {
	const nonEmpty = lines.filter((line) => line.trim().length > 0);
	if (nonEmpty.length === 0) return lines.join('\n');
	const indent = Math.min(...nonEmpty.map((line) => (/^[ \t]*/.exec(line)?.[0].length ?? 0)));
	return lines.map((line) => line.slice(Math.min(indent, line.length))).join('\n');
}

/**
 * Extracts every fenced code block in document order, normalizing only common
 * leading container indentation (such as inside `<Tabs>` or `<Steps>`).
 */
export function extractFencedCodeBlocks(source: string): FencedCodeBlock[] {
	const body = stripFrontmatter(source);
	const lines = body.split(/\r?\n/);
	const blocks: FencedCodeBlock[] = [];
	let inFence = false;
	let fenceChar = '';
	let fenceLen = 0;
	let info = '';
	let buffer: string[] = [];

	for (const line of lines) {
		if (!inFence) {
			const open = /^\s*(`{3,}|~{3,})(.*)$/.exec(line);
			if (open) {
				inFence = true;
				fenceChar = open[1][0];
				fenceLen = open[1].length;
				info = open[2].trim();
				buffer = [];
			}
			continue;
		}
		const close = /^\s*(`{3,}|~{3,})\s*$/.exec(line);
		if (close && close[1][0] === fenceChar && close[1].length >= fenceLen) {
			blocks.push({ info, body: dedent(buffer) });
			inFence = false;
			continue;
		}
		buffer.push(line);
	}
	return blocks;
}

/**
 * Removes fenced code blocks from a Markdown/MDX document so inline checks
 * inspect only prose and MDX markup.
 */
export function stripFencedCodeBlocks(source: string): string {
	const body = stripFrontmatter(source);
	const lines = body.split(/\r?\n/);
	const out: string[] = [];
	let inFence = false;
	let fenceChar = '';
	let fenceLen = 0;

	for (const line of lines) {
		if (!inFence) {
			const open = /^\s*(`{3,}|~{3,})/.exec(line);
			if (open) {
				inFence = true;
				fenceChar = open[1][0];
				fenceLen = open[1].length;
				continue;
			}
			out.push(line);
			continue;
		}
		const close = /^\s*(`{3,}|~{3,})\s*$/.exec(line);
		if (close && close[1][0] === fenceChar && close[1].length >= fenceLen) {
			inFence = false;
		}
	}
	return out.join('\n');
}

function normalizePosix(filePath: string): string {
	return filePath.split(sep).join('/');
}

/**
 * Extracts `<Code code={ident} ... />` embeds and resolves each imported raw
 * snippet path relative to `docsRoot` so shared snippet imports can be proved
 * identical between English and translated pages.
 */
export function extractSnippetEmbeds(
	source: string,
	pageRelativePath: string
): SnippetCodeEmbed[] {
	const imports = new Map<string, string>();
	const pageDir = posix.dirname(normalizePosix(pageRelativePath));
	const importRe = /^import\s+([A-Za-z_$][\w$]*)\s+from\s+['"]([^'"]+)['"]\s*;?/gm;
	for (const match of source.matchAll(importRe)) {
		const ident = match[1];
		const specifier = match[2];
		if (specifier.startsWith('.')) {
			const [cleanSpec, query] = specifier.split('?');
			const resolved = posix.normalize(posix.join(pageDir, cleanSpec));
			imports.set(ident, query ? `${resolved}?${query}` : resolved);
		} else {
			imports.set(ident, specifier);
		}
	}

	const prose = stripFencedCodeBlocks(source);
	const embeds: SnippetCodeEmbed[] = [];
	const codeTagRe = /<Code\b([^>]*?)\/>/gs;
	for (const match of prose.matchAll(codeTagRe)) {
		const attrs = match[1];
		const codeAttr = /\bcode=\{([A-Za-z_$][\w$]*)\}/.exec(attrs);
		if (!codeAttr) continue;
		const langAttr = /\blang=["']([^"']+)["']/.exec(attrs);
		const titleAttr = /\btitle=["']([^"']+)["']/.exec(attrs);
		embeds.push({
			resolvedImportPath: imports.get(codeAttr[1]) ?? `unresolved:${codeAttr[1]}`,
			lang: langAttr?.[1] ?? '',
			title: titleAttr?.[1] ?? '',
		});
	}
	return embeds;
}

/**
 * Extracts inline CLI commands (backtick spans starting with a known command
 * binary) sorted into a canonical list so word-order differences across
 * languages do not produce false positives while any dropped or altered command
 * fails parity.
 */
export function extractInlineCommands(source: string): string[] {
	const prose = stripFencedCodeBlocks(source);
	const commands: string[] = [];
	const inlineCodeRe = /(?<!`)(`+)([^`\n]+?)\1(?!`)/g;
	for (const match of prose.matchAll(inlineCodeRe)) {
		const code = match[2].trim();
		if (COMMAND_PREFIX_RE.test(code)) {
			commands.push(code);
		}
	}
	return commands.toSorted();
}

export function findUnlocalizedInternalLinks(source: string, localeKey: string): string[] {
	const prose = stripFencedCodeBlocks(source);
	const bad: string[] = [];
	const linkRe = /\]\((\/[^)\s]*)\)/g;
	const expectedPrefix = `/${localeKey}/`;
	for (const match of prose.matchAll(linkRe)) {
		const href = match[1];
		if (href === `/${localeKey}` || href.startsWith(expectedPrefix)) continue;
		if (NON_LOCALIZED_PREFIXES.some((prefix) => href === prefix || href.startsWith(prefix))) {
			continue;
		}
		bad.push(href);
	}
	return bad;
}

export function findMissingRelativeImports(
	source: string,
	absoluteFilePath: string
): string[] {
	const missing: string[] = [];
	const dir = dirname(absoluteFilePath);
	const importRe = /^import\s+[\s\S]*?\s+from\s+['"](\.[^'"]+)['"]\s*;?/gm;
	for (const match of source.matchAll(importRe)) {
		const specifier = match[1].split('?')[0];
		const target = resolve(dir, specifier);
		if (!existsSync(target)) {
			missing.push(match[1]);
		}
	}
	return missing;
}

export function checkTranslationParity(options: {
	englishSource: string;
	englishRelativePath: string;
	translatedSource: string;
	translatedRelativePath: string;
	localeKey: string;
}): string[] {
	const errors: string[] = [];
	const { englishSource, englishRelativePath, translatedSource, translatedRelativePath, localeKey } =
		options;

	if (translatedSource.includes(EM_DASH)) {
		errors.push(`${translatedRelativePath}: contains forbidden em-dash (U+2014)`);
	}

	const enBlocks = extractFencedCodeBlocks(englishSource);
	const trBlocks = extractFencedCodeBlocks(translatedSource);
	if (enBlocks.length !== trBlocks.length) {
		errors.push(
			`${translatedRelativePath}: fenced code block count mismatch (expected ${enBlocks.length}, got ${trBlocks.length})`
		);
	} else {
		for (let i = 0; i < enBlocks.length; i += 1) {
			if (enBlocks[i].info !== trBlocks[i].info) {
				errors.push(
					`${translatedRelativePath}: code block #${i + 1} fence info mismatch (expected "${enBlocks[i].info}", got "${trBlocks[i].info}")`
				);
			}
			if (enBlocks[i].body !== trBlocks[i].body) {
				errors.push(
					`${translatedRelativePath}: code block #${i + 1} body differs from ${englishRelativePath}`
				);
			}
		}
	}

	const enEmbeds = extractSnippetEmbeds(englishSource, englishRelativePath);
	const trEmbeds = extractSnippetEmbeds(translatedSource, translatedRelativePath);
	if (enEmbeds.length !== trEmbeds.length) {
		errors.push(
			`${translatedRelativePath}: <Code> snippet embed count mismatch (expected ${enEmbeds.length}, got ${trEmbeds.length})`
		);
	} else {
		for (let i = 0; i < enEmbeds.length; i += 1) {
			if (
				enEmbeds[i].resolvedImportPath !== trEmbeds[i].resolvedImportPath ||
				enEmbeds[i].lang !== trEmbeds[i].lang ||
				enEmbeds[i].title !== trEmbeds[i].title
			) {
				errors.push(
					`${translatedRelativePath}: <Code> snippet #${i + 1} mismatch (expected ${JSON.stringify(enEmbeds[i])}, got ${JSON.stringify(trEmbeds[i])})`
				);
			}
		}
	}

	const enCommands = extractInlineCommands(englishSource);
	const trCommands = extractInlineCommands(translatedSource);
	if (enCommands.length !== trCommands.length || enCommands.some((cmd, i) => cmd !== trCommands[i])) {
		const enCounts = new Map<string, number>();
		for (const cmd of enCommands) enCounts.set(cmd, (enCounts.get(cmd) ?? 0) + 1);
		for (const cmd of trCommands) enCounts.set(cmd, (enCounts.get(cmd) ?? 0) - 1);
		const diffs = [...enCounts.entries()]
			.filter(([, count]) => count !== 0)
			.map(([cmd, count]) => (count > 0 ? `missing "${cmd}" (x${count})` : `extra "${cmd}" (x${-count})`));
		errors.push(`${translatedRelativePath}: inline command mismatch (${diffs.join(', ')})`);
	}

	const unlocalized = findUnlocalizedInternalLinks(translatedSource, localeKey);
	if (unlocalized.length > 0) {
		errors.push(
			`${translatedRelativePath}: unlocalized internal links (${unlocalized.slice(0, 5).join(', ')})`
		);
	}

	const enHeadings = extractEnglishHeadings(englishSource);
	const trHeadings = extractTranslatedHeadings(translatedSource);
	if (enHeadings.length !== trHeadings.length) {
		errors.push(
			`${translatedRelativePath}: heading count mismatch (expected ${enHeadings.length}, got ${trHeadings.length})`
		);
	} else {
		for (let i = 0; i < enHeadings.length; i += 1) {
			if (enHeadings[i].level !== trHeadings[i].level) {
				errors.push(
					`${translatedRelativePath}: heading #${i + 1} level mismatch (expected h${enHeadings[i].level}, got h${trHeadings[i].level})`
				);
			}
			const expectedSlug = enHeadings[i].slug ?? '';
			const needsBackticks = needsBacktickedHeadingId(expectedSlug);
			if (trHeadings[i].slug !== expectedSlug || (needsBackticks && !trHeadings[i].backticked)) {
				const got = trHeadings[i].slug
					? trHeadings[i].backticked
						? `\`[#${trHeadings[i].slug}]\``
						: `[#${trHeadings[i].slug}]`
					: 'missing explicit ID';
				errors.push(
					`${translatedRelativePath}: heading #${i + 1} anchor mismatch (expected ${formatExplicitHeadingId(expectedSlug)}, got ${got})`
				);
			}
		}
	}

	return errors;
}

export function listEnglishDocPages(docsRoot: string): string[] {
	const localeSet = new Set<string>(NON_DEFAULT_LOCALE_KEYS);
	const pages: string[] = [];

	function walk(dir: string) {
		for (const entry of readdirSync(dir, { withFileTypes: true })) {
			const full = resolve(dir, entry.name);
			if (entry.isDirectory()) {
				const top = normalizePosix(relative(docsRoot, full)).split('/')[0];
				if (localeSet.has(top) || entry.name === 'snippets') continue;
				walk(full);
			} else if (entry.name.endsWith('.md') || entry.name.endsWith('.mdx')) {
				pages.push(normalizePosix(relative(docsRoot, full)));
			}
		}
	}

	walk(docsRoot);
	return pages.toSorted();
}

export function checkDocsTreeTranslations(options: {
	docsRoot: string;
	sourceHashes: SourceHashMap;
}): { checkedInSync: number; skippedOutOfDate: number; errors: string[] } {
	const { docsRoot, sourceHashes } = options;
	const englishPages = listEnglishDocPages(docsRoot);
	const errors: string[] = [];
	let checkedInSync = 0;
	let skippedOutOfDate = 0;

	for (const localeKey of NON_DEFAULT_LOCALE_KEYS) {
		const snippetsDir = resolve(docsRoot, localeKey, 'guides', 'snippets');
		if (existsSync(snippetsDir)) {
			errors.push(`${localeKey}/guides/snippets: duplicated snippets directory; import shared snippets instead`);
		}
	}

	for (const page of englishPages) {
		const enPath = resolve(docsRoot, page);
		const enContent = readFileSync(enPath, 'utf8');
		const enHash = sha256(enContent);

		for (const localeKey of NON_DEFAULT_LOCALE_KEYS) {
			const translatedRel = `${localeKey}/${page}`;
			const translatedPath = resolve(docsRoot, translatedRel);
			if (!existsSync(translatedPath)) continue;

			const trContent = readFileSync(translatedPath, 'utf8');
			if (trContent.includes(EM_DASH)) {
				errors.push(`${translatedRel}: contains forbidden em-dash (U+2014)`);
			}
			const missingImports = findMissingRelativeImports(trContent, translatedPath);
			if (missingImports.length > 0) {
				errors.push(`${translatedRel}: broken relative imports (${missingImports.join(', ')})`);
			}

			const recordedHash = sourceHashes[page]?.[localeKey];
			if (recordedHash !== enHash) {
				skippedOutOfDate += 1;
				continue;
			}

			checkedInSync += 1;
			errors.push(
				...checkTranslationParity({
					englishSource: enContent,
					englishRelativePath: page,
					translatedSource: trContent,
					translatedRelativePath: translatedRel,
					localeKey,
				})
			);
		}
	}

	return { checkedInSync, skippedOutOfDate, errors };
}
