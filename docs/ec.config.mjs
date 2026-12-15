// @ts-check
/**
 * Expressive Code configuration. It lives here rather than in
 * astro.config.mjs because it holds a plugin, which the `<Code>` component can
 * only load from this file. Everything it needs is imported, not read from
 * disk, because the build also loads it from a bundled chunk.
 */
import { defineEcConfig } from '@astrojs/starlight/expressive-code';
import apptainerGrammar from './src/grammars/apptainer.tmLanguage.json' with { type: 'json' };
import { pluginCopyButton } from './src/lib/expressiveCodeCopyButton.mjs';

/** @typedef {import('@astrojs/starlight/expressive-code').StarlightExpressiveCodeOptions} EcOptions */
/** @typedef {NonNullable<Exclude<EcOptions['shiki'], boolean | undefined>['langs']>[number]} ShikiLanguage */

/** The JSON import types the TextMate grammar too narrowly for Shiki, hence the cast. */
const apptainer = /** @type {ShikiLanguage} */ (
	/** @type {unknown} */ ({ ...apptainerGrammar, name: 'apptainer' })
);

export default defineEcConfig({
	shiki: {
		langs: [apptainer],
	},
	// Code follows the colour scheme the way theme.css does: the light or dark
	// theme where the `<meta name="color-scheme">` pins one, and Expressive
	// Code's `prefers-color-scheme` fallback otherwise. Starlight's default
	// selector reads `data-theme`, which the server renders as `dark`, so
	// without JavaScript it would keep dark code on a light page.
	themeCssSelector: (theme) =>
		`:has(> head > meta[name='color-scheme'][content='${theme.type}'])`,
	// pluginCopyButton replaces the built-in button with an accessible one.
	frames: { showCopyToClipboardButton: false },
	plugins: [pluginCopyButton()],
	// Assembly frames: square, hairline border, code on the panel surface and
	// title bars on the inset surface, the same in both syntax themes.
	styleOverrides: {
		borderRadius: '0px',
		borderColor: 'var(--sl-color-hairline)',
		codeFontFamily: 'var(--__sl-font-mono)',
		uiFontFamily: 'var(--__sl-font-mono)',
	},
	customizeTheme: (theme) => {
		theme.styleOverrides.frames = {
			...theme.styleOverrides.frames,
			editorBackground: 'var(--sl-color-gray-7)',
			terminalBackground: 'var(--sl-color-gray-7)',
			editorActiveTabBackground: 'var(--sl-color-gray-7)',
			editorActiveTabForeground: 'var(--sl-color-white)',
			editorActiveTabIndicatorTopColor: 'var(--sl-color-accent)',
			editorTabBarBackground: 'var(--sl-color-gray-6)',
			editorTabBarBorderBottomColor: 'var(--sl-color-hairline)',
			editorTabBorderRadius: '0px',
			terminalTitlebarBackground: 'var(--sl-color-gray-6)',
			terminalTitlebarBorderBottomColor: 'var(--sl-color-hairline)',
			terminalTitlebarDotsForeground: 'var(--sl-color-gray-4)',
			terminalTitlebarForeground: 'var(--sl-color-gray-3)',
			frameBoxShadowCssValue: 'none',
		};
		return theme;
	},
});
