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
 * The accessible name of a copy button: the frame title when there is one,
 * otherwise the first line of the copied text, shortened.
 * @param {string | undefined} title
 * @param {string} text
 */
export function copyButtonLabel(title, text) {
	if (title?.trim()) return `Copy ${title.trim()}`;
	const firstLine = text.trimStart().split('\n', 1)[0].trim();
	const excerpt =
		firstLine.length > labelExcerptLength
			? `${firstLine.slice(0, labelExcerptLength).trimEnd()}…`
			: firstLine;
	return excerpt ? `Copy code: ${excerpt}` : 'Copy code';
}
