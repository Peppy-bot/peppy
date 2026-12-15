import { expect, test, type Page } from '@playwright/test';
import { quickstart, searchReady, stubThirdParties } from './support';

function openButton(page: Page) {
	return page.locator('button[data-open-modal]');
}

function searchDialog(page: Page) {
	return page.getByRole('dialog', { name: 'Search' });
}

function searchInput(page: Page) {
	return searchDialog(page).locator('input.pagefind-ui__search-input');
}

async function openWithKeyboard(page: Page) {
	await searchReady(page);
	await openButton(page).focus();
	await page.keyboard.press('Enter');
	await expect(searchDialog(page)).toBeVisible();
	await expect(searchInput(page)).toBeFocused();
}

test.beforeEach(async ({ page }) => {
	await stubThirdParties(page);
	await page.goto(quickstart);
});

test('a search lists results and Escape returns focus to the search button', async ({ page }) => {
	await openWithKeyboard(page);
	await page.keyboard.type('launcher');
	await expect(searchDialog(page).locator('.pagefind-ui__result').first()).toBeVisible();

	await page.keyboard.press('Escape');
	await expect(searchDialog(page)).toBeHidden();
	await expect(openButton(page)).toBeFocused();
});

test('a search with no match says so', async ({ page }) => {
	await openWithKeyboard(page);
	// Pagefind matches loosely, so only characters absent from every page give no result.
	await page.keyboard.type('§§§');
	await expect(searchDialog(page).locator('.pagefind-ui__message')).toHaveText(
		/No results for/
	);
});

test('the Cancel button is visible on a wide screen and closes the dialog', async ({ page }) => {
	await openWithKeyboard(page);
	const cancel = searchDialog(page).getByRole('button', { name: 'Cancel' });
	await expect(cancel).toBeVisible();
	await cancel.click();
	await expect(searchDialog(page)).toBeHidden();
	await expect(openButton(page)).toBeFocused();
});

test('the keyboard shortcut opens and closes the dialog', async ({ page }) => {
	await searchReady(page);
	await page.keyboard.press('Control+k');
	await expect(searchDialog(page)).toBeVisible();
	await page.keyboard.press('Control+k');
	await expect(searchDialog(page)).toBeHidden();
});

test('an open dialog leaves the page scrollbar in place', async ({ page }) => {
	await openWithKeyboard(page);
	const overflow = await page.evaluate(() => [
		getComputedStyle(document.documentElement).overflowY,
		getComputedStyle(document.body).overflowY,
	]);
	expect(overflow).not.toContain('hidden');
});

test('a click on the backdrop dismisses the dialog', async ({ page }) => {
	await openWithKeyboard(page);
	await page.mouse.click(5, 5);
	await expect(searchDialog(page)).toBeHidden();
});

test.describe('on a touch screen', () => {
	test.skip(({ browserName }) => browserName !== 'chromium', 'touch emulation is Chromium only');
	test.use({ viewport: { width: 360, height: 800 }, hasTouch: true, isMobile: true });

	test('a tap opens the search and Cancel closes it', async ({ page }) => {
		await searchReady(page);
		await openButton(page).tap();
		await expect(searchDialog(page)).toBeVisible();
		await searchDialog(page).getByRole('button', { name: 'Cancel' }).tap();
		await expect(searchDialog(page)).toBeHidden();
	});
});
