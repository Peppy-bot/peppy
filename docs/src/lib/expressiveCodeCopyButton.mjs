// @ts-check
/**
 * Expressive Code plugin that gives every code block an accessible copy
 * button, in place of the frames plugin's built-in one.
 *
 * Each button is named after what it copies ("Copy hello.py", or the first
 * line of the code), and a sibling `role="status"` bubble shows and announces
 * both outcomes ("Copied", "Copy failed"). The client script
 * (copyButtonClient.js) handles every button on the page from one listener.
 * The copied text is the block's source, so terminal frames drop their
 * comment lines, as the frames plugin does.
 */
import { definePlugin } from '@astrojs/starlight/expressive-code';
import { h } from '@astrojs/starlight/expressive-code/hast';
import { copyButtonClient } from './copyButtonClient.js';
import { copyButtonLabel, encodedNewline, textToCopy } from './codeCopy.mjs';

const clientScript = `(${copyButtonClient.toString()})();`;

/** @param {string} className @param {import('hast').ElementContent[]} children */
function icon(className, children) {
	return h(
		'svg',
		{
			className,
			'aria-hidden': 'true',
			viewBox: '0 0 24 24',
			fill: 'none',
			stroke: 'currentColor',
			strokeWidth: '2',
			strokeLinecap: 'square',
		},
		children
	);
}

const icons = [
	icon('peppy-copy__idle', [
		h('rect', { x: '8.5', y: '8.5', width: '12', height: '12' }),
		h('path', { d: 'M15.5 5V3.5h-12v12H5' }),
	]),
	icon('peppy-copy__done', [h('path', { d: 'm4.5 12.5 5 5 10-11' })]),
	icon('peppy-copy__failed', [h('path', { d: 'm6 6 12 12M18 6 6 18' })]),
];

export function pluginCopyButton() {
	return definePlugin({
		name: 'Peppy copy button',
		jsModules: [clientScript],
		hooks: {
			postprocessRenderedBlock: ({ codeBlock, renderData, locale }) => {
				const frame = renderData.blockAst;
				const classNames = frame.properties?.className;
				const isTerminal = Array.isArray(classNames) && classNames.includes('is-terminal');
				const text = textToCopy(codeBlock.code, isTerminal);
				if (!text) return;
				frame.children.push(
					h('div', { className: 'peppy-copy' }, [
						h(
							'button',
							{
								type: 'button',
								className: 'peppy-copy__button',
								'aria-label': copyButtonLabel(codeBlock.props.title, text, locale),
								'data-code': text.replaceAll('\n', encodedNewline),
							},
							icons
						),
						h('span', { className: 'peppy-copy__tip', role: 'status' }),
					])
				);
			},
		},
	});
}
