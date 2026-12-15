// @ts-check
import { defineConfig, fontProviders } from 'astro/config';
import { unified } from '@astrojs/markdown-remark';
import starlight from '@astrojs/starlight';
import starlightLlmsTxt from 'starlight-llms-txt';
import remarkGfm from 'remark-gfm';
import { rehypeScrollableTables } from './src/lib/rehypeScrollableTables.mjs';

/**
 * One Latin face of IBM Plex, served from this site out of its Fontsource
 * package. The docs are English, so the Latin subset covers every page, and
 * one file per face lets Head.astro preload exactly the faces it needs.
 * @param {string} family the Fontsource package name, such as `ibm-plex-sans`
 * @param {400 | 600 | 700} weight
 * @param {'normal' | 'italic'} style
 */
function plexFace(family, weight, style) {
	return {
		weight,
		style,
		src: /** @type {[string]} */ ([
			`@fontsource/${family}/files/${family}-latin-${weight}-${style}.woff2`,
		]),
	};
}

// https://astro.build/config
export default defineConfig({
	site: 'https://docs.peppy.bot',
	// GFM (tables, strikethrough, autolinks) is not applied to .mdx files unless
	// remark-gfm is registered explicitly here; the MDX integration inherits it.
	markdown: {
		processor: unified({ remarkPlugins: [remarkGfm], rehypePlugins: [rehypeScrollableTables] }),
	},
	fonts: [
		{
			provider: fontProviders.local(),
			name: 'IBM Plex Sans',
			cssVariable: '--font-plex-sans',
			fallbacks: ['system-ui', 'sans-serif'],
			display: 'swap',
			options: {
				variants: [
					plexFace('ibm-plex-sans', 400, 'normal'),
					plexFace('ibm-plex-sans', 400, 'italic'),
					plexFace('ibm-plex-sans', 600, 'normal'),
					plexFace('ibm-plex-sans', 700, 'normal'),
				],
			},
		},
		{
			provider: fontProviders.local(),
			name: 'IBM Plex Sans Condensed',
			cssVariable: '--font-plex-condensed',
			fallbacks: ['sans-serif'],
			display: 'swap',
			options: {
				variants: [plexFace('ibm-plex-sans-condensed', 700, 'normal')],
			},
		},
	],
	integrations: [
		starlight({
			plugins: [
				starlightLlmsTxt({
					// The pause control of the stack graph is page chrome, not content.
					customSelectors: { all: ['.stack-graph__pause'] },
				}),
			],
			title: 'Peppy',
			favicon: '/favicon.png',
			// Order: fonts and tokens first, then the chrome and content layers
			// that use them.
			customCss: [
				'./src/styles/fonts.css',
				'./src/styles/theme.css',
				'./src/styles/chrome.css',
				'./src/styles/content.css',
			],
			components: {
				Head: './src/components/Head.astro',
				SiteTitle: './src/components/SiteTitle.astro',
				SocialIcons: './src/components/SocialIcons.astro',
				ThemeProvider: './src/components/ThemeProvider.astro',
				ThemeSelect: './src/components/ThemeSelect.astro',
			},
			social: [{ icon: 'github', label: 'GitHub', href: 'https://github.com/Peppy-bot/peppy' }],
			sidebar: [
				{ slug: 'index' },
				// Standalone entry, deliberately outside the Guides group: it is a
				// zero-to-running demo, not part of the build-your-own-node sequence.
				{ slug: 'quickstart' },
				{
					label: 'Guides',
					items: [{ autogenerate: { directory: 'guides' } }],
				},
				{
					label: 'Advanced Guides',
					items: [{ autogenerate: { directory: 'advanced_guides' } }],
				},
				{
					label: 'Reference',
					items: [{ autogenerate: { directory: 'reference' } }],
				},
			],
		}),
	],
});
