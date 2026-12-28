import { expect, test, type Page } from '@playwright/test';
import { firstNode, quickstart, searchReady, stubThirdParties } from './support';

/**
 * Visual regression of the Assembly theme, in both schemes. The quickstart is
 * the main subject: its content is pinned by the concepts video, so its
 * screenshots change only when the theme does. Use the Playwright image in
 * docs/README.md to update the baselines with the same fonts as CI.
 */

const widths = [360, 768, 1024, 1280];

test.use({ reducedMotion: 'reduce' });

async function open(page: Page, path: string) {
	await stubThirdParties(page);
	await page.goto(path);
	await page.evaluate(() => document.fonts.ready);
}

for (const scheme of ['light', 'dark'] as const) {
	test.describe(`${scheme} scheme`, () => {
		test.use({ colorScheme: scheme });

		for (const width of widths) {
			test(`quickstart at ${width}px`, async ({ page }) => {
				await page.setViewportSize({ width, height: 800 });
				await open(page, quickstart);
				await expect(page).toHaveScreenshot(`quickstart-${scheme}-${width}.png`);
			});
		}

		test('quickstart components', async ({ page }) => {
			await page.setViewportSize({ width: 1280, height: 800 });
			await open(page, quickstart);
			const content = page.locator('.sl-markdown-content');

			await expect(page.locator('header.header')).toHaveScreenshot(`header-${scheme}.png`);

			const install = content.locator('.expressive-code').first();
			await install.hover();
			await expect(install).toHaveScreenshot(`code-hover-${scheme}.png`);

			const cliOutput = content.locator('.expressive-code', { hasText: 'Web pages:' });
			await expect(cliOutput).toHaveScreenshot(`cli-output-${scheme}.png`);

			await expect(content.locator('.table-scroll').first()).toHaveScreenshot(`table-${scheme}.png`);
			await expect(content.locator('.starlight-aside').first()).toHaveScreenshot(
				`aside-graph-${scheme}.png`
			);

			const details = content.locator('details').first();
			await details.locator('summary').click();
			await expect(details).toHaveScreenshot(`details-open-${scheme}.png`);

			await expect(page.locator('.pagination-links')).toHaveScreenshot(`pagination-${scheme}.png`);
			await expect(page.locator('starlight-toc nav')).toHaveScreenshot(`toc-${scheme}.png`);
			await expect(page).toHaveScreenshot(`sidebar-top-${scheme}.png`, {
				clip: { x: 0, y: 64, width: 300, height: 300 },
			});
		});

		test('copy feedback', async ({ page }) => {
			await page.clock.install({ time: new Date('2026-01-01T00:00:00Z') });
			await page.addInitScript(() => {
				Object.defineProperty(navigator, 'clipboard', {
					configurable: true,
					value: { writeText: () => Promise.resolve() },
				});
			});
			await page.setViewportSize({ width: 1280, height: 800 });
			await open(page, quickstart);
			await page.clock.pauseAt(new Date('2026-01-01T00:01:00Z'));
			const install = page.locator('.sl-markdown-content .expressive-code').first();
			await install.getByRole('button').click();
			await page.clock.runFor(100);
			await expect(install).toHaveScreenshot(`code-copied-${scheme}.png`);
		});

		test('search dialog with no result', async ({ page }) => {
			await page.setViewportSize({ width: 1280, height: 800 });
			await open(page, quickstart);
			await searchReady(page);
			await page.locator('button[data-open-modal]').click();
			await page.locator('input.pagefind-ui__search-input').fill('§§§');
			await expect(page.locator('.pagefind-ui__message')).toHaveText(/No results/);
			await expect(page).toHaveScreenshot(`search-no-result-${scheme}.png`);
		});

		test('tabs', async ({ page }) => {
			await page.setViewportSize({ width: 1280, height: 800 });
			await open(page, firstNode);
			await expect(page.locator('starlight-tabs [role="tablist"]').first()).toHaveScreenshot(
				`tabs-${scheme}.png`
			);
		});

		test('menu on a narrow screen', async ({ page }) => {
			await page.setViewportSize({ width: 360, height: 800 });
			await open(page, quickstart);
			await page.getByRole('button', { name: 'Menu' }).click();
			await expect(page).toHaveScreenshot(`menu-${scheme}.png`, {
				clip: { x: 0, y: 0, width: 360, height: 420 },
			});
		});

		test('language picker open on desktop', async ({ page }) => {
			await page.setViewportSize({ width: 1280, height: 800 });
			await open(page, quickstart);
			await page.locator('header [data-lang-trigger]').click();
			await expect(page.locator('header [data-lang-panel]')).toBeVisible();
			await expect(page).toHaveScreenshot(`language-picker-desktop-${scheme}.png`, {
				clip: { x: 880, y: 0, width: 400, height: 420 },
			});
		});

		test('language picker open in mobile drawer', async ({ page }) => {
			await page.setViewportSize({ width: 390, height: 800 });
			await open(page, quickstart);
			await page.getByRole('button', { name: 'Menu' }).click();
			const drawer = page.locator('#starlight__sidebar');
			await drawer.locator('.mobile-preferences [data-lang-trigger]').click();
			await expect(drawer.locator('.mobile-preferences [data-lang-panel]')).toBeVisible();
			await expect(page).toHaveScreenshot(`language-picker-mobile-${scheme}.png`, {
				clip: { x: 0, y: 340, width: 390, height: 460 },
			});
		});

		test('page not found', async ({ page }) => {
			await page.setViewportSize({ width: 1280, height: 800 });
			await open(page, '/a-page-that-does-not-exist/');
			await expect(page).toHaveScreenshot(`not-found-${scheme}.png`);
		});
	});
}
