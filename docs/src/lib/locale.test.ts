import assert from 'node:assert/strict';
import { test } from 'node:test';
import {
	getLocaleByCode,
	isNonLocalizedPathname,
	LOCALES,
	localeFromPathname,
	localizedPath,
	NON_DEFAULT_LOCALE_KEYS,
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

test('LOCALES defines all seven locales in exact picker order', () => {
	assert.deepEqual(
		LOCALES.map((locale) => [locale.key, locale.lang, locale.label, locale.shortCode]),
		[
			['root', 'en', 'English', 'EN'],
			['fr', 'fr', 'Français', 'FR'],
			['es', 'es', 'Español', 'ES'],
			['zh-hant', 'zh-Hant', '繁體中文', '繁中'],
			['zh-hans', 'zh-Hans', '简体中文', '简中'],
			['ja', 'ja', '日本語', 'JA'],
			['ko', 'ko', '한국어', 'KO'],
		]
	);
	assert.deepEqual(NON_DEFAULT_LOCALE_KEYS, ['fr', 'es', 'zh-hant', 'zh-hans', 'ja', 'ko']);
});

test('localeRedirectClient maps en, fr, es, ja, ko, and their region subtags', () => {
	for (const [tag, expected] of [
		['en', null],
		['en-US', null],
		['en-GB', null],
		['EN_au', null],
		['fr', '/fr/quickstart/'],
		['fr-FR', '/fr/quickstart/'],
		['fr-CA', '/fr/quickstart/'],
		['fr-CH', '/fr/quickstart/'],
		['es', '/es/quickstart/'],
		['es-ES', '/es/quickstart/'],
		['es-MX', '/es/quickstart/'],
		['es-419', '/es/quickstart/'],
		['ES_ar', '/es/quickstart/'],
		['ja', '/ja/quickstart/'],
		['ja-JP', '/ja/quickstart/'],
		['ko', '/ko/quickstart/'],
		['ko-KR', '/ko/quickstart/'],
		['KO_kr', '/ko/quickstart/'],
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
		runClient({ pathname: '/', languages: ['pt-BR', 'es-MX', 'en'] }).redirected,
		'/es/'
	);
	assert.equal(
		runClient({ pathname: '/', languages: ['it', 'zh-HK', 'en'] }).redirected,
		'/zh-hant/'
	);
	assert.equal(
		runClient({ pathname: '/', languages: ['de', 'zh', 'en'] }).redirected,
		'/zh-hans/'
	);
	assert.equal(
		runClient({ pathname: '/', languages: ['nl', 'ko-KR', 'en'] }).redirected,
		'/ko/'
	);
	assert.equal(
		runClient({ pathname: '/', languages: ['de', 'pt-BR', 'it', ''] }).redirected,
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
		runClient({ pathname: '/quickstart/', stored: 'es', languages: ['en-US'] }).redirected,
		'/es/quickstart/'
	);
	assert.equal(
		runClient({ pathname: '/quickstart/', stored: 'ko', languages: ['en-US'] }).redirected,
		'/ko/quickstart/'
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
		runClient({ pathname: '/es/quickstart/', languages: ['ko-KR'] }).redirected,
		null
	);
	assert.equal(
		runClient({ pathname: '/ko/quickstart/', languages: ['es-MX'] }).redirected,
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

test('localizedPath translates paths across all seven locales and handles /releases/ and /404', () => {
	assert.equal(localizedPath('/', 'fr'), '/fr/');
	assert.equal(localizedPath('/', 'es'), '/es/');
	assert.equal(localizedPath('/quickstart/', 'ja'), '/ja/quickstart/');
	assert.equal(localizedPath('/quickstart/', 'ko'), '/ko/quickstart/');
	assert.equal(localizedPath('/fr/quickstart/', 'en'), '/quickstart/');
	assert.equal(localizedPath('/es/quickstart/', 'ko'), '/ko/quickstart/');
	assert.equal(localizedPath('/ko/quickstart/', 'es'), '/es/quickstart/');
	assert.equal(localizedPath('/fr/quickstart/', 'zh-Hant'), '/zh-hant/quickstart/');
	assert.equal(localizedPath('/zh-hant/guides/first_node/', 'zh-Hans'), '/zh-hans/guides/first_node/');
	assert.equal(localizedPath('/ja/', 'en'), '/');
	assert.equal(localizedPath('/ko/', 'en'), '/');
	assert.equal(localizedPath('/releases/v0-13-0/', 'en'), '/releases/v0-13-0/');
	assert.equal(localizedPath('/releases/v0-13-0/', 'fr'), '/fr/reference/changelog/');
	assert.equal(localizedPath('/releases/v0-13-0/', 'es'), '/es/reference/changelog/');
	assert.equal(localizedPath('/releases/v0-13-0/', 'ko'), '/ko/reference/changelog/');
	assert.equal(localizedPath('/404.html', 'en'), '/');
	assert.equal(localizedPath('/404.html', 'es'), '/es/');
	assert.equal(localizedPath('/404.html', 'ja'), '/ja/');
	assert.equal(localizedPath('/404.html', 'ko'), '/ko/');
	assert.equal(localizedPath('/fr/404/', 'en'), '/');
	assert.equal(localizedPath('/es/404/', 'en'), '/');
	assert.equal(localizedPath('/ko/404/', 'zh-Hant'), '/zh-hant/');
	assert.equal(localizedPath('/fr/404/', 'zh-Hant'), '/zh-hant/');
});

test('localeFromPathname, getLocaleByCode, isNonLocalizedPathname, and platformUrlForLocale', () => {
	assert.equal(localeFromPathname('/'), null);
	assert.equal(localeFromPathname('/quickstart/'), null);
	assert.equal(localeFromPathname('/fr/'), 'fr');
	assert.equal(localeFromPathname('/fr/quickstart/'), 'fr');
	assert.equal(localeFromPathname('/es/'), 'es');
	assert.equal(localeFromPathname('/es/quickstart/'), 'es');
	assert.equal(localeFromPathname('/zh-hant/quickstart/'), 'zh-Hant');
	assert.equal(localeFromPathname('/zh-hans/quickstart/'), 'zh-Hans');
	assert.equal(localeFromPathname('/ja/quickstart/'), 'ja');
	assert.equal(localeFromPathname('/ko/'), 'ko');
	assert.equal(localeFromPathname('/ko/quickstart/'), 'ko');

	assert.equal(getLocaleByCode('es').lang, 'es');
	assert.equal(getLocaleByCode('zh-hant').lang, 'zh-Hant');
	assert.equal(getLocaleByCode('ko').lang, 'ko');
	assert.equal(getLocaleByCode('unknown').lang, 'en');
	assert.equal(isNonLocalizedPathname('/releases/v0-13-0/'), true);
	assert.equal(isNonLocalizedPathname('/404.html'), true);
	assert.equal(isNonLocalizedPathname('/quickstart/'), false);

	assert.equal(platformUrlForLocale('en'), 'https://peppy.bot/');
	assert.equal(platformUrlForLocale('fr'), 'https://peppy.bot/fr/');
	assert.equal(platformUrlForLocale('es'), 'https://peppy.bot/es/');
	assert.equal(platformUrlForLocale('zh-Hant'), 'https://peppy.bot/zh-hant/');
	assert.equal(platformUrlForLocale('zh-Hans'), 'https://peppy.bot/zh-hans/');
	assert.equal(platformUrlForLocale('ja'), 'https://peppy.bot/ja/');
	assert.equal(platformUrlForLocale('ko'), 'https://peppy.bot/ko/');
});
