import AxeBuilder from '@axe-core/playwright';
import { expect, test, type Page } from '@playwright/test';
import { firstNode, quickstart, searchReady, stubThirdParties } from './support';

/** One page of each kind: home, quickstart, guide, reference, changelog, release, 404. */
const pages = [
	'/',
	quickstart,
	firstNode,
	'/reference/concepts/',
	'/reference/changelog/',
	'/releases/v0-13-0/',
	'/a-page-that-does-not-exist/',
];

const wcag = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'];

/**
 * Findings this check accepts, each on the elements it names only:
 * - label-content-name-mismatch: the logo link is named "Peppy home" and its
 *   visible wordmark draws the E as a shape, so axe reads "PPPY"; Starlight's
 *   search button is named "Search", its visible label, and axe also counts the
 *   Ctrl K hint beside it. Both names start with the visible word.
 * - nested-interactive: each release on the changelog names itself with a link
 *   inside its <summary>. That markup is the changelog's content, which this
 *   theme does not change.
 */
const acceptedFindings = [
	{ id: 'label-content-name-mismatch', selector: '.site-title, button[data-open-modal]' },
	{ id: 'nested-interactive', selector: '.sl-markdown-content details > summary:has(a)' },
];

/**
 * Waits until Expressive Code has made every overflowing code block a
 * focusable region, which it does once the page is idle.
 */
function codeRegionsReady(page: Page) {
	return page.waitForFunction(() =>
		[...document.querySelectorAll('.expressive-code pre')].every(
			(pre) => pre.scrollWidth <= pre.clientWidth || pre.getAttribute('aria-label')
		)
	);
}

/** The WCAG violations on the page, less the accepted findings. */
async function violations(page: Page) {
	// The video player is a third-party document, out of this site's control.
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
					([target, selector]) => document.querySelector(target)?.matches(selector) ?? false,
					[target, accepted.selector]
				));
			if (!isAccepted) found.push({ id, target, summary: node.failureSummary });
		}
	}
	return found;
}

for (const scheme of ['light', 'dark'] as const) {
	test.describe(`${scheme} scheme`, () => {
		test.use({ colorScheme: scheme });

		for (const path of pages) {
			test(`${path} has no WCAG violations`, async ({ page }) => {
				await stubThirdParties(page);
				await page.goto(path);
				await codeRegionsReady(page);
				expect(await violations(page)).toEqual([]);
			});
		}

		test('the open search dialog has no WCAG violations', async ({ page }) => {
			await stubThirdParties(page);
			await page.goto(quickstart);
			await searchReady(page);
			await page.locator('button[data-open-modal]').click();
			await page
				.getByRole('dialog', { name: 'Search' })
				.locator('input.pagefind-ui__search-input')
				.fill('launcher');
			await expect(page.locator('.pagefind-ui__result').first()).toBeVisible();
			// Results show as placeholders until their page fragments arrive.
			await expect(page.locator('#starlight__search .pagefind-ui__loading')).toHaveCount(0);
			expect(await violations(page)).toEqual([]);
		});
	});
}
