import { expect, test } from '@playwright/test';
import { firstNode, quickstart, stubThirdParties } from './support';

test.beforeEach(async ({ page }) => {
	await stubThirdParties(page);
});

test('the pinned quickstart fragments land on their headings', async ({ page }) => {
	for (const [fragment, heading] of [
		['step-1-install-peppy', 'Step 1: Install peppy'],
		['step-2-launch-the-simulated-robot', 'Step 2: Launch the simulated robot'],
		['step-3-drive-the-arms', 'Step 3: Drive the arms'],
	]) {
		await page.goto(`${quickstart}#${fragment}`);
		const target = page.locator(`#${fragment}`);
		await expect(target).toHaveText(heading);
		await expect(target).toBeInViewport();
	}
});

test('the sidebar marks the current page beyond colour', async ({ page }) => {
	await page.goto(quickstart);
	const current = page.locator('#starlight__sidebar a[aria-current="page"]');
	await expect(current).toHaveText('Quickstart');
	await expect(current).toHaveCSS('font-weight', '600');
	const bar = await current.evaluate((link) => getComputedStyle(link, '::before').width);
	expect(bar).toBe('3px');
});

test('the table of contents follows the fragment', async ({ page }) => {
	await page.goto(`${quickstart}#step-3-drive-the-arms`);
	await expect(page.locator('starlight-toc a[aria-current="true"]')).toHaveText(
		'Step 3: Drive the arms'
	);
});

test('a disclosure block opens and closes from the keyboard', async ({ page }) => {
	await page.goto(quickstart);
	const details = page.locator('.sl-markdown-content details').first();
	const summary = details.locator('summary');
	await summary.focus();
	await page.keyboard.press('Enter');
	await expect(details).toHaveAttribute('open', '');
	await page.keyboard.press('Enter');
	await expect(details).not.toHaveAttribute('open');
});

test('tabs switch with the arrow keys', async ({ page }) => {
	await page.goto(firstNode);
	const tabs = page.locator('starlight-tabs').first();
	const selected = tabs.getByRole('tab', { selected: true });
	await expect(selected).toHaveText('Python');
	await selected.focus();
	await page.keyboard.press('ArrowRight');
	await expect(tabs.getByRole('tab', { name: 'Rust' })).toHaveAttribute('aria-selected', 'true');
	await expect(tabs.getByRole('tab', { name: 'Rust' })).toBeFocused();
});

test.describe('on a narrow screen', () => {
	test.use({ viewport: { width: 360, height: 800 } });

	test('the menu opens, shows the current page and closes with Escape', async ({ page }) => {
		await page.goto(quickstart);
		const menu = page.getByRole('button', { name: 'Menu' });
		const drawer = page.locator('#starlight__sidebar');
		await menu.click();
		await expect(drawer).toBeVisible();
		await expect(drawer.locator('a[aria-current="page"]')).toBeVisible();
		await page.keyboard.press('Escape');
		await expect(drawer).toBeHidden();
	});

	test('a link in the menu navigates', async ({ page }) => {
		await page.goto(quickstart);
		await page.getByRole('button', { name: 'Menu' }).click();
		await page.locator('#starlight__sidebar').getByRole('link', { name: 'Installation' }).click();
		await expect(page).toHaveURL(/\/guides\/installation\/$/);
	});

	test('a wide table scrolls inside its own focusable region', async ({ page }) => {
		await page.goto(quickstart);
		const region = page.getByRole('region', { name: 'Table: Page, Address, What it is' });
		const sizes = await region.evaluate((element) => [element.scrollWidth, element.clientWidth]);
		expect(sizes[0]).toBeGreaterThan(sizes[1]);
		await region.focus();
		await page.keyboard.press('ArrowRight');
		await expect.poll(() => region.evaluate((element) => element.scrollLeft)).toBeGreaterThan(0);
		expect(
			await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)
		).toBe(true);
	});

	test('a CLI box drawing scrolls inside its code block, not the page', async ({ page }) => {
		await page.goto('/guides/node_stack/');
		const box = page.locator('.expressive-code pre', { hasText: '┌──' }).first();
		const sizes = await box.evaluate((element) => [element.scrollWidth, element.clientWidth]);
		expect(sizes[0]).toBeGreaterThan(sizes[1]);
		await expect(box).toHaveAttribute('role', 'region');
		await expect(box).toHaveAttribute('aria-label', /.+/);
		await expect(box).toHaveAttribute('tabindex', '0');
		expect(
			await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)
		).toBe(true);
	});
});

test.describe('the stack graph', () => {
	test('animates and can be paused', async ({ page }) => {
		await page.emulateMedia({ reducedMotion: 'no-preference' });
		await page.goto(quickstart);
		const node = page.locator('.stack-graph__float').first();
		await expect(node).toHaveCSS('animation-play-state', 'running');
		await page.getByLabel('Pause animation').check();
		await expect(node).toHaveCSS('animation-play-state', 'paused');
	});

	test('stands still with reduced motion and offers nothing to pause', async ({ page }) => {
		await page.emulateMedia({ reducedMotion: 'reduce' });
		await page.goto(quickstart);
		await expect(page.locator('.stack-graph__float').first()).toHaveCSS('animation-name', 'none');
		await expect(page.getByLabel('Pause animation')).toBeHidden();
	});
});

test('before the scripts arrive the page reads and only working controls show', async ({ page }) => {
	let releaseScripts = () => {};
	const scriptsHeld = new Promise<void>((resolve) => (releaseScripts = resolve));
	await page.route('**/_astro/*.js', async (route) => {
		await scriptsHeld;
		await route.continue();
	});
	// A light system: the server renders data-theme="dark", so only the
	// inline theme script can make it light.
	await page.emulateMedia({ colorScheme: 'light' });
	// Module scripts hold DOMContentLoaded back, so wait for the response only.
	await page.goto(quickstart, { waitUntil: 'commit' });

	await expect(page.getByRole('heading', { name: 'Step 1: Install peppy' })).toBeVisible();
	expect(await page.evaluate(() => document.documentElement.dataset.theme)).toBe('light');
	await expect(page.locator('.peppy-copy__button').first()).toBeHidden();
	await expect(page.locator('button[data-open-modal]')).toBeDisabled();
	await expect(page.locator('header [data-theme-toggle]')).toBeHidden();

	releaseScripts();
	await expect(page.locator('button[data-open-modal]')).toBeEnabled();
	await expect(page.locator('.peppy-copy__button').first()).toBeAttached();
	await expect(page.locator(':root[data-copy-ready]')).toBeAttached();
	await expect(page.locator('header [data-theme-toggle]')).toBeVisible();
});

test('identifiers keep their case in table headers and release titles', async ({ page }) => {
	await page.goto('/advanced_guides/publishing/');
	const headerCode = page.locator('.sl-markdown-content th code', { hasText: 'linux/arm64' });
	await expect(headerCode).toHaveCSS('text-transform', 'none');
	await expect(headerCode.locator('xpath=ancestor::th')).toHaveCSS('text-transform', 'uppercase');

	await page.goto('/releases/v0-13-0/');
	await expect(page.locator('h1#_top')).toHaveText('v0.13.0');
	await expect(page.locator('h1#_top')).toHaveCSS('text-transform', 'none');

	await page.goto(quickstart);
	await expect(page.locator('h1#_top')).toHaveCSS('text-transform', 'uppercase');
});
