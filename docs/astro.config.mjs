// @ts-check
import { defineConfig, fontProviders } from 'astro/config';
import { unified } from '@astrojs/markdown-remark';
import starlight from '@astrojs/starlight';
import starlightLlmsTxt from 'starlight-llms-txt';
import remarkGfm from 'remark-gfm';
import { rehypeHeadingExplicitIds } from './src/lib/rehypeHeadingExplicitIds.mjs';
import { rehypeScrollableTables } from './src/lib/rehypeScrollableTables.mjs';

/**
 * One Latin face of IBM Plex, served from this site out of its Fontsource
 * package. Per-language extended Latin (French, Spanish) and CJK faces are
 * loaded only on pages of those locales by Head.astro so English pages carry
 * zero extra font payload.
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
		processor: unified({
			remarkPlugins: [remarkGfm],
			rehypePlugins: [rehypeHeadingExplicitIds, rehypeScrollableTables],
		}),
	},
	fonts: [
		{
			provider: fontProviders.local(),
			name: 'IBM Plex Sans',
			cssVariable: '--font-plex-sans',
			fallbacks: [],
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
			fallbacks: [],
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
			defaultLocale: 'root',
			locales: {
				root: { label: 'English', lang: 'en' },
				fr: { label: 'Français', lang: 'fr' },
				es: { label: 'Español', lang: 'es' },
				'zh-hant': { label: '繁體中文', lang: 'zh-Hant' },
				'zh-hans': { label: '简体中文', lang: 'zh-Hans' },
				ja: { label: '日本語', lang: 'ja' },
				ko: { label: '한국어', lang: 'ko' },
			},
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
				Header: './src/components/Header.astro',
				LanguageSelect: './src/components/LanguageSelect.astro',
				MobileMenuFooter: './src/components/MobileMenuFooter.astro',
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
					translations: {
						fr: 'Guides',
						es: 'Guías',
						'zh-Hant': '指南',
						'zh-Hans': '指南',
						ja: 'ガイド',
						ko: '가이드',
					},
					items: [{ autogenerate: { directory: 'guides' } }],
				},
				{
					label: 'Advanced Guides',
					translations: {
						fr: 'Guides avancés',
						es: 'Guías avanzadas',
						'zh-Hant': '進階指南',
						'zh-Hans': '进阶指南',
						ja: '応用ガイド',
						ko: '심화 가이드',
					},
					items: [{ autogenerate: { directory: 'advanced_guides' } }],
				},
				{
					label: 'Reference',
					translations: {
						fr: 'Référence',
						es: 'Referencia',
						'zh-Hant': '參考',
						'zh-Hans': '参考',
						ja: 'リファレンス',
						ko: '레퍼런스',
					},
					items: [{ autogenerate: { directory: 'reference' } }],
				},
			],
		}),
	],
});
