import test from 'node:test';
import assert from 'node:assert/strict';
import { installCompositionFormGuard } from '../public/form-composition.mjs';

function fixture() {
  const listeners = new Map();
  installCompositionFormGuard({
    addEventListener(type, callback, capture) {
      assert.equal(capture, true);
      listeners.set(type, callback);
    }
  });
  const form = {},
    input = { form },
    button = { form };
  const fire = (type, properties) => {
    const event = {
      ...properties,
      prevented: false,
      stopped: false,
      preventDefault() {
        this.prevented = true;
      },
      stopImmediatePropagation() {
        this.stopped = true;
      }
    };
    listeners.get(type)(event);
    return event;
  };
  return { form, input, button, fire };
}

test('IME confirmation cannot implicitly submit a form and does not cancel composition keys', () => {
  const { form, input, fire } = fixture();
  fire('compositionstart', { target: input });
  const key = fire('keydown', { target: input, key: 'Enter', code: 'Enter', isComposing: true });
  assert.equal(key.prevented, false);
  fire('compositionend', { target: input });
  const submit = fire('submit', { target: form });
  assert.equal(submit.prevented, true);
  assert.equal(submit.stopped, true);
  fire('keydown', { target: input, key: 'Enter', code: 'Enter', isComposing: false });
  assert.equal(fire('submit', { target: form }).prevented, false);
});

test('legacy IME key codes, focus changes and explicit pointer actions do not leave a stale guard', () => {
  const { form, input, button, fire } = fixture();
  const other = {};
  fire('keydown', { target: input, key: 'Process', code: 'NumpadEnter', keyCode: 229 });
  assert.equal(fire('submit', { target: other }).prevented, false);
  assert.equal(fire('submit', { target: form }).prevented, true);
  fire('compositionstart', { target: input });
  assert.equal(fire('submit', { target: form }).prevented, true);
  fire('focusout', { target: input });
  assert.equal(fire('submit', { target: form }).prevented, false);
  fire('compositionstart', { target: input });
  fire('keydown', { target: input, key: 'Enter', code: 'Enter', isComposing: true });
  fire('compositionend', { target: input });
  fire('pointerdown', { target: button });
  assert.equal(fire('submit', { target: form }).prevented, false);
});
