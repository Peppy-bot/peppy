import { expect, type Page } from '@playwright/test';

/** The quickstart, with its pinned step fragments. */
export const quickstart = '/quickstart/';

/** A page with Tabs, Steps and titled code frames. */
export const firstNode = '/guides/first_node/';

/**
 * Replaces the YouTube player with an empty document, so no test depends on
 * the network or on a third-party page.
 */
export async function stubThirdParties(page: Page) {
	await page.route(/youtube(-nocookie)?\.com/, (route) =>
		route.fulfill({ contentType: 'text/html', body: '<!doctype html><title>Video</title>' })
	);
}

/**
 * Waits until the search can take a query. Starlight enables the search
 * button before Pagefind mounts its input on an idle callback, and a dialog
 * opened in between keeps focus on its Cancel button.
 */
export async function searchReady(page: Page) {
	await expect(page.locator('button[data-open-modal]')).toBeEnabled();
	await expect(page.locator('#starlight__search input.pagefind-ui__search-input')).toBeAttached();
}

/** The colour scheme the page renders, as Starlight and the toggle see it. */
export function renderedTheme(page: Page) {
	return page.evaluate(() => document.documentElement.dataset.theme);
}

/** The scheme the `<meta name="color-scheme">` asks for. */
export function metaColorScheme(page: Page) {
	return page.locator('meta[name="color-scheme"]').getAttribute('content');
}

/** The value the theme toggle stores, or null in system mode. */
export function storedTheme(page: Page) {
	return page.evaluate(() => localStorage.getItem('starlight-theme'));
}

/** The background colour of the page body. */
export function pageBackground(page: Page) {
	return page.evaluate(() => getComputedStyle(document.body).backgroundColor);
}

/** Assembly page colours, as getComputedStyle reports them. */
export const pageColours = {
	light: 'rgb(245, 246, 242)',
	dark: 'rgb(20, 22, 20)',
};
