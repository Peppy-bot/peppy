// @ts-check
// Client side of the code block copy buttons (expressiveCodeCopyButton.mjs).
// Expressive Code inlines `copyButtonClient` as a module once per page, from
// its source text, so the function must not refer to anything outside itself.
//
// One delegated listener serves every button: the copied text is the block
// source stored on the button, not the rendered text of an element, so the
// buttons do not use Invoker Commands. Each outcome sets data-copied or
// data-failed on the button and writes the message into the sibling
// role="status" bubble, which is both the visible feedback and the live
// region. The button is never disabled, so focus stays and a failed copy can
// be retried. The buttons show once this script has run (data-copy-ready).
//
// The same module names the scrollable code regions: Expressive Code makes an
// overflowing <pre> focusable with role="region", and this script gives that
// region the frame's caption as its name.
/** Runs in the browser. */
export function copyButtonClient() {
	const feedbackMilliseconds = 2000;
	const timers = new WeakMap();
	let lastMessage = '';

	/** @type {Record<string, { copied: string; failed: string; code: string }>} */
	const messagesByLang = {
		en: { copied: 'Copied', failed: 'Copy failed', code: 'Code' },
		fr: { copied: 'Copié', failed: 'Échec de la copie', code: 'Code' },
		es: { copied: 'Copiado', failed: 'Error al copiar', code: 'Código' },
		'zh-hant': { copied: '已複製', failed: '複製失敗', code: '程式碼' },
		'zh-hans': { copied: '已复制', failed: '复制失败', code: '代码' },
		ja: { copied: 'コピーしました', failed: 'コピーに失敗しました', code: 'コード' },
		ko: { copied: '복사됨', failed: '복사 실패', code: '코드' },
	};
	const activeLang = (document.documentElement.lang || 'en').toLowerCase();
	const messages = messagesByLang[activeLang] ?? messagesByLang.en;

	/** @param {HTMLElement} button @param {boolean} ok */
	function report(button, ok) {
		const tip = /** @type {HTMLElement} */ (button.nextElementSibling);
		clearTimeout(timers.get(button));
		button.removeAttribute('data-copied');
		button.removeAttribute('data-failed');
		tip.textContent = '';
		let message = ok ? messages.copied : messages.failed;
		// VoiceOver skips a message equal to the previous one; a trailing
		// no-break space makes it differ without being read aloud.
		if (message === lastMessage) message += ' ';
		lastMessage = message;
		button.setAttribute(ok ? 'data-copied' : 'data-failed', '');
		requestAnimationFrame(() => {
			tip.textContent = message;
		});
		timers.set(
			button,
			setTimeout(() => {
				button.removeAttribute('data-copied');
				button.removeAttribute('data-failed');
				tip.textContent = '';
			}, feedbackMilliseconds)
		);
	}

	/** @param {HTMLElement} button */
	async function copy(button) {
		// U+007F stands for a newline in data-code (encodedNewline in codeCopy.mjs).
		const text = (button.dataset.code ?? '').replaceAll('\x7F', '\n');
		try {
			await navigator.clipboard.writeText(text);
			report(button, true);
		} catch {
			report(button, false);
		}
	}

	document.addEventListener('click', (event) => {
		if (event.defaultPrevented || !(event.target instanceof Element)) return;
		const button = event.target.closest('button.peppy-copy__button');
		if (!(button instanceof HTMLElement)) return;
		copy(button);
	});
	// The buttons stay hidden until this listener exists, so a page whose
	// scripts are slow or blocked never shows a button that does nothing.
	document.documentElement.dataset.copyReady = '';

	/** @param {Element} pre */
	function nameRegion(pre) {
		if (pre.getAttribute('role') !== 'region') {
			pre.removeAttribute('aria-label');
			return;
		}
		const caption = pre.closest('.frame')?.querySelector(':scope > figcaption');
		pre.setAttribute('aria-label', caption?.textContent?.trim() || messages.code);
	}

	document.querySelectorAll('.expressive-code pre[role="region"]').forEach(nameRegion);
	new MutationObserver((records) => {
		for (const record of records) {
			if (record.target instanceof Element && record.target.matches('.expressive-code pre')) {
				nameRegion(record.target);
			}
		}
	}).observe(document.body, { subtree: true, attributeFilter: ['role'] });
}
