import { expect, test, type Page } from '@playwright/test';
import { quickstart, stubThirdParties } from './support';

const installCommand = 'curl -fsSL https://peppy.bot/install.sh | sh';

/**
 * Replaces the Async Clipboard API with a stub that either records the text
 * or rejects, so a test never depends on clipboard permissions.
 */
async function stubClipboard(page: Page, outcome: 'granted' | 'denied') {
	await page.addInitScript((outcome) => {
		const copied: string[] = [];
		Object.defineProperty(window, 'copiedTexts', { value: copied });
		Object.defineProperty(navigator, 'clipboard', {
			configurable: true,
			value: {
				writeText: (text: string) => {
					if (outcome === 'denied') {
						return Promise.reject(new DOMException('Denied', 'NotAllowedError'));
					}
					copied.push(text);
					return Promise.resolve();
				},
			},
		});
	}, outcome);
}

function copiedTexts(page: Page) {
	return page.evaluate(() => (window as unknown as { copiedTexts: string[] }).copiedTexts);
}

function copyButton(page: Page, name: string) {
	return page.getByRole('button', { name, exact: true });
}

/** The status bubble that belongs to a copy button. */
function bubbleOf(page: Page, name: string) {
	return page.locator('.peppy-copy', { has: copyButton(page, name) }).getByRole('status');
}

function bubbleText(page: Page, name: string) {
	return bubbleOf(page, name).evaluate((bubble) => bubble.textContent);
}

test.use({ reducedMotion: 'reduce' });

const pageLoadTime = new Date('2026-01-01T00:00:00Z');

test.beforeEach(async ({ page }) => {
	await stubThirdParties(page);
	await page.clock.install({ time: pageLoadTime });
});

/**
 * Opens a page and stops its clock a minute later, once every timer of the
 * page load has run, so each test advances time explicitly.
 */
async function openWithPausedClock(page: Page, path: string) {
	await page.goto(path);
	await page.clock.pauseAt(new Date(pageLoadTime.getTime() + 60_000));
}

test('a copy confirms success in the button and its status bubble', async ({ page }) => {
	await stubClipboard(page, 'granted');
	await openWithPausedClock(page, quickstart);
	const name = `Copy code: ${installCommand}`;
	const button = copyButton(page, name);

	await button.focus();
	await expect(button).toHaveCSS('opacity', '1');
	await page.keyboard.press('Enter');
	await page.clock.runFor(100);

	expect(await copiedTexts(page)).toEqual([installCommand]);
	await expect(button).toHaveAttribute('data-copied', '');
	expect(await bubbleText(page, name)).toBe('Copied');
	await expect(button).toBeFocused();
	await expect(button).toBeEnabled();
});

test('a failed copy says so and can be retried', async ({ page }) => {
	await stubClipboard(page, 'denied');
	await openWithPausedClock(page, quickstart);
	const name = `Copy code: ${installCommand}`;
	const button = copyButton(page, name);

	await button.click();
	await page.clock.runFor(100);
	await expect(button).toHaveAttribute('data-failed', '');
	await expect(button).not.toHaveAttribute('data-copied');
	expect(await bubbleText(page, name)).toBe('Copy failed');

	await button.click();
	await page.clock.runFor(100);
	// A repeated message differs by a no-break space so VoiceOver reads it again.
	expect(await bubbleText(page, name)).toBe('Copy failed ');
	await expect(button).toBeEnabled();
});

test('the feedback clears after two seconds', async ({ page }) => {
	await stubClipboard(page, 'granted');
	await openWithPausedClock(page, quickstart);
	const name = `Copy code: ${installCommand}`;
	const button = copyButton(page, name);

	await button.click();
	await page.clock.runFor(1900);
	await expect(button).toHaveAttribute('data-copied', '');

	await page.clock.runFor(200);
	await expect(button).not.toHaveAttribute('data-copied');
	expect(await bubbleText(page, name)).toBe('');
});

test('a terminal block copies its commands without the comment lines', async ({ page }) => {
	await stubClipboard(page, 'granted');
	await openWithPausedClock(page, '/advanced_guides/repositories/');
	await copyButton(page, 'Copy code: peppy repo add /path/to/my/nodes').click();
	await page.clock.runFor(100);

	const [text] = await copiedTexts(page);
	expect(text.startsWith('peppy repo add /path/to/my/nodes\n')).toBe(true);
	expect(text.split('\n').filter((line) => line.trim().startsWith('#'))).toEqual([]);
});

test('a titled block names its button after the title', async ({ page }) => {
	await openWithPausedClock(page, '/guides/first_node/');
	await expect(copyButton(page, 'Copy peppy.json5').first()).toBeAttached();
});

test('with a mouse the button appears on hover and stays out of the way at rest', async ({ page }) => {
	await openWithPausedClock(page, quickstart);
	const button = copyButton(page, `Copy code: ${installCommand}`);
	await expect(button).toHaveCSS('opacity', '0');
	await page.locator('.expressive-code', { has: button }).hover();
	await expect(button).toHaveCSS('opacity', '1');
});

test.describe('on a touch screen', () => {
	test.skip(({ browserName }) => browserName !== 'chromium', 'touch emulation is Chromium only');
	test.use({ viewport: { width: 360, height: 800 }, hasTouch: true, isMobile: true });

	test('the button stays visible beside the code without covering it', async ({ page }) => {
		await openWithPausedClock(page, quickstart);
		const button = copyButton(page, `Copy code: ${installCommand}`);
		await expect(button).toHaveCSS('opacity', '1');
		const frame = page.locator('.expressive-code', { has: button });
		const code = await frame.locator('pre').boundingBox();
		const control = await button.boundingBox();
		expect(code && control).toBeTruthy();
		expect(control!.x).toBeGreaterThanOrEqual(code!.x + code!.width - 1);
		expect(control!.width).toBeGreaterThanOrEqual(44);
		expect(control!.height).toBeGreaterThanOrEqual(44);
	});
});
