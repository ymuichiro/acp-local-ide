import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { composerKeyAction, configureSendShortcut } from '../public/commands.mjs';

test('composer shortcuts leave IME composition and legacy keyCode 229 untouched', () => {
  for (const key of ['Enter', 'Tab', 'ArrowDown', 'ArrowUp', 'Escape']) {
    for (const composing of [{ isComposing: true }, { isComposing: false, keyCode: 229 }]) {
      assert.equal(composerKeyAction({ key, metaKey: true, ...composing }, true, 'cmd'), null);
    }
  }
});

test('composer shortcuts retain normal picker and sending behavior', () => {
  for (const [key, expected] of [
    ['Tab', 'select'],
    ['ArrowDown', 'next'],
    ['ArrowUp', 'previous'],
    ['Escape', 'dismiss']
  ]) {
    assert.equal(composerKeyAction({ key }, true), expected);
    assert.equal(composerKeyAction({ key }, false), null);
  }
});

const shortcuts = {
  cmd: { metaKey: true },
  ctrl: { ctrlKey: true },
  enter: {}
};

test('only the selected shortcut sends', () => {
  for (const open of [true, false]) {
    for (const [name, keys] of Object.entries(shortcuts)) {
      const event = { key: 'Enter', ...keys };
      for (const choice of Object.keys(shortcuts)) {
        assert.equal(composerKeyAction(event, open, choice), name === choice ? 'send' : null);
      }
      for (const extra of [
        { shiftKey: true },
        { altKey: true },
        { ctrlKey: true, metaKey: true },
        { repeat: true },
        { isComposing: true },
        { keyCode: 229 }
      ]) {
        assert.equal(composerKeyAction({ ...event, ...extra }, open, name), null);
      }
      assert.equal(composerKeyAction({ key: 'Tab', ...keys }, true, name), 'select');
    }
  }
});

const html = readFileSync(new URL('../public/index.html', import.meta.url), 'utf8');
const options = html.match(/<select id="send-shortcut"[^>]*>([\s\S]*?)<\/select>/)[1];

function settings(client, saved) {
  const select = { value: '', options: [] };
  for (const [, value, textContent] of options.matchAll(/<option value="(\w+)">([^<]+)<\/option>/g)) {
    select.options.push({
      value,
      textContent,
      remove() {
        select.options.splice(select.options.indexOf(this), 1);
      }
    });
  }
  configureSendShortcut(select, client, {
    getItem(key) {
      assert.equal(key, 'acp-send-shortcut');
      if (saved instanceof Error) throw saved;
      return saved;
    }
  });
  return select;
}

for (const [platform, legacy, expected] of [
  ['macOS', 'MacIntel', ['cmd', 'ctrl', 'enter']],
  ['Windows', 'Win32', ['ctrl', 'enter']],
  ['Linux', 'Linux x86_64', ['ctrl', 'enter']]
]) {
  test(
    platform + ' configures the available shortcuts, restores supported choices and sends on the selected key',
    () => {
      const client = { userAgentData: { platform }, platform: platform === 'macOS' ? 'Win32' : 'MacIntel' };
      for (const browser of [
        client,
        { platform: legacy },
        { userAgent: platform === 'macOS' ? 'Mozilla/5.0 (Macintosh; Intel Mac OS X)' : 'Mozilla/5.0 (' + legacy + ')' }
      ]) {
        for (const saved of [null, 'invalid', new Error('blocked'), ...Object.keys(shortcuts)]) {
          const { value, options } = settings(browser, saved);
          assert.deepEqual(
            options.map((o) => o.value),
            expected
          );
          assert.deepEqual(
            options.filter((o) => o.textContent.endsWith('（標準）')).map((o) => o.value),
            [expected[0]]
          );
          assert.equal(value, expected.includes(saved) ? saved : expected[0]);
          for (const [choice, keys] of Object.entries(shortcuts)) {
            assert.equal(composerKeyAction({ key: 'Enter', ...keys }, false, value), choice === value ? 'send' : null);
          }
        }
      }
    }
  );
}
