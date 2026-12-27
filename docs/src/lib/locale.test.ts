import assert from 'node:assert/strict';
import { test } from 'node:test';
import {
	computeAutoRedirectTarget,
	isBotUserAgent,
	localeFromPathname,
	localizedPath,
	matchLanguageTag,
	parseStoredLocale,
	platformUrlForLocale,
	resolvePreferredLocale,
} from './locale.ts';
import { localeRedirectClient } from './localeRedirect.js';

test('matchLanguageTag maps en, fr, ja, and their region subtags', () => {
	for (const [tag, expected] of [
		['en', 'en'],
		['en-US', 'en'],
		['en-GB', 'en'],
		['EN_au', 'en'],
		['fr', 'fr'],
		['fr-FR', 'fr'],
		['fr-CA', 'fr'],
		['fr-CH', 'fr'],
		['ja', 'ja'],
		['ja-JP', 'ja'],
	] as const) {
		assert.equal(matchLanguageTag(tag), expected, tag);
	}
});

test('matchLanguageTag distinguishes Traditional and Simplified Chinese with script priority', () => {
	for (const [tag, expected] of [
		['zh-Hant', 'zh-Hant'],
		['zh-Hant-TW', 'zh-Hant'],
		['zh-Hant-HK', 'zh-Hant'],
		['zh-Hant-CN', 'zh-Hant'],
		['zh-hant-us', 'zh-Hant'],
		['zh-TW', 'zh-Hant'],
		['zh-HK', 'zh-Hant'],
		['zh-MO', 'zh-Hant'],
		['zh-Hans', 'zh-Hans'],
		['zh-Hans-CN', 'zh-Hans'],
		['zh-Hans-TW', 'zh-Hans'],
		['zh-Hans-HK', 'zh-Hans'],
		['zh-CN', 'zh-Hans'],
		['zh-SG', 'zh-Hans'],
		['zh-MY', 'zh-Hans'],
		['zh', 'zh-Hans'],
		['zh-u-ca-gregory', 'zh-Hans'],
		['zh-Latn', null],
		['zh-Latn-TW', null],
	] as const) {
		assert.equal(matchLanguageTag(tag), expected, tag);
	}
});

test('matchLanguageTag returns null for unsupported languages', () => {
	assert.equal(matchLanguageTag('de'), null);
	assert.equal(matchLanguageTag('es-ES'), null);
	assert.equal(matchLanguageTag('ko-KR'), null);
	assert.equal(matchLanguageTag(''), null);
});

test('resolvePreferredLocale picks first supported language or falls back to English', () => {
	assert.equal(resolvePreferredLocale(null, ['de-DE', 'fr-CA', 'ja']), 'fr');
	assert.equal(resolvePreferredLocale(null, ['ko', 'zh-HK', 'en']), 'zh-Hant');
	assert.equal(resolvePreferredLocale(null, ['es', 'zh', 'en']), 'zh-Hans');
	assert.equal(resolvePreferredLocale(null, ['de', 'es']), 'en');
	assert.equal(resolvePreferredLocale(null, []), 'en');
});

test('stored picker choice always overrides navigator.languages', () => {
	assert.equal(resolvePreferredLocale('en', ['fr-FR', 'fr']), 'en');
	assert.equal(resolvePreferredLocale('ja', ['en-US']), 'ja');
	assert.equal(resolvePreferredLocale('zh-hant', ['en-US']), 'zh-Hant');
	assert.equal(resolvePreferredLocale('zh-Hans', ['ja-JP']), 'zh-Hans');
	assert.equal(parseStoredLocale('invalid'), null);
	assert.equal(resolvePreferredLocale('invalid', ['fr-FR']), 'fr');
});

test('localizedPath translates paths across all five locales and handles /releases/', () => {
	assert.equal(localizedPath('/', 'fr'), '/fr/');
	assert.equal(localizedPath('/quickstart/', 'ja'), '/ja/quickstart/');
	assert.equal(localizedPath('/fr/quickstart/', 'en'), '/quickstart/');
	assert.equal(localizedPath('/fr/quickstart/', 'zh-Hant'), '/zh-hant/quickstart/');
	assert.equal(localizedPath('/zh-hant/guides/first_node/', 'zh-Hans'), '/zh-hans/guides/first_node/');
	assert.equal(localizedPath('/ja/', 'en'), '/');
	assert.equal(localizedPath('/releases/v0-13-0/', 'en'), '/releases/v0-13-0/');
	assert.equal(localizedPath('/releases/v0-13-0/', 'fr'), '/fr/reference/changelog/');
	assert.equal(localizedPath('/404.html', 'en'), '/');
	assert.equal(localizedPath('/404.html', 'ja'), '/ja/');
	assert.equal(localizedPath('/fr/404/', 'en'), '/');
	assert.equal(localizedPath('/fr/404/', 'zh-Hant'), '/zh-hant/');
});

test('localeFromPathname recognizes prefixed locales and treats root as null', () => {
	assert.equal(localeFromPathname('/'), null);
	assert.equal(localeFromPathname('/quickstart/'), null);
	assert.equal(localeFromPathname('/fr/'), 'fr');
	assert.equal(localeFromPathname('/fr/quickstart/'), 'fr');
	assert.equal(localeFromPathname('/zh-hant/quickstart/'), 'zh-Hant');
	assert.equal(localeFromPathname('/zh-hans/quickstart/'), 'zh-Hans');
	assert.equal(localeFromPathname('/ja/quickstart/'), 'ja');
});

test('computeAutoRedirectTarget never redirects prefixed URLs, bots, or non-localized routes', () => {
	assert.equal(
		computeAutoRedirectTarget({
			pathname: '/fr/quickstart/',
			stored: null,
			languages: ['ja-JP'],
			userAgent: 'Mozilla/5.0',
		}),
		null
	);
	assert.equal(
		computeAutoRedirectTarget({
			pathname: '/',
			stored: null,
			languages: ['ja-JP'],
			userAgent: 'Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)',
		}),
		null
	);
	assert.equal(isBotUserAgent('Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/130.0.0.0'), false);
	assert.equal(
		computeAutoRedirectTarget({
			pathname: '/releases/v0-13-0/',
			stored: null,
			languages: ['ja-JP'],
			userAgent: 'Mozilla/5.0',
		}),
		null
	);
	assert.equal(
		computeAutoRedirectTarget({
			pathname: '/quickstart/',
			stored: null,
			languages: ['de-DE', 'ja-JP'],
			userAgent: 'Mozilla/5.0',
		}),
		'/ja/quickstart/'
	);
	assert.equal(
		computeAutoRedirectTarget({
			pathname: '/quickstart/',
			stored: 'en',
			languages: ['fr-FR'],
			userAgent: 'Mozilla/5.0',
		}),
		null
	);
});

test('platformUrlForLocale keeps the active locale on peppy.bot links', () => {
	assert.equal(platformUrlForLocale('en'), 'https://peppy.bot/');
	assert.equal(platformUrlForLocale('fr'), 'https://peppy.bot/fr/');
	assert.equal(platformUrlForLocale('zh-Hant'), 'https://peppy.bot/zh-hant/');
	assert.equal(platformUrlForLocale('zh-Hans'), 'https://peppy.bot/zh-hans/');
	assert.equal(platformUrlForLocale('ja'), 'https://peppy.bot/ja/');
});

test('inline localeRedirectClient matches locale.ts rules and preserves search and hash', () => {
	function runClient(options: {
		pathname: string;
		search?: string;
		hash?: string;
		stored?: string | null;
		languages?: string[];
		userAgent?: string;
	}): string | null {
		let redirected: string | null = null;
		const fn = new Function(
			'location',
			'navigator',
			'localStorage',
			`(${localeRedirectClient.toString()})();`
		);
		fn(
			{
				pathname: options.pathname,
				search: options.search ?? '',
				hash: options.hash ?? '',
				replace: (url: string) => {
					redirected = url;
				},
			},
			{
				languages: options.languages ?? [],
				language: options.languages?.[0] ?? '',
				userAgent: options.userAgent ?? 'Mozilla/5.0',
			},
			{
				getItem: (key: string) => (key === 'peppy-locale' ? (options.stored ?? null) : null),
			}
		);
		return redirected;
	}

	assert.equal(
		runClient({ pathname: '/', languages: ['ja-JP'] }),
		'/ja/'
	);
	assert.equal(
		runClient({
			pathname: '/quickstart/',
			search: '?a=1',
			hash: '#step-2-launch-the-simulated-robot',
			languages: ['zh-Hant-CN'],
		}),
		'/zh-hant/quickstart/?a=1#step-2-launch-the-simulated-robot'
	);
	assert.equal(
		runClient({ pathname: '/quickstart/', languages: ['zh-Hans-TW'] }),
		'/zh-hans/quickstart/'
	);
	assert.equal(
		runClient({ pathname: '/quickstart/', stored: 'en', languages: ['fr-FR'] }),
		null
	);
	assert.equal(
		runClient({ pathname: '/fr/quickstart/', languages: ['ja-JP'] }),
		null
	);
	assert.equal(
		runClient({ pathname: '/', languages: ['ja-JP'], userAgent: 'Googlebot/2.1' }),
		null
	);
});
