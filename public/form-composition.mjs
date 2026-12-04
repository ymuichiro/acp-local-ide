// Prevent implicit form submission from an IME confirmation key while leaving
// the key event itself untouched so the input method can commit the text.
export function installCompositionFormGuard(root) {
  const composing = new WeakMap();
  const pendingEnter = new WeakSet();
  const formFor = (target) => target?.form || target?.closest?.('form') || null;

  root.addEventListener(
    'compositionstart',
    (event) => {
      const form = formFor(event.target);
      if (form) composing.set(form, event.target);
    },
    true
  );
  root.addEventListener(
    'compositionend',
    (event) => {
      const form = formFor(event.target);
      if (form && composing.get(form) === event.target) composing.delete(form);
    },
    true
  );
  root.addEventListener(
    'focusout',
    (event) => {
      const form = formFor(event.target);
      if (form && composing.get(form) === event.target) composing.delete(form);
    },
    true
  );
  root.addEventListener(
    'pointerdown',
    (event) => {
      const form = formFor(event.target);
      if (form) pendingEnter.delete(form);
    },
    true
  );
  root.addEventListener(
    'keydown',
    (event) => {
      if (event.key !== 'Enter' && event.code !== 'Enter' && event.code !== 'NumpadEnter') return;
      const form = formFor(event.target);
      if (!form) return;
      if (event.isComposing || event.keyCode === 229 || composing.has(form)) pendingEnter.add(form);
      else pendingEnter.delete(form);
    },
    true
  );
  root.addEventListener(
    'submit',
    (event) => {
      const form = event.target;
      if (!form || (!composing.has(form) && !pendingEnter.has(form))) return;
      pendingEnter.delete(form);
      event.preventDefault();
      event.stopImmediatePropagation();
    },
    true
  );
}
