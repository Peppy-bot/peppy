import { existsSync, readdirSync, readFileSync } from 'node:fs';
import { dirname, join, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import AxeBuilder from '@axe-core/playwright';
import { expect, test, type Page } from '@playwright/test';
import { quickstart, searchReady, stubThirdParties } from './support';

const here = dirname(fileURLToPath(import.meta.url));
const distDir = resolve(here, '../../dist');
const contentDocsDir = resolve(here, '../../src/content/docs');

function hasTranslatedSourceFile(route: string): boolean {
	const trimmed = route.replace(/^\/+|\/+$/g, '');
	if (!trimmed) return true;
	const parts = trimmed.split('/');
	if (!['fr', 'es', 'zh-hant', 'zh-hans', 'ja', 'ko'].includes(parts[0])) return true;
	const rel = parts.length === 1 ? `${parts[0]}/index` : trimmed;
	return existsSync(join(contentDocsDir, `${rel}.md`)) || existsSync(join(contentDocsDir, `${rel}.mdx`));
}

const LOCALES = [
	{ key: 'root', prefix: '', lang: 'en', label: 'English', shortCode: 'EN', platformUrl: 'https://peppy.bot/' },
	{ key: 'fr', prefix: '/fr', lang: 'fr', label: 'Français', shortCode: 'FR', platformUrl: 'https://peppy.bot/fr/' },
	{ key: 'es', prefix: '/es', lang: 'es', label: 'Español', shortCode: 'ES', platformUrl: 'https://peppy.bot/es/' },
	{
		key: 'zh-hant',
		prefix: '/zh-hant',
		lang: 'zh-Hant',
		label: '繁體中文',
		shortCode: '繁中',
		platformUrl: 'https://peppy.bot/zh-hant/',
	},
	{
		key: 'zh-hans',
		prefix: '/zh-hans',
		lang: 'zh-Hans',
		label: '简体中文',
		shortCode: '简中',
		platformUrl: 'https://peppy.bot/zh-hans/',
	},
	{ key: 'ja', prefix: '/ja', lang: 'ja', label: '日本語', shortCode: 'JA', platformUrl: 'https://peppy.bot/ja/' },
	{ key: 'ko', prefix: '/ko', lang: 'ko', label: '한국어', shortCode: 'KO', platformUrl: 'https://peppy.bot/ko/' },
] as const;

const NON_DEFAULT_PREFIXES = ['/fr', '/es', '/zh-hant', '/zh-hans', '/ja', '/ko'] as const;
const wcag = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'];
const acceptedFindings = [
	{ id: 'label-content-name-mismatch', selector: '.site-title, button[data-open-modal]' },
	{ id: 'nested-interactive', selector: '.sl-markdown-content details > summary:has(a)' },
];

function walkHtmlFiles(dir: string): string[] {
	const out: string[] = [];
	for (const entry of readdirSync(dir, { withFileTypes: true })) {
		const full = join(dir, entry.name);
		if (entry.isDirectory()) {
			out.push(...walkHtmlFiles(full));
		} else if (entry.name.endsWith('.html')) {
			out.push(full);
		}
	}
	return out;
}

function htmlPathToRoute(filePath: string): string {
	const rel = relative(distDir, filePath).replaceAll('\\', '/');
	if (rel === 'index.html') return '/';
	if (rel.endsWith('/index.html')) return `/${rel.slice(0, -'index.html'.length)}`;
	return `/${rel}`;
}

function resolveDistFile(pathname: string): string | null {
	const clean = pathname.replace(/\/+$/, '');
	const candidates =
		clean === ''
			? [join(distDir, 'index.html')]
			: [join(distDir, clean, 'index.html'), join(distDir, clean)];
	for (const candidate of candidates) {
		if (existsSync(candidate)) return candidate;
	}
	return null;
}

function extractIds(html: string): Set<string> {
	const ids = new Set<string>();
	for (const match of html.matchAll(/\bid="([^"]+)"/g)) {
		ids.add(match[1]);
	}
	return ids;
}

async function axeViolations(page: Page) {
	const results = await new AxeBuilder({ page })
		.withTags(wcag)
		.exclude('.video-embed iframe')
		.analyze();
	const found = [];
	for (const { id, nodes } of results.violations) {
		const accepted = acceptedFindings.find((finding) => finding.id === id);
		for (const node of nodes) {
			const target = String(node.target[0]);
			const isAccepted =
				accepted !== undefined &&
				(await page.evaluate(
					([sel, matchSel]) => document.querySelector(sel)?.matches(matchSel) ?? false,
					[target, accepted.selector]
				));
			if (!isAccepted) found.push({ id, target, summary: node.failureSummary });
		}
	}
	return found;
}

test.describe('built site i18n audit', () => {
	test.skip(({ browserName }) => browserName !== 'chromium', 'static dist audit runs once');

	test('every locale builds root and quickstart routes with valid internal links and anchors', () => {
		for (const locale of LOCALES) {
			const rootRoute = locale.prefix ? `${locale.prefix}/` : '/';
			const qsRoute = `${locale.prefix}/quickstart/`;
			expect(resolveDistFile(rootRoute), `missing ${rootRoute}`).not.toBeNull();
			expect(resolveDistFile(qsRoute), `missing ${qsRoute}`).not.toBeNull();
		}

		const htmlFiles = walkHtmlFiles(distDir);
		const idsByFile = new Map<string, Set<string>>();
		const htmlByFile = new Map<string, string>();
		for (const file of htmlFiles) {
			const html = readFileSync(file, 'utf8');
			htmlByFile.set(file, html);
			idsByFile.set(file, extractIds(html));
		}

		const brokenLinks: string[] = [];
		const unlocalizedContentLinks: string[] = [];
		const flagPages: string[] = [];
		const regionalIndicatorRe = /[\u{1F1E6}-\u{1F1FF}]/u;

		for (const [file, html] of htmlByFile) {
			const route = htmlPathToRoute(file);
			if (regionalIndicatorRe.test(html)) {
				flagPages.push(route);
			}

			for (const match of html.matchAll(/<a\b([^>]*?)href="([^"]+)"([^>]*?)>/g)) {
				const attrs = `${match[1]} ${match[3]}`;
				const rawHref = match[2];
				if (
					rawHref.startsWith('http://') ||
					rawHref.startsWith('https://') ||
					rawHref.startsWith('mailto:') ||
					rawHref.startsWith('javascript:')
				) {
					continue;
				}
				const [rawPath, rawFragment] = rawHref.split('#');
				const targetPath = rawPath === '' ? route : rawPath.split('?')[0];
				const resolved = resolveDistFile(targetPath);
				if (!resolved) {
					brokenLinks.push(`${route} -> ${rawHref} (missing target)`);
					continue;
				}
				if (rawFragment) {
					const targetIds = idsByFile.get(resolved);
					const decodedFragment = decodeURIComponent(rawFragment);
					if (targetIds && !targetIds.has(decodedFragment) && !targetIds.has(rawFragment)) {
						brokenLinks.push(`${route} -> ${rawHref} (missing #${rawFragment})`);
					}
				}

				const activePrefix = NON_DEFAULT_PREFIXES.find(
					(prefix) => route === `${prefix}/` || route.startsWith(`${prefix}/`)
				);
				// Only audit link localization on pages that have a translated source
				// file; Starlight fallback pages render English source content directly.
				if (
					activePrefix &&
					hasTranslatedSourceFile(route) &&
					rawPath.startsWith('/') &&
					!attrs.includes('data-lang-option') &&
					!attrs.includes('class="site-title"') &&
					!rawPath.startsWith(`${activePrefix}/`) &&
					rawPath !== activePrefix &&
					!rawPath.startsWith('/releases/') &&
					rawPath !== '/changelog.xml' &&
					!rawPath.startsWith('/llms') &&
					!rawPath.startsWith('/_astro/')
				) {
					unlocalizedContentLinks.push(`${route} -> ${rawHref}`);
				}
			}
		}

		expect(flagPages).toEqual([]);
		expect(brokenLinks).toEqual([]);
		expect(unlocalizedContentLinks).toEqual([]);
	});

	test('llms.txt files stay English-only', () => {
		const indexContent = readFileSync(join(distDir, 'llms.txt'), 'utf8');
		expect(indexContent).toContain('llms-full.txt');
		for (const fileName of ['llms.txt', 'llms-full.txt', 'llms-small.txt']) {
			const full = join(distDir, fileName);
			if (!existsSync(full)) continue;
			const content = readFileSync(full, 'utf8');
			if (fileName !== 'llms.txt') {
				expect(content).toContain('/quickstart/');
			}
			for (const prefix of NON_DEFAULT_PREFIXES) {
				expect(content, `${fileName} should not contain ${prefix}/`).not.toContain(
					`docs.peppy.bot${prefix}/`
				);
			}
		}
	});

	test('HTML links per-language font stylesheets and hreflang alternates accurately', () => {
		const fontTokens: Record<string, string | null> = {
			root: null,
			fr: 'fonts-latin-ext',
			es: 'fonts-latin-ext',
			'zh-hant': 'fonts-zh-hant',
			'zh-hans': 'fonts-zh-hans',
			ja: 'fonts-ja',
			ko: 'fonts-ko',
		};
		const allFontTokens = [
			'fonts-latin-ext',
			'fonts-zh-hant',
			'fonts-zh-hans',
			'fonts-ja',
			'fonts-ko',
		];

		for (const locale of LOCALES) {
			const file = resolveDistFile(`${locale.prefix}/quickstart/`);
			expect(file).not.toBeNull();
			const html = readFileSync(file!, 'utf8');

			expect(html).toContain(`<html lang="${locale.lang}"`);

			const expectedToken = fontTokens[locale.key];
			for (const token of allFontTokens) {
				if (token === expectedToken) {
					expect(html, `${locale.key} should link ${token}`).toContain(token);
				} else {
					expect(html, `${locale.key} must not link ${token}`).not.toContain(token);
				}
			}

			for (const alt of LOCALES) {
				const altUrl = `https://docs.peppy.bot${alt.prefix}/quickstart/`;
				expect(html).toMatch(
					new RegExp(
						`<link[^>]+rel="alternate"[^>]+hreflang="${alt.lang}"[^>]+href="${altUrl.replaceAll('/', '\\/')}"|<link[^>]+href="${altUrl.replaceAll('/', '\\/')}"[^>]+hreflang="${alt.lang}"`
					)
				);
			}
			expect(html).toContain('hreflang="x-default"');
			expect(html).toContain('href="https://docs.peppy.bot/quickstart/"');
		}

		const alternateHreflangRe = /<link\b[^>]*\bhreflang=/;
		const releaseHtml = readFileSync(resolveDistFile('/releases/v0-13-0/')!, 'utf8');
		expect(releaseHtml).not.toMatch(alternateHreflangRe);

		const notFoundHtml = readFileSync(join(distDir, '404.html'), 'utf8');
		expect(notFoundHtml).not.toMatch(alternateHreflangRe);
	});
});

test.describe('desktop language picker', () => {
	test.beforeEach(async ({ page }) => {
		await stubThirdParties(page);
		await page.setViewportSize({ width: 1280, height: 800 });
	});

	test('opens on click, marks current locale, and preserves path and hash when switching', async ({
		page,
	}) => {
		await page.goto(`${quickstart}#step-2-launch-the-simulated-robot`);
		const trigger = page.locator('header [data-lang-trigger]');
		const panel = page.locator('header [data-lang-panel]');

		await expect(trigger).toBeVisible();
		await expect(trigger.locator('.lang-picker__code')).toHaveText('EN');
		await expect(trigger).toHaveAttribute('aria-expanded', 'false');

		await trigger.click();
		await expect(panel).toBeVisible();
		await expect(trigger).toHaveAttribute('aria-expanded', 'true');

		const triggerBox = (await trigger.boundingBox())!;
		const panelBox = (await panel.boundingBox())!;
		expect(panelBox.y).toBeGreaterThanOrEqual(triggerBox.y + triggerBox.height - 1);

		const options = panel.locator('[data-lang-option]');
		await expect(options).toHaveCount(7);
		for (let i = 0; i < LOCALES.length; i += 1) {
			await expect(options.nth(i)).toHaveAttribute('lang', LOCALES[i].lang);
			await expect(options.nth(i).locator('.lang-picker__option-label')).toHaveText(
				LOCALES[i].label
			);
		}
		await expect(panel.locator('[data-lang-option="en"]')).toHaveAttribute('aria-current', 'true');

		await panel.locator('[data-lang-option="ko"]').click();
		await expect(page).toHaveURL(/\/ko\/quickstart\/#step-2-launch-the-simulated-robot$/);
		await expect(page.locator('html')).toHaveAttribute('lang', 'ko');
		await expect(page.locator('header [data-lang-trigger] .lang-picker__code')).toHaveText('KO');
		expect(await page.evaluate(() => localStorage.getItem('peppy-locale'))).toBe('ko');
		await expect(page.locator('#step-2-launch-the-simulated-robot')).toBeInViewport();
	});

	test('supports keyboard open, arrow navigation, Home/End, and Escape focus restore', async ({
		page,
	}) => {
		await page.goto(quickstart);
		const trigger = page.locator('header [data-lang-trigger]');
		const panel = page.locator('header [data-lang-panel]');

		await trigger.focus();
		await page.keyboard.press('Enter');
		await expect(panel).toBeVisible();
		await expect(panel.locator('[data-lang-option="en"]')).toBeFocused();

		await page.keyboard.press('ArrowDown');
		await expect(panel.locator('[data-lang-option="fr"]')).toBeFocused();

		await page.keyboard.press('ArrowDown');
		await expect(panel.locator('[data-lang-option="es"]')).toBeFocused();

		await page.keyboard.press('End');
		await expect(panel.locator('[data-lang-option="ko"]')).toBeFocused();

		await page.keyboard.press('Home');
		await expect(panel.locator('[data-lang-option="en"]')).toBeFocused();

		await page.keyboard.press('Escape');
		await expect(panel).toBeHidden();
		await expect(trigger).toHaveAttribute('aria-expanded', 'false');
		await expect(trigger).toBeFocused();

		// ArrowUp on the closed trigger opens the panel and keeps focus on the last language.
		await page.keyboard.press('ArrowUp');
		await expect(panel).toBeVisible();
		// aria-expanded flips inside the async toggle handler, proving focus survived it.
		await expect(trigger).toHaveAttribute('aria-expanded', 'true');
		await expect(panel.locator('[data-lang-option="ko"]')).toBeFocused();
		await page.keyboard.press('Escape');
		await expect(panel).toBeHidden();
	});

	test('try-the-platform link tracks the active locale', async ({ page }) => {
		for (const locale of LOCALES) {
			await page.goto(`${locale.prefix}/quickstart/`);
			await expect(page.locator('header a.try-platform')).toHaveAttribute(
				'href',
				locale.platformUrl
			);
		}
	});

	for (const scheme of ['light', 'dark'] as const) {
		test(`open desktop picker passes WCAG 2.2 AA in ${scheme} scheme`, async ({ page }) => {
			await page.emulateMedia({ colorScheme: scheme });
			await page.goto('/ja/quickstart/');
			const panel = page.locator('header [data-lang-panel]');
			await page.locator('header [data-lang-trigger]').click();
			await expect(panel).toBeVisible();
			await expect(panel).toHaveCSS('opacity', '1');
			expect(await axeViolations(page)).toEqual([]);
		});
	}
});

test.describe('mobile drawer language picker at 390px', () => {
	test.use({ viewport: { width: 390, height: 800 } });

	test.beforeEach(async ({ page }) => {
		await stubThirdParties(page);
	});

	test('shows full language name, opens upward, and Escape keeps the drawer open', async ({
		page,
	}) => {
		await page.goto(quickstart);
		await page.getByRole('button', { name: 'Menu' }).click();

		const drawer = page.locator('#starlight__sidebar');
		const trigger = drawer.locator('.mobile-preferences [data-lang-trigger]');
		const panel = drawer.locator('.mobile-preferences [data-lang-panel]');

		await expect(drawer).toBeVisible();
		await expect(trigger).toBeVisible();
		await expect(trigger.locator('.lang-picker__name')).toBeVisible();
		await expect(trigger.locator('.lang-picker__name')).toHaveText('English');
		await expect(trigger.locator('.lang-picker__code')).toBeHidden();

		const triggerBox = (await trigger.boundingBox())!;
		expect(triggerBox.height).toBeGreaterThanOrEqual(44);

		await trigger.click();
		await expect(panel).toBeVisible();

		const panelBox = (await panel.boundingBox())!;
		expect(panelBox.y + panelBox.height).toBeLessThanOrEqual(triggerBox.y + 1);
		expect(panelBox.x).toBeGreaterThanOrEqual(0);
		expect(panelBox.x + panelBox.width).toBeLessThanOrEqual(390);
		expect(
			await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)
		).toBe(true);

		await panel.locator('[data-lang-option="fr"]').focus();
		await page.keyboard.press('Escape');
		await expect(panel).toBeHidden();
		await expect(drawer).toBeVisible();
		await expect(trigger).toBeFocused();

		await trigger.click();
		await panel.locator('[data-lang-option="fr"]').click();
		await expect(page).toHaveURL(/\/fr\/quickstart\/$/);
		await expect(page.locator('html')).toHaveAttribute('lang', 'fr');
		expect(await page.evaluate(() => localStorage.getItem('peppy-locale'))).toBe('fr');
	});

	for (const scheme of ['light', 'dark'] as const) {
		test(`open mobile drawer picker passes WCAG 2.2 AA in ${scheme} scheme`, async ({ page }) => {
			await page.emulateMedia({ colorScheme: scheme });
			await page.goto('/zh-hant/quickstart/');
			await page.locator('button.sl-menu-button').click();
			const drawer = page.locator('#starlight__sidebar');
			const panel = drawer.locator('.mobile-preferences [data-lang-panel]');
			await drawer.locator('.mobile-preferences [data-lang-trigger]').click();
			await expect(panel).toBeVisible();
			await expect(panel).toHaveCSS('opacity', '1');
			expect(await axeViolations(page)).toEqual([]);
		});
	}
});

test.describe('automatic language matching and persistence', () => {
	const matchCases: ReadonlyArray<{ languages: string[]; expectedPath: string }> = [
		{ languages: ['ja-JP', 'en-US'], expectedPath: '/ja/quickstart/' },
		{ languages: ['fr-CA'], expectedPath: '/fr/quickstart/' },
		{ languages: ['es-ES'], expectedPath: '/es/quickstart/' },
		{ languages: ['es-MX'], expectedPath: '/es/quickstart/' },
		{ languages: ['es-419'], expectedPath: '/es/quickstart/' },
		{ languages: ['ko-KR', 'en-US'], expectedPath: '/ko/quickstart/' },
		{ languages: ['de-DE', 'ko'], expectedPath: '/ko/quickstart/' },
		{ languages: ['de-DE', 'zh-Hant-CN'], expectedPath: '/zh-hant/quickstart/' },
		{ languages: ['zh-Hans-TW'], expectedPath: '/zh-hans/quickstart/' },
		{ languages: ['zh-HK'], expectedPath: '/zh-hant/quickstart/' },
		{ languages: ['zh-MO'], expectedPath: '/zh-hant/quickstart/' },
		{ languages: ['zh-SG'], expectedPath: '/zh-hans/quickstart/' },
		{ languages: ['zh-MY'], expectedPath: '/zh-hans/quickstart/' },
		{ languages: ['zh'], expectedPath: '/zh-hans/quickstart/' },
		{ languages: ['de-DE', 'pt-BR'], expectedPath: '/quickstart/' },
	];

	for (const { languages, expectedPath } of matchCases) {
		test(`unprefixed visit with navigator.languages=${JSON.stringify(languages)} lands on ${expectedPath}`, async ({
			page,
		}) => {
			await stubThirdParties(page);
			await page.addInitScript((langs) => {
				Object.defineProperty(navigator, 'languages', {
					configurable: true,
					get: () => langs,
				});
				Object.defineProperty(navigator, 'language', {
					configurable: true,
					get: () => langs[0] ?? 'en',
				});
			}, languages);

			await page.goto(quickstart);
			await expect(page).toHaveURL(new RegExp(`${expectedPath.replaceAll('/', '\\/')}$`));
		});
	}

	test('stored English picker choice wins over a French browser across visits', async ({
		page,
	}) => {
		await stubThirdParties(page);
		await page.addInitScript(() => {
			Object.defineProperty(navigator, 'languages', {
				configurable: true,
				get: () => ['fr-FR', 'en-US'],
			});
		});

		await page.goto('/fr/quickstart/');
		await expect(page).toHaveURL(/\/fr\/quickstart\/$/);

		await page.locator('header [data-lang-trigger]').click();
		await page.locator('header [data-lang-panel] [data-lang-option="en"]').click();
		await expect(page).toHaveURL(/\/quickstart\/$/);
		expect(await page.evaluate(() => localStorage.getItem('peppy-locale'))).toBe('en');

		await page.reload();
		await expect(page).toHaveURL(/\/quickstart\/$/);

		await page.goto('/');
		await expect(page).toHaveURL(/\/$/);
		await expect(page.locator('html')).toHaveAttribute('lang', 'en');
	});

	test('opening English from a non-English page works even with blocked localStorage or in a new tab', async ({
		page,
	}) => {
		await stubThirdParties(page);
		await page.addInitScript(() => {
			Object.defineProperty(navigator, 'languages', {
				configurable: true,
				get: () => ['fr-FR'],
			});
			Object.defineProperty(window, 'localStorage', {
				configurable: true,
				get: () => ({
					getItem: () => {
						throw new Error('blocked');
					},
					setItem: () => {
						throw new Error('blocked');
					},
				}),
			});
		});

		await page.goto('/fr/quickstart/');
		await page.locator('header [data-lang-trigger]').click();
		const enLink = page.locator('header [data-lang-panel] [data-lang-option="en"]');
		await expect(enLink).toHaveAttribute('href', '/quickstart/?lang=en');
		await enLink.click();

		await expect(page).toHaveURL(/\/quickstart\/$/);
		await expect(page.locator('html')).toHaveAttribute('lang', 'en');
	});

	test('prefixed routes never redirect regardless of browser language or stored preference', async ({
		page,
	}) => {
		await stubThirdParties(page);
		await page.addInitScript(() => {
			localStorage.setItem('peppy-locale', 'en');
			Object.defineProperty(navigator, 'languages', {
				configurable: true,
				get: () => ['ja-JP'],
			});
		});

		await page.goto('/fr/quickstart/');
		await expect(page).toHaveURL(/\/fr\/quickstart\/$/);
		await expect(page.locator('html')).toHaveAttribute('lang', 'fr');
	});

	test('search engine crawlers stay on the exact unprefixed URL they requested', async ({
		browser,
	}) => {
		const context = await browser.newContext({
			userAgent: 'Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)',
		});
		const page = await context.newPage();
		await stubThirdParties(page);
		await page.addInitScript(() => {
			Object.defineProperty(navigator, 'languages', {
				configurable: true,
				get: () => ['ja-JP'],
			});
		});

		await page.goto(quickstart);
		await expect(page).toHaveURL(/\/quickstart\/$/);
		await expect(page.locator('html')).toHaveAttribute('lang', 'en');
		await context.close();
	});
});

test.describe('active-language Pagefind search', () => {
	test.beforeEach(async ({ page }) => {
		await stubThirdParties(page);
	});

	test('searching on a Japanese page returns Japanese pages only', async ({ page }) => {
		await page.goto('/ja/quickstart/');
		await searchReady(page);
		await page.locator('button[data-open-modal]').click();
		const input = page.locator('#starlight__search input.pagefind-ui__search-input');
		await input.fill('ノード');
		const links = page.locator('#starlight__search .pagefind-ui__result-link');
		await expect(links.first()).toBeVisible();
		const hrefs = await links.evaluateAll((els) =>
			els.map((el) => el.getAttribute('href') ?? '')
		);
		expect(hrefs.length).toBeGreaterThan(0);
		for (const href of hrefs) {
			expect(href.startsWith('/ja/'), `expected /ja/ result, got ${href}`).toBe(true);
		}
	});

	test('searching on a French page returns French pages only', async ({ page }) => {
		await page.goto('/fr/quickstart/');
		await searchReady(page);
		await page.locator('button[data-open-modal]').click();
		const input = page.locator('#starlight__search input.pagefind-ui__search-input');
		await input.fill('installation');
		const links = page.locator('#starlight__search .pagefind-ui__result-link');
		await expect(links.first()).toBeVisible();
		const hrefs = await links.evaluateAll((els) =>
			els.map((el) => el.getAttribute('href') ?? '')
		);
		expect(hrefs.length).toBeGreaterThan(0);
		for (const href of hrefs) {
			expect(href.startsWith('/fr/'), `expected /fr/ result, got ${href}`).toBe(true);
		}
	});

	test('searching on a Spanish page returns Spanish pages only', async ({ page }) => {
		await page.goto('/es/quickstart/');
		await searchReady(page);
		await page.locator('button[data-open-modal]').click();
		const input = page.locator('#starlight__search input.pagefind-ui__search-input');
		await input.fill('nodo');
		const links = page.locator('#starlight__search .pagefind-ui__result-link');
		await expect(links.first()).toBeVisible();
		const hrefs = await links.evaluateAll((els) =>
			els.map((el) => el.getAttribute('href') ?? '')
		);
		expect(hrefs.length).toBeGreaterThan(0);
		for (const href of hrefs) {
			expect(href.startsWith('/es/'), `expected /es/ result, got ${href}`).toBe(true);
		}
	});

	test('searching on a Korean page returns Korean pages only', async ({ page }) => {
		await page.goto('/ko/quickstart/');
		await searchReady(page);
		await page.locator('button[data-open-modal]').click();
		const input = page.locator('#starlight__search input.pagefind-ui__search-input');
		await input.fill('노드');
		const links = page.locator('#starlight__search .pagefind-ui__result-link');
		await expect(links.first()).toBeVisible();
		const hrefs = await links.evaluateAll((els) =>
			els.map((el) => el.getAttribute('href') ?? '')
		);
		expect(hrefs.length).toBeGreaterThan(0);
		for (const href of hrefs) {
			expect(href.startsWith('/ko/'), `expected /ko/ result, got ${href}`).toBe(true);
		}
	});
});

test.describe('per-language network font isolation', () => {
	test.skip(({ browserName }) => browserName !== 'chromium', 'network font audit runs in Chromium');

	test('English loads zero CJK or extended Latin font payloads; each locale downloads only its own font', async ({
		context,
	}) => {
		// One page per path: a page can still request fonts after
		// document.fonts.ready, when Starlight's idle callback sets the current
		// table of contents entry in bold. In a shared page, that request lands
		// in the list of the next path.
		const collectFontUrls = async (path: string) => {
			const page = await context.newPage();
			await stubThirdParties(page);
			const urls: string[] = [];
			page.on('request', (req) => {
				const url = req.url();
				if (url.includes('.woff') || url.includes('fonts-')) {
					urls.push(url);
				}
			});
			await page.goto(path);
			await page.evaluate(() => document.fonts.ready);
			await page.close();
			return urls;
		};

		const enUrls = await collectFontUrls('/quickstart/');
		expect(
			enUrls.some((u) => /noto-sans-(tc|sc|jp|kr)|latin-ext|fonts-(latin-ext|zh|ja|ko)/i.test(u))
		).toBe(false);

		const frUrls = await collectFontUrls('/fr/quickstart/');
		expect(frUrls.some((u) => /fonts-latin-ext/i.test(u))).toBe(true);
		expect(frUrls.some((u) => /noto-sans-(tc|sc|jp|kr)|fonts-(zh|ja|ko)/i.test(u))).toBe(false);

		const esUrls = await collectFontUrls('/es/quickstart/');
		expect(esUrls.some((u) => /fonts-latin-ext/i.test(u))).toBe(true);
		expect(esUrls.some((u) => /noto-sans-(tc|sc|jp|kr)|fonts-(zh|ja|ko)/i.test(u))).toBe(false);

		const jaUrls = await collectFontUrls('/ja/quickstart/');
		expect(jaUrls.some((u) => /noto-sans-jp.*\.woff2/i.test(u))).toBe(true);
		expect(jaUrls.some((u) => /noto-sans-(tc|sc|kr)|latin-ext|fonts-(latin-ext|zh|ko)/i.test(u))).toBe(
			false
		);

		const koUrls = await collectFontUrls('/ko/quickstart/');
		expect(koUrls.some((u) => /noto-sans-kr.*\.woff2/i.test(u))).toBe(true);
		expect(koUrls.some((u) => /noto-sans-(tc|sc|jp)|latin-ext|fonts-(latin-ext|zh|ja)/i.test(u))).toBe(
			false
		);

		const zhHantUrls = await collectFontUrls('/zh-hant/quickstart/');
		expect(zhHantUrls.some((u) => /noto-sans-tc.*\.woff2/i.test(u))).toBe(true);
		expect(
			zhHantUrls.some((u) =>
				/noto-sans-(sc|jp|kr)|latin-ext|fonts-(latin-ext|zh-hans|ja|ko)/i.test(u)
			)
		).toBe(false);

		const zhHansUrls = await collectFontUrls('/zh-hans/quickstart/');
		expect(zhHansUrls.some((u) => /noto-sans-sc.*\.woff2/i.test(u))).toBe(true);
		expect(
			zhHansUrls.some((u) =>
				/noto-sans-(tc|jp|kr)|latin-ext|fonts-(latin-ext|zh-hant|ja|ko)/i.test(u)
			)
		).toBe(false);
	});
});
