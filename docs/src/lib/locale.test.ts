import assert from 'node:assert/strict';
import { test } from 'node:test';
import {
	getLocaleByCode,
	isNonLocalizedPathname,
	localeFromPathname,
	localizedPath,
	platformUrlForLocale,
} from './locale.ts';
import { localeRedirectClient } from './localeRedirect.js';

interface ClientRunResult {
	redirected: string | null;
	replacedUrl: string | null;
	stored: string | null;
}

function runClient(options: {
	pathname: string;
	search?: string;
	hash?: string;
	stored?: string | null;
	storageBlocked?: boolean;
	languages?: string[];
	userAgent?: string;
}): ClientRunResult {
	let redirected: string | null = null;
	let replacedUrl: string | null = null;
	let stored: string | null = options.stored ?? null;

	const fn = new Function(
		'location',
		'navigator',
		'localStorage',
		'history',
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
			getItem: (key: string) => {
				if (options.storageBlocked) throw new Error('blocked');
				return key === 'peppy-locale' ? stored : null;
			},
			setItem: (key: string, value: string) => {
				if (options.storageBlocked) throw new Error('blocked');
				if (key === 'peppy-locale') stored = value;
			},
		},
		{
			replaceState: (_state: unknown, _title: string, url: string) => {
				replacedUrl = url;
			},
		}
	);
	return { redirected, replacedUrl, stored };
}

test('localeRedirectClient maps en, fr, ja, and their region subtags', () => {
	for (const [tag, expected] of [
		['en', null],
		['en-US', null],
		['en-GB', null],
		['EN_au', null],
		['fr', '/fr/quickstart/'],
		['fr-FR', '/fr/quickstart/'],
		['fr-CA', '/fr/quickstart/'],
		['fr-CH', '/fr/quickstart/'],
		['ja', '/ja/quickstart/'],
		['ja-JP', '/ja/quickstart/'],
	] as const) {
		const res = runClient({ pathname: '/quickstart/', languages: [tag] });
		assert.equal(res.redirected, expected, tag);
	}
});

test('localeRedirectClient distinguishes Traditional and Simplified Chinese with script priority', () => {
	for (const [tag, expected] of [
		['zh-Hant', '/zh-hant/quickstart/'],
		['zh-Hant-TW', '/zh-hant/quickstart/'],
		['zh-Hant-HK', '/zh-hant/quickstart/'],
		['zh-Hant-CN', '/zh-hant/quickstart/'],
		['zh-hant-us', '/zh-hant/quickstart/'],
		['zh-TW', '/zh-hant/quickstart/'],
		['zh-HK', '/zh-hant/quickstart/'],
		['zh-MO', '/zh-hant/quickstart/'],
		['zh-Hans', '/zh-hans/quickstart/'],
		['zh-Hans-CN', '/zh-hans/quickstart/'],
		['zh-Hans-TW', '/zh-hans/quickstart/'],
		['zh-Hans-HK', '/zh-hans/quickstart/'],
		['zh-CN', '/zh-hans/quickstart/'],
		['zh-SG', '/zh-hans/quickstart/'],
		['zh-MY', '/zh-hans/quickstart/'],
		['zh', '/zh-hans/quickstart/'],
		['zh-u-ca-gregory', '/zh-hans/quickstart/'],
		['zh-Latn', null],
		['zh-Latn-TW', null],
	] as const) {
		const res = runClient({ pathname: '/quickstart/', languages: [tag] });
		assert.equal(res.redirected, expected, tag);
	}
});

test('localeRedirectClient picks first supported language or falls back to English', () => {
	assert.equal(
		runClient({ pathname: '/', languages: ['de-DE', 'fr-CA', 'ja'] }).redirected,
		'/fr/'
	);
	assert.equal(
		runClient({ pathname: '/', languages: ['ko', 'zh-HK', 'en'] }).redirected,
		'/zh-hant/'
	);
	assert.equal(
		runClient({ pathname: '/', languages: ['es', 'zh', 'en'] }).redirected,
		'/zh-hans/'
	);
	assert.equal(
		runClient({ pathname: '/', languages: ['de', 'es', 'ko-KR', ''] }).redirected,
		null
	);
	assert.equal(runClient({ pathname: '/', languages: [] }).redirected, null);
});

test('localeRedirectClient honours stored picker choice, prefixed URLs, bots, and ?lang= marker', () => {
	assert.equal(
		runClient({ pathname: '/quickstart/', stored: 'en', languages: ['fr-FR', 'fr'] }).redirected,
		null
	);
	assert.equal(
		runClient({ pathname: '/quickstart/', stored: 'ja', languages: ['en-US'] }).redirected,
		'/ja/quickstart/'
	);
	assert.equal(
		runClient({ pathname: '/quickstart/', stored: 'zh-Hant', languages: ['en-US'] }).redirected,
		'/zh-hant/quickstart/'
	);
	assert.equal(
		runClient({ pathname: '/quickstart/', stored: 'invalid', languages: ['fr-FR'] }).redirected,
		'/fr/quickstart/'
	);
	assert.equal(
		runClient({ pathname: '/fr/quickstart/', languages: ['ja-JP'] }).redirected,
		null
	);
	assert.equal(
		runClient({
			pathname: '/',
			languages: ['ja-JP'],
			userAgent: 'Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)',
		}).redirected,
		null
	);
	assert.equal(
		runClient({
			pathname: '/quickstart/',
			search: '?a=1',
			hash: '#step-2-launch-the-simulated-robot',
			languages: ['zh-Hant-CN'],
		}).redirected,
		'/zh-hant/quickstart/?a=1#step-2-launch-the-simulated-robot'
	);

	// Explicit ?lang=en marker from picker keeps English even with blocked storage
	// or a new tab on a French browser, and strips the marker from the address bar.
	const blocked = runClient({
		pathname: '/quickstart/',
		search: '?lang=en&foo=bar',
		hash: '#step-1-install-peppy',
		storageBlocked: true,
		languages: ['fr-FR'],
	});
	assert.equal(blocked.redirected, null);
	assert.equal(blocked.replacedUrl, '/quickstart/?foo=bar#step-1-install-peppy');

	const persisted = runClient({
		pathname: '/quickstart/',
		search: '?lang=en',
		languages: ['fr-FR'],
	});
	assert.equal(persisted.redirected, null);
	assert.equal(persisted.stored, 'en');
	assert.equal(persisted.replacedUrl, '/quickstart/');
});

test('localizedPath translates paths across all five locales and handles /releases/ and /404', () => {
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

test('localeFromPathname, getLocaleByCode, isNonLocalizedPathname, and platformUrlForLocale', () => {
	assert.equal(localeFromPathname('/'), null);
	assert.equal(localeFromPathname('/quickstart/'), null);
	assert.equal(localeFromPathname('/fr/'), 'fr');
	assert.equal(localeFromPathname('/fr/quickstart/'), 'fr');
	assert.equal(localeFromPathname('/zh-hant/quickstart/'), 'zh-Hant');
	assert.equal(localeFromPathname('/zh-hans/quickstart/'), 'zh-Hans');
	assert.equal(localeFromPathname('/ja/quickstart/'), 'ja');

	assert.equal(getLocaleByCode('zh-hant').lang, 'zh-Hant');
	assert.equal(getLocaleByCode('unknown').lang, 'en');
	assert.equal(isNonLocalizedPathname('/releases/v0-13-0/'), true);
	assert.equal(isNonLocalizedPathname('/404.html'), true);
	assert.equal(isNonLocalizedPathname('/quickstart/'), false);

	assert.equal(platformUrlForLocale('en'), 'https://peppy.bot/');
	assert.equal(platformUrlForLocale('fr'), 'https://peppy.bot/fr/');
	assert.equal(platformUrlForLocale('zh-Hant'), 'https://peppy.bot/zh-hant/');
	assert.equal(platformUrlForLocale('zh-Hans'), 'https://peppy.bot/zh-hans/');
	assert.equal(platformUrlForLocale('ja'), 'https://peppy.bot/ja/');
});
