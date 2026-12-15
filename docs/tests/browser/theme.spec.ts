import { expect, test, type Page } from '@playwright/test';
import {
	metaColorScheme,
	pageBackground,
	pageColours,
	quickstart,
	renderedTheme,
	storedTheme,
	stubThirdParties,
} from './support';

const headerToggle = 'header [data-theme-toggle]';

/** The background of the first code block and the colour of each of its tokens. */
function codeColours(page: Page) {
	return page.locator('.expressive-code pre').first().evaluate((pre) => [
		getComputedStyle(pre).backgroundColor,
		...[...pre.querySelectorAll('.ec-line span')].map((span) => getComputedStyle(span).color),
	]);
}

test.beforeEach(async ({ page }) => {
	await stubThirdParties(page);
});

/** Emulates a system colour scheme and returns once the page has seen it change. */
async function changeSystemScheme(page: Page, scheme: 'light' | 'dark') {
	// The object wrapper keeps evaluateHandle from awaiting the promise.
	const change = await page.evaluateHandle(
		(query) => ({
			seen: new Promise<void>((resolve) =>
				matchMedia(query).addEventListener('change', () => resolve(), { once: true })
			),
		}),
		`(prefers-color-scheme: ${scheme})`
	);
	await page.emulateMedia({ colorScheme: scheme });
	await change.evaluate((handle) => handle.seen);
}

test('the page follows the system scheme while nothing is stored', async ({ page }) => {
	await page.emulateMedia({ colorScheme: 'dark' });
	await page.goto(quickstart);
	expect(await renderedTheme(page)).toBe('dark');
	expect(await metaColorScheme(page)).toBe('light dark');
	expect(await pageBackground(page)).toBe(pageColours.dark);

	await page.emulateMedia({ colorScheme: 'light' });
	await expect.poll(() => renderedTheme(page)).toBe('light');
	expect(await pageBackground(page)).toBe(pageColours.light);
	expect(await storedTheme(page)).toBeNull();
});

test('the toggle pins the opposite scheme and keeps the place on the page', async ({ page }) => {
	await page.emulateMedia({ colorScheme: 'light' });
	await page.goto(`${quickstart}#step-2-launch-the-simulated-robot`);
	const toggle = page.locator(headerToggle);
	await expect(toggle).toHaveAccessibleName('Switch to dark theme');
	const scrolled = await page.evaluate(() => window.scrollY);
	expect(scrolled).toBeGreaterThan(0);

	await toggle.focus();
	await page.keyboard.press('Enter');

	expect(await renderedTheme(page)).toBe('dark');
	expect(await metaColorScheme(page)).toBe('dark');
	expect(await storedTheme(page)).toBe('dark');
	expect(await pageBackground(page)).toBe(pageColours.dark);
	await expect(toggle).toHaveAccessibleName('Switch to light theme');
	await expect(toggle).toBeFocused();
	expect(new URL(page.url()).hash).toBe('#step-2-launch-the-simulated-robot');
	expect(await page.evaluate(() => window.scrollY)).toBe(scrolled);
});

test('toggling back to the system scheme removes the stored value', async ({ page }) => {
	await page.emulateMedia({ colorScheme: 'light' });
	await page.goto(quickstart);
	const toggle = page.locator(headerToggle);
	await toggle.click();
	await toggle.click();
	expect(await storedTheme(page)).toBeNull();
	expect(await metaColorScheme(page)).toBe('light dark');
	expect(await renderedTheme(page)).toBe('light');
});

test('a pinned scheme is kept when the system scheme changes', async ({ page }) => {
	await page.emulateMedia({ colorScheme: 'light' });
	await page.goto(quickstart);
	await page.locator(headerToggle).click();

	await changeSystemScheme(page, 'dark');
	await changeSystemScheme(page, 'light');

	expect(await storedTheme(page)).toBe('dark');
	expect(await renderedTheme(page)).toBe('dark');
	expect(await pageBackground(page)).toBe(pageColours.dark);
});

test('a stored scheme applies on the next page load', async ({ page }) => {
	await page.emulateMedia({ colorScheme: 'light' });
	await page.goto(quickstart);
	await page.locator(headerToggle).click();
	await page.goto('/');
	expect(await renderedTheme(page)).toBe('dark');
	expect(await metaColorScheme(page)).toBe('dark');
	expect(await pageBackground(page)).toBe(pageColours.dark);
});

test('a choice made in another tab applies to this one', async ({ context }) => {
	const [first, second] = [await context.newPage(), await context.newPage()];
	for (const page of [first, second]) {
		await stubThirdParties(page);
		await page.emulateMedia({ colorScheme: 'light' });
		await page.goto(quickstart);
	}
	await first.locator(headerToggle).click();
	await expect.poll(() => renderedTheme(second)).toBe('dark');
	expect(await metaColorScheme(second)).toBe('dark');
});

test.describe('on a narrow screen', () => {
	test.use({ viewport: { width: 360, height: 800 } });

	test('the toggle in the menu switches the scheme', async ({ page }) => {
		await page.emulateMedia({ colorScheme: 'dark' });
		await page.goto(quickstart);
		await page.getByRole('button', { name: 'Menu' }).click();
		const toggle = page.locator('#starlight__sidebar [data-theme-toggle]');
		await expect(toggle).toHaveAccessibleName('Switch to light theme');
		await toggle.click();
		expect(await renderedTheme(page)).toBe('light');
		await expect(toggle).toHaveAccessibleName('Switch to dark theme');
	});
});

/** Computed colours of the page chrome, the content and the stack graph. */
function paletteSample(page: Page) {
	return page.evaluate(() => {
		const style = (selector: string) => {
			const element = document.querySelector(selector);
			if (!element) throw new Error(`${selector} is not on the page`);
			return getComputedStyle(element);
		};
		return [
			style('body').backgroundColor,
			style('body').color,
			style('header.header').backgroundColor,
			style('.sidebar-content a[aria-current="page"]').backgroundColor,
			style('.sl-markdown-content p a').color,
			style('.starlight-aside--note').backgroundColor,
			style('.expressive-code pre').backgroundColor,
			style('.stack-graph__disc').fill,
			style('.stack-graph__node--violet .stack-graph__disc').stroke,
		];
	});
}

test.describe('in a browser without light-dark()', () => {
	// Renaming the function makes every light-dark() declaration invalid and
	// every `@supports (color: light-dark(...))` false, as in such a browser,
	// so the generated fallback (postcss.config.mjs) is what applies.
	const states = [
		{ name: 'a light system', system: 'light', pinned: null },
		{ name: 'a dark system', system: 'dark', pinned: null },
		{ name: 'dark pinned on a light system', system: 'light', pinned: 'dark' },
		{ name: 'light pinned on a dark system', system: 'dark', pinned: 'light' },
	] as const;

	for (const { name, system, pinned } of states) {
		test(`the colours match with ${name}`, async ({ page, browser }) => {
			const legacy = await browser.newPage();
			await legacy.route('**/_astro/*.css', async (route) => {
				const response = await route.fetch();
				const css = (await response.text()).replaceAll('light-dark(', 'x-light-dark(');
				await route.fulfill({ response, body: css });
			});
			for (const each of [page, legacy]) {
				await stubThirdParties(each);
				await each.emulateMedia({ colorScheme: system });
				if (pinned) {
					await each.addInitScript((scheme) => localStorage.setItem('starlight-theme', scheme), pinned);
				}
				await each.goto(quickstart);
			}

			const native = await paletteSample(page);
			expect(native[0]).toBe(pageColours[pinned ?? system]);
			expect(await paletteSample(legacy)).toEqual(native);
			await legacy.close();
		});
	}
});

for (const scheme of ['light', 'dark'] as const) {
	test.describe(`without JavaScript, with a ${scheme} system`, () => {
		test.use({ javaScriptEnabled: false, colorScheme: scheme });

		test('the page follows the system and hides the toggle', async ({ page }) => {
			await page.goto(quickstart);
			expect(await pageBackground(page)).toBe(pageColours[scheme]);
			await expect(page.locator(headerToggle)).toBeHidden();
			await expect(page.getByRole('heading', { name: 'Step 1: Install peppy' })).toBeVisible();
		});

		test('the logo and the code colours match the scripted page', async ({ page, browser }) => {
			// New pages take the options of test.use, so JavaScript is turned back on.
			const scripted = await browser.newPage({ colorScheme: scheme, javaScriptEnabled: true });
			await stubThirdParties(scripted);
			for (const each of [page, scripted]) await each.goto(quickstart);
			await expect(scripted.locator(':root[data-theme-toggle-ready]')).toBeAttached();

			const other = scheme === 'light' ? 'dark' : 'light';
			await expect(page.locator(`header .peppy-mark--${scheme}`)).toBeVisible();
			await expect(page.locator(`header .peppy-mark--${other}`)).toBeHidden();
			expect(await codeColours(page)).toEqual(await codeColours(scripted));
			await scripted.close();
		});
	});
}
