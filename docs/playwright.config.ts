import { defineConfig, devices } from '@playwright/test';

/**
 * Browser checks of the built site: interaction, accessibility (axe) and
 * visual regression. They run against `astro preview`, so build first:
 * `npm run build && npm run test:browser`.
 *
 * Visual baselines are rendered by Chromium on Linux; the other engines run
 * the interaction and accessibility checks only.
 */
const port = 4331;

export default defineConfig({
	testDir: './tests/browser',
	fullyParallel: true,
	forbidOnly: !!process.env.CI,
	reporter: process.env.CI ? [['list'], ['html', { open: 'never' }]] : 'list',
	expect: {
		toHaveScreenshot: { animations: 'disabled', caret: 'hide', scale: 'css' },
	},
	use: {
		baseURL: `http://127.0.0.1:${port}`,
	},
	webServer: {
		command: `npm run preview -- --host 127.0.0.1 --port ${port}`,
		url: `http://127.0.0.1:${port}/`,
		reuseExistingServer: !process.env.CI,
	},
	projects: [
		{ name: 'chromium', use: { ...devices['Desktop Chrome'] } },
		{
			name: 'firefox',
			use: { ...devices['Desktop Firefox'] },
			testIgnore: /visual\.spec\.ts/,
		},
		{
			name: 'webkit',
			use: { ...devices['Desktop Safari'] },
			testIgnore: /visual\.spec\.ts/,
		},
	],
});
