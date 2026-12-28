// @ts-check
/**
 * What a code block's copy button copies and how it is named. Kept apart from
 * the Expressive Code plugin (expressiveCodeCopyButton.mjs) so it can be
 * tested on its own.
 */

/** Matches the comment lines a terminal frame leaves out of the copied text. */
const terminalCommentLines = /(?<=^|\n)\s*#.*($|\n+)/g;

/** Longest code excerpt used in a button name. */
const labelExcerptLength = 48;

/**
 * Newlines are stored as U+007F in the `data-code` attribute so HTML
 * minification never folds them; the client script restores them.
 */
export const encodedNewline = '\x7F';

/**
 * The text a copy button writes to the clipboard.
 * @param {string} code
 * @param {boolean} isTerminal
 */
export function textToCopy(code, isTerminal) {
	return isTerminal ? code.replace(terminalCommentLines, '').trim() : code;
}

/**
 * Localized copy button templates, keyed by lowercase BCP 47 tag.
 * @type {Record<string, { title: (t: string) => string; excerpt: (e: string) => string; generic: string }>}
 */
const COPY_LABELS = {
	en: {
		title: (t) => `Copy ${t}`,
		excerpt: (e) => `Copy code: ${e}`,
		generic: 'Copy code',
	},
	fr: {
		title: (t) => `Copier ${t}`,
		excerpt: (e) => `Copier le code : ${e}`,
		generic: 'Copier le code',
	},
	es: {
		title: (t) => `Copiar ${t}`,
		excerpt: (e) => `Copiar código: ${e}`,
		generic: 'Copiar código',
	},
	'zh-hant': {
		title: (t) => `複製 ${t}`,
		excerpt: (e) => `複製程式碼：${e}`,
		generic: '複製程式碼',
	},
	'zh-hans': {
		title: (t) => `复制 ${t}`,
		excerpt: (e) => `复制代码：${e}`,
		generic: '复制代码',
	},
	ja: {
		title: (t) => `${t} をコピー`,
		excerpt: (e) => `コードをコピー: ${e}`,
		generic: 'コードをコピー',
	},
	ko: {
		title: (t) => `${t} 복사`,
		excerpt: (e) => `코드 복사: ${e}`,
		generic: '코드 복사',
	},
};

/**
 * The accessible name of a copy button: the frame title when there is one,
 * otherwise the first line of the copied text, shortened.
 * @param {string | undefined} title
 * @param {string} text
 * @param {string} [locale]
 */
export function copyButtonLabel(title, text, locale) {
	const labels = COPY_LABELS[(locale ?? 'en').toLowerCase()] ?? COPY_LABELS.en;
	if (title?.trim()) return labels.title(title.trim());
	const firstLine = text.trimStart().split('\n', 1)[0].trim();
	const excerpt =
		firstLine.length > labelExcerptLength
			? `${firstLine.slice(0, labelExcerptLength).trimEnd()}…`
			: firstLine;
	return excerpt ? labels.excerpt(excerpt) : labels.generic;
}
