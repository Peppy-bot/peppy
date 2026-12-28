import assert from 'node:assert/strict';
import { test } from 'node:test';
import { copyButtonLabel, textToCopy } from './codeCopy.mjs';

test('terminal frames copy the commands without their comment lines', () => {
	const code = '# Install peppy\ncurl -fsSL https://peppy.bot/install.sh | sh\n\n  # then check it\npeppy info\n';
	assert.equal(textToCopy(code, true), 'curl -fsSL https://peppy.bot/install.sh | sh\npeppy info');
});

test('code frames copy their source unchanged, comments included', () => {
	const code = '# a comment\nprint("hello")\n';
	assert.equal(textToCopy(code, false), code);
});

test('a titled block names the button after its title', () => {
	assert.equal(copyButtonLabel('  peppy.json5 ', '{}'), 'Copy peppy.json5');
});

test('an untitled block names the button after its first line', () => {
	assert.equal(copyButtonLabel(undefined, '\n  peppy info\npeppy stack list'), 'Copy code: peppy info');
});

test('a long first line is shortened in the button name', () => {
	const line = 'peppy stack launch openarm_simulation --with mujoco --with web_commander';
	assert.equal(copyButtonLabel('', line), 'Copy code: peppy stack launch openarm_simulation --with muj…');
});

test('a block with no text gets a generic name', () => {
	assert.equal(copyButtonLabel(undefined, '   '), 'Copy code');
});

test('copy button labels localize for each supported locale', () => {
	assert.equal(copyButtonLabel('peppy.json5', '{}', 'fr'), 'Copier peppy.json5');
	assert.equal(copyButtonLabel('peppy.json5', '{}', 'es'), 'Copiar peppy.json5');
	assert.equal(copyButtonLabel(undefined, 'peppy info', 'es'), 'Copiar código: peppy info');
	assert.equal(copyButtonLabel(undefined, 'peppy info', 'zh-Hant'), '複製程式碼：peppy info');
	assert.equal(copyButtonLabel(undefined, 'peppy info', 'zh-Hans'), '复制代码：peppy info');
	assert.equal(copyButtonLabel('peppy.json5', '{}', 'ja'), 'peppy.json5 をコピー');
	assert.equal(copyButtonLabel('peppy.json5', '{}', 'ko'), 'peppy.json5 복사');
	assert.equal(copyButtonLabel(undefined, 'peppy info', 'ko'), '코드 복사: peppy info');
});
