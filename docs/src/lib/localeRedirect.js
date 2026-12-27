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

	/** @type {Record<string, string>} */
	const prefixes = {
		en: '',
		fr: '/fr',
		'zh-hant': '/zh-hant',
		'zh-hans': '/zh-hans',
		ja: '/ja',
	};

	const path = location.pathname || '/';
	const firstSegment = (path.split('/')[1] || '').toLowerCase();
	if (
		firstSegment === 'fr' ||
		firstSegment === 'zh-hant' ||
		firstSegment === 'zh-hans' ||
		firstSegment === 'ja'
	) {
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
		if (primary === 'ja') return 'ja';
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

	let target = null;
	try {
		const stored = (localStorage.getItem('peppy-locale') || '').trim().toLowerCase();
		if (Object.hasOwn(prefixes, stored)) target = stored;
	} catch {}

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
	const prefix = prefixes[target];
	if (!prefix) return;
	const destPath = path === '/' ? `${prefix}/` : `${prefix}${path}`;
	location.replace(destPath + location.search + location.hash);
}
