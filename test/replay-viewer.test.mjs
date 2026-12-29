import test from 'node:test';
import assert from 'node:assert/strict';
import { createReplayViewer, replayEntryText, validateReplayPage } from '../public/replay-viewer.mjs';

const target = { sessionId: 's', epoch: 'e' };
const entry = (index, text) => ({
  index,
  params: {
    sessionId: 's',
    update: {
      sessionUpdate: 'agent_message_chunk',
      content: { type: 'text', text }
    }
  }
});

test('replay pages require an exact target and contiguous bounded positions', () => {
  const page = { start: 0, total: 3, next: 2, entries: [entry(0, 'a'), entry(1, 'b')] };
  assert.equal(validateReplayPage(page, target, 0), page);
  for (const bad of [
    { ...page, start: 1 },
    { ...page, next: 1 },
    { ...page, total: 8193 },
    { ...page, entries: [entry(1, 'bad')] },
    { ...page, entries: [] },
    { ...page, entries: [{ ...entry(0, 'bad'), params: { sessionId: 'other', update: {} } }] },
    { ...page, entries: [{ index: 0, params: entry(0, 'a').params, omittedBytes: 300000 }] },
    { ...page, entries: [{ index: 0, omittedBytes: 1 }] }
  ])
    assert.throws(() => validateReplayPage(bad, target, 0));
  assert.throws(() => validateReplayPage(page, target, 0, 4));
  assert.doesNotThrow(() =>
    validateReplayPage({ start: 0, total: 1, next: null, entries: [{ index: 0, omittedBytes: 300000 }] }, target, 0)
  );
});

class Element {
  constructor(tag, ownerDocument) {
    this.ownerDocument = ownerDocument;
    this.type = tag === 'button' ? 'submit' : '';
    this.isConnected = true;
    this.className = '';
    this.classList = {
      remove: (...classes) => {
        this.className = this.className
          .split(' ')
          .filter((entry) => !classes.includes(entry))
          .join(' ');
      },
      add: (...classes) => {
        this.className = [...new Set([...this.className.split(' ').filter(Boolean), ...classes])].join(' ');
      }
    };
    this.tag = tag;
    this.localName = tag;
    this.children = [];
    this.listeners = {};
    this.textContent = '';
    this.open = false;
  }
  append(...children) {
    this.children.push(...children);
  }
  replaceChildren(...children) {
    this.children = children;
  }
  setAttribute() {}
  addEventListener(name, callback) {
    (this.listeners[name] ??= []).push(callback);
  }
  removeEventListener(name, listener) {
    this.listeners[name] = (this.listeners[name] ?? []).filter((entry) => entry !== listener);
  }
  fire(name) {
    for (const callback of this.listeners[name] ?? []) callback({ target: this });
  }
  click() {
    if (!this.disabled) this.fire('click');
  }
  contains(element) {
    return this === element || this.children.some((child) => child.contains(element));
  }
  matches(selector) {
    return selector === ':disabled' && !!this.disabled;
  }
  closest() {
    return null;
  }
  getClientRects() {
    return this.isConnected ? [{}] : [];
  }
  focus() {
    this.ownerDocument.activeElement = this;
  }
  showModal() {
    this.open = true;
  }
  close() {
    this.open = false;
    this.fire('close');
  }
}
const makeDocument = () => {
  const document = { defaultView: { getComputedStyle: () => ({ visibility: 'visible' }) } };
  document.createElement = (tag) => new Element(tag, document);
  document.body = document.createElement('body');
  document.activeElement = document.body;
  return document;
};
function find(node, predicate) {
  if (predicate(node)) return node;
  for (const child of node.children) {
    const match = find(child, predicate);
    if (match) return match;
  }
  return null;
}
const tick = () => new Promise((resolve) => setImmediate(resolve));

test('viewer pages safely render untrusted text and keep history separate', async () => {
  const document = makeDocument(),
    calls = [];
  const viewer = createReplayViewer({
    document,
    request: async ({ start }) => {
      calls.push(start);
      return start === 0
        ? { start: 0, total: 3, next: 2, entries: [entry(0, '<img src=x onerror=alert(1)>'), entry(1, 'second')] }
        : { start: 2, total: 3, next: null, entries: [entry(2, 'third')] };
    }
  });
  viewer.open({ target, credential: 'token', current: () => true });
  await tick();
  const button = (name) => find(viewer.dialog, (node) => node.tag === 'button' && node.textContent === name);
  const records = find(viewer.dialog, (node) => node.className === 'replay-viewer-records');
  assert.equal(find(records, (node) => node.tag === 'pre').textContent, '<img src=x onerror=alert(1)>');
  assert.equal(
    find(records, (node) => node.tag === 'img'),
    null
  );
  assert.equal(button('前の通知').disabled, true);
  button('次の通知').click();
  button('次の通知').click();
  await tick();
  assert.deepEqual(calls, [0, 2]);
  assert.equal(find(records, (node) => node.tag === 'pre').textContent, 'third');
  assert.equal(button('次の通知').disabled, true);
  button('前の通知').click();
  await tick();
  assert.deepEqual(calls, [0, 2, 0]);
  button('閉じる').click();
  assert.equal(viewer.dialog.open, false);
  assert.equal(records.children.length, 0);
});

test('viewer aborts and clears a delayed response after a session changes', async () => {
  const document = makeDocument();
  let finish,
    active = true,
    signal;
  const viewer = createReplayViewer({
    document,
    request: (args) => {
      signal = args.signal;
      return new Promise((resolve) => {
        finish = resolve;
      });
    }
  });
  viewer.open({ target, credential: 'token', current: () => active });
  const records = find(viewer.dialog, (node) => node.className === 'replay-viewer-records');
  active = false;
  viewer.refresh();
  assert.equal(signal.aborted, true);
  assert.equal(viewer.dialog.open, false);
  finish({ start: 0, total: 1, next: null, entries: [entry(0, 'old session secret')] });
  await tick();
  assert.equal(records.children.length, 0);
  assert.equal(
    find(viewer.dialog, (node) => node.textContent.includes('old session secret')),
    null
  );
});

test('viewer can jump near the latest notifications and return to the prior page', async () => {
  const document = makeDocument(),
    calls = [];
  const viewer = createReplayViewer({
    document,
    request: async ({ start }) => {
      calls.push(start);
      return { start, total: 100, next: start + 2, entries: [entry(start, 'first'), entry(start + 1, 'second')] };
    }
  });
  viewer.open({ target, credential: 'token', current: () => true });
  await tick();
  const button = (name) => find(viewer.dialog, (node) => node.tag === 'button' && node.textContent === name);
  button('最後の通知付近').click();
  await tick();
  assert.deepEqual(calls, [0, 68]);
  assert.equal(button('最後の通知付近').disabled, true);
  button('前の通知').click();
  await tick();
  assert.deepEqual(calls, [0, 68, 0]);
  viewer.close();
});

test('viewer does not render inline binary and limits long details', () => {
  const binary = {
    index: 0,
    params: {
      sessionId: 's',
      update: {
        sessionUpdate: 'user_message_chunk',
        content: { type: 'image', mimeType: 'image/png', data: 'secret-base64' }
      }
    }
  };
  assert.ok(!replayEntryText(binary).text.includes('secret-base64'));
  assert.equal(
    replayEntryText({ index: 0, params: { sessionId: 's', update: { sessionUpdate: '__proto__' } } }).label,
    'その他の通知'
  );
  const long = replayEntryText(entry(0, 'a'.repeat(100000))).text;
  assert.ok(long.length < 66000);
  assert.match(long, /省略/);
  assert.match(replayEntryText({ index: 0, omittedBytes: 300000 }).text, /書き出し/);
});
