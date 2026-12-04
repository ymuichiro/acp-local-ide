import test from 'node:test';
import assert from 'node:assert/strict';
import { composerKeyAction } from '../public/commands.mjs';

test('composer shortcuts leave IME composition and legacy keyCode 229 untouched', () => {
  for (const key of ['Enter', 'Tab', 'ArrowDown', 'ArrowUp', 'Escape']) {
    for (const composing of [{ isComposing: true }, { isComposing: false, keyCode: 229 }]) {
      assert.equal(composerKeyAction({ key, ctrlKey: true, ...composing }, true), null);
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
  assert.equal(composerKeyAction({ key: 'Enter', ctrlKey: true }, true), 'send');
  assert.equal(composerKeyAction({ key: 'Enter', ctrlKey: true }, false), 'send');
  assert.equal(composerKeyAction({ key: 'Enter', ctrlKey: false }, true), null);
});
