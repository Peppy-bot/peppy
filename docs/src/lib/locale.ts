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

export function getLocaleByCode(code: string | null | undefined): LocaleDefinition {
	if (!code) return LOCALES[0];
	return LOCALES_BY_CODE.get(code.toLowerCase()) ?? LOCALES[0];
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

export function platformUrlForLocale(locale: LocaleCode): string {
	const def = getLocaleByCode(locale);
	return def.routePrefix ? `https://peppy.bot${def.routePrefix}/` : 'https://peppy.bot/';
}
