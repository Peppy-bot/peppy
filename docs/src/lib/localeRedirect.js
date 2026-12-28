// @ts-check
/**
 * Self-contained inline browser redirect for unprefixed root documentation
 * pages. Head.astro serializes this function into an inline `<script>` on
 * localizable English pages only, so prefixed pages never include or execute
 * it. It must not reference symbols outside itself.
 */
export function localeRedirectClient() {
	const botRe =
		/bot|crawl|spider|slurp|mediapartners|bingpreview|facebookexternalhit|twitterbot|linkedinbot|whatsapp|telegrambot|slackbot|discordbot|applebot|yandex|baiduspider|duckduckbot|sogou|exabot|ia_archiver/i;
	if (botRe.test(navigator.userAgent || '')) return;

	/** @type {Record<string, { prefix: string, canonical: string }>} */
	const locales = {
		en: { prefix: '', canonical: 'en' },
		fr: { prefix: '/fr', canonical: 'fr' },
		es: { prefix: '/es', canonical: 'es' },
		'zh-hant': { prefix: '/zh-hant', canonical: 'zh-Hant' },
		'zh-hans': { prefix: '/zh-hans', canonical: 'zh-Hans' },
		ja: { prefix: '/ja', canonical: 'ja' },
		ko: { prefix: '/ko', canonical: 'ko' },
	};

	const path = location.pathname || '/';
	const firstSegment = (path.split('/')[1] || '').toLowerCase();
	if (firstSegment && firstSegment !== 'en' && Object.hasOwn(locales, firstSegment)) {
		return;
	}

	/** @param {string} tag */
	function matchTag(tag) {
		const parts = String(tag)
			.trim()
			.replaceAll('_', '-')
			.toLowerCase()
			.split('-')
			.filter(Boolean);
		const primary = parts[0];
		if (primary === 'en') return 'en';
		if (primary === 'fr') return 'fr';
		if (primary === 'es') return 'es';
		if (primary === 'ja') return 'ja';
		if (primary === 'ko') return 'ko';
		if (primary !== 'zh') return null;

		let script = null;
		let region = null;
		for (let i = 1; i < parts.length; i += 1) {
			const part = parts[i];
			if (part.length === 1) break;
			if (!script && /^[a-z]{4}$/.test(part)) script = part;
			else if (!region && (/^[a-z]{2}$/.test(part) || /^\d{3}$/.test(part))) region = part;
		}
		if (script === 'hant') return 'zh-hant';
		if (script === 'hans') return 'zh-hans';
		if (script !== null) return null;
		if (region === 'tw' || region === 'hk' || region === 'mo') return 'zh-hant';
		if (region === 'cn' || region === 'sg' || region === 'my' || region === null) return 'zh-hans';
		return null;
	}

	// Honour an explicit `?lang=<locale>` choice from the picker (handles new-tab
	// opens and browsers with blocked localStorage) and clean the marker out of
	// the address bar.
	let explicit = null;
	let cleanSearch = location.search || '';
	if (cleanSearch) {
		try {
			const params = new URLSearchParams(cleanSearch);
			const rawLang = (params.get('lang') || '').trim().toLowerCase();
			if (Object.hasOwn(locales, rawLang)) {
				explicit = rawLang;
				params.delete('lang');
				const rest = params.toString();
				cleanSearch = rest ? `?${rest}` : '';
				try {
					localStorage.setItem('peppy-locale', locales[rawLang].canonical);
				} catch {}
				if (rawLang === 'en' && typeof history !== 'undefined' && history.replaceState) {
					history.replaceState(null, '', path + cleanSearch + (location.hash || ''));
					return;
				}
			}
		} catch {}
	}

	let target = explicit;
	if (target === null) {
		try {
			const stored = (localStorage.getItem('peppy-locale') || '').trim().toLowerCase();
			if (Object.hasOwn(locales, stored)) target = stored;
		} catch {}
	}

	if (target === null) {
		const langs =
			Array.isArray(navigator.languages) && navigator.languages.length > 0
				? navigator.languages
				: navigator.language
					? [navigator.language]
					: [];
		for (let i = 0; i < langs.length; i += 1) {
			const matched = matchTag(langs[i]);
			if (matched) {
				target = matched;
				break;
			}
		}
	}

	if (!target || target === 'en') return;
	const prefix = locales[target].prefix;
	if (!prefix) return;
	const destPath = path === '/' ? `${prefix}/` : `${prefix}${path}`;
	location.replace(destPath + cleanSearch + (location.hash || ''));
}
