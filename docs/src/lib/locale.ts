export const LOCALE_STORAGE_KEY = 'peppy-locale';

export type LocaleKey = 'root' | 'fr' | 'zh-hant' | 'zh-hans' | 'ja';
export type LocaleCode = 'en' | 'fr' | 'zh-Hant' | 'zh-Hans' | 'ja';

export interface LocaleDefinition {
	readonly key: LocaleKey;
	readonly routePrefix: '' | '/fr' | '/zh-hant' | '/zh-hans' | '/ja';
	readonly lang: LocaleCode;
	readonly label: string;
	readonly shortCode: string;
}

export const LOCALES: readonly LocaleDefinition[] = [
	{ key: 'root', routePrefix: '', lang: 'en', label: 'English', shortCode: 'EN' },
	{ key: 'fr', routePrefix: '/fr', lang: 'fr', label: 'Français', shortCode: 'FR' },
	{ key: 'zh-hant', routePrefix: '/zh-hant', lang: 'zh-Hant', label: '繁體中文', shortCode: '繁中' },
	{ key: 'zh-hans', routePrefix: '/zh-hans', lang: 'zh-Hans', label: '简体中文', shortCode: '简中' },
	{ key: 'ja', routePrefix: '/ja', lang: 'ja', label: '日本語', shortCode: 'JA' },
] as const;

export const NON_DEFAULT_LOCALE_KEYS: readonly Exclude<LocaleKey, 'root'>[] = [
	'fr',
	'zh-hant',
	'zh-hans',
	'ja',
];

const LOCALES_BY_CODE = new Map<string, LocaleDefinition>(
	LOCALES.map((locale) => [locale.lang.toLowerCase(), locale])
);

const LOCALES_BY_KEY = new Map<string, LocaleDefinition>(
	LOCALES.map((locale) => [locale.key, locale])
);

const TRADITIONAL_ZH_REGIONS = new Set(['tw', 'hk', 'mo']);
const SIMPLIFIED_ZH_REGIONS = new Set(['cn', 'sg', 'my']);

const BOT_USER_AGENT_RE =
	/bot|crawl|spider|slurp|mediapartners|bingpreview|facebookexternalhit|twitterbot|linkedinbot|whatsapp|telegrambot|slackbot|discordbot|applebot|yandex|baiduspider|duckduckbot|sogou|exabot|ia_archiver/i;

export function getLocaleByCode(code: string | null | undefined): LocaleDefinition {
	if (!code) return LOCALES[0];
	return LOCALES_BY_CODE.get(code.toLowerCase()) ?? LOCALES[0];
}

export function getLocaleByKey(key: string | null | undefined): LocaleDefinition {
	if (!key) return LOCALES[0];
	return LOCALES_BY_KEY.get(key.toLowerCase()) ?? LOCALES[0];
}

export function parseStoredLocale(value: string | null | undefined): LocaleCode | null {
	if (!value) return null;
	const found = LOCALES_BY_CODE.get(value.trim().toLowerCase());
	return found ? found.lang : null;
}

/**
 * Matches a single BCP 47 language tag against the five supported locales.
 * For Chinese (`zh`), an explicit script subtag (`Hant`/`Hans`) takes priority
 * over a region subtag (`TW`/`HK`/`MO` vs `CN`/`SG`/`MY`).
 */
export function matchLanguageTag(tag: string): LocaleCode | null {
	const normalized = tag.trim().replaceAll('_', '-').toLowerCase();
	if (!normalized) return null;
	const parts = normalized.split('-').filter(Boolean);
	const primary = parts[0];
	if (primary === 'en') return 'en';
	if (primary === 'fr') return 'fr';
	if (primary === 'ja') return 'ja';
	if (primary !== 'zh') return null;

	let script: string | null = null;
	let region: string | null = null;
	for (let i = 1; i < parts.length; i += 1) {
		const part = parts[i];
		if (part.length === 1) break;
		if (!script && /^[a-z]{4}$/.test(part)) {
			script = part;
		} else if (!region && (/^[a-z]{2}$/.test(part) || /^\d{3}$/.test(part))) {
			region = part;
		}
	}

	if (script === 'hant') return 'zh-Hant';
	if (script === 'hans') return 'zh-Hans';
	if (script !== null) return null;

	if (region && TRADITIONAL_ZH_REGIONS.has(region)) return 'zh-Hant';
	if (region && SIMPLIFIED_ZH_REGIONS.has(region)) return 'zh-Hans';
	if (region === null) return 'zh-Hans';
	return null;
}

export function resolvePreferredLocale(
	stored: string | null | undefined,
	languages: readonly string[] | undefined
): LocaleCode {
	const pinned = parseStoredLocale(stored);
	if (pinned) return pinned;
	if (languages) {
		for (const tag of languages) {
			const matched = matchLanguageTag(tag);
			if (matched) return matched;
		}
	}
	return 'en';
}

export function localeFromPathname(pathname: string): LocaleCode | null {
	const segment = pathname.split('/')[1]?.toLowerCase();
	if (!segment || segment === 'root') return null;
	const found = LOCALES_BY_KEY.get(segment);
	return found && found.key !== 'root' ? found.lang : null;
}

export function isNonLocalizedPathname(pathname: string): boolean {
	return (
		pathname === '/404' ||
		pathname === '/404/' ||
		pathname === '/404.html' ||
		pathname.startsWith('/releases/') ||
		pathname === '/changelog.xml' ||
		pathname.startsWith('/llms')
	);
}

export function localizedPath(pathname: string, target: LocaleCode): string {
	const targetLocale = getLocaleByCode(target);
	const clean = pathname.startsWith('/') ? pathname : `/${pathname}`;

	if (clean.startsWith('/releases/')) {
		return target === 'en' ? clean : `${targetLocale.routePrefix}/reference/changelog/`;
	}

	if (
		clean === '/404' ||
		clean === '/404/' ||
		clean === '/404.html' ||
		/^\/(?:fr|zh-hant|zh-hans|ja)\/404\/?$/.test(clean)
	) {
		return targetLocale.routePrefix ? `${targetLocale.routePrefix}/` : '/';
	}

	const segments = clean.split('/');
	const first = segments[1]?.toLowerCase();
	const stripped =
		first && first !== 'root' && LOCALES_BY_KEY.has(first)
			? `/${segments.slice(2).join('/')}`
			: clean;
	const normalizedRoot = stripped === '' || stripped === '//' ? '/' : stripped;

	if (targetLocale.routePrefix === '') {
		return normalizedRoot;
	}
	return normalizedRoot === '/'
		? `${targetLocale.routePrefix}/`
		: `${targetLocale.routePrefix}${normalizedRoot}`;
}

export function isBotUserAgent(userAgent: string | null | undefined): boolean {
	return Boolean(userAgent && BOT_USER_AGENT_RE.test(userAgent));
}

export function computeAutoRedirectTarget(options: {
	pathname: string;
	stored: string | null | undefined;
	languages: readonly string[] | undefined;
	userAgent: string | null | undefined;
}): string | null {
	if (localeFromPathname(options.pathname) !== null) return null;
	if (isNonLocalizedPathname(options.pathname)) return null;
	if (isBotUserAgent(options.userAgent)) return null;
	const preferred = resolvePreferredLocale(options.stored, options.languages);
	if (preferred === 'en') return null;
	return localizedPath(options.pathname, preferred);
}

export function platformUrlForLocale(locale: LocaleCode): string {
	const def = getLocaleByCode(locale);
	return def.routePrefix ? `https://peppy.bot${def.routePrefix}/` : 'https://peppy.bot/';
}
