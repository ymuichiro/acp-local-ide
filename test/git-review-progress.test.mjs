import test from 'node:test';
import assert from 'node:assert/strict';
import { createGitReview } from '../public/git-review.mjs';

// Exercise the actual browser orchestration with a delayed Git response.
class Element {
  constructor(text = '', fragment = false) {
    this.children = [];
    this.parent = null;
    this.text = text;
    this.fragment = fragment;
    this.disabled = false;
    this.hidden = false;
    this.listeners = {};
  }
  append(...nodes) {
    for (const node of nodes) {
      if (node.fragment) {
        this.append(...node.children);
        node.children = [];
        continue;
      }
      node.parent = this;
      this.children.push(node);
    }
  }
  replaceChildren(...nodes) {
    for (const child of this.children) child.parent = null;
    this.children = [];
    this.text = '';
    this.append(...nodes);
  }
  get textContent() {
    return this.text + this.children.map((node) => node.textContent).join('');
  }
  set textContent(value) {
    this.replaceChildren();
    this.text = value;
  }
  remove() {
    if (this.parent) this.parent.children = this.parent.children.filter((node) => node !== this);
    this.parent = null;
  }
  addEventListener(name, listener) {
    this.listeners[name] = listener;
  }
  get isConnected() {
    return !!this.parent;
  }
  scrollIntoView() {
    this.scrolled = true;
  }
}

function deferred() {
  let resolve, reject;
  const promise = new Promise((done, fail) => {
    resolve = done;
    reject = fail;
  });
  return { promise, resolve, reject };
}

function fixture() {
  const ids = [
    'base-label',
    'git-refs',
    'diff-note',
    'changed-files-count',
    'changed-files-section',
    'changed-files-list',
    'copy-diff',
    'diff-output',
    'untracked-list',
    'untracked-preview',
    'untracked-section',
    'diff-scope',
    'diff-base'
  ];
  const elements = Object.fromEntries(ids.map((id) => [id, new Element()]));
  elements['diff-scope'].value = 'working';
  elements['copy-diff'].disabled = true;
  const secondStarted = deferred(),
    secondResult = deferred();
  const files = ['first.txt', 'second.txt'].map((path) => ({ path, oldPath: null, kind: 'modified' }));
  let secondCalls = 0;
  const scope = {
    active: { sessionId: 'one', agentProfileId: 'test', rowId: 1, epoch: 'epoch', cwd: '/workspace' },
    workspaces: [{ id: 1, path: '/workspace' }],
    previewSession: null,
    composingNew: false,
    api: async (_url, body) => {
      if (body.scope === 'untracked') return { files: [], incomplete: false };
      if (!body.path) return { files, incomplete: false };
      if (body.path === 'first.txt') return { text: '+first' };
      secondCalls++;
      if (secondCalls > 1) return { text: '+second-retried' };
      secondStarted.resolve();
      return secondResult.promise;
    }
  };
  const review = createGitReview({
    context: () => scope,
    activeTarget: (active) => ({ epoch: active.epoch }),
    $: (id) => {
      assert.ok(elements[id], `unexpected element: ${id}`);
      return elements[id];
    },
    el: (_tag, _className, text = '') => new Element(text),
    document: { createDocumentFragment: () => new Element('', true), createTextNode: (text) => new Element(text) },
    noChanges: 'No changes',
    noSession: 'No session',
    guard: (fn) => fn,
    api: (...args) => scope.api(...args)
  });
  return { scope, elements, secondStarted, secondResult, review, load: review.load, invalidate: review.invalidate };
}

test('a completed file is visible while another file is still loading', async () => {
  const f = fixture();
  const loading = f.load();
  await f.secondStarted.promise;
  const rows = f.elements['changed-files-list'].children;
  assert.equal(rows.length, 2);
  assert.equal(rows[0].disabled, false);
  assert.equal(rows[1].disabled, true);
  assert.match(f.elements['diff-output'].textContent, /first\.txt/);
  assert.doesNotMatch(f.elements['diff-output'].textContent, /second\.txt/);
  assert.equal(f.elements['copy-diff'].disabled, true, 'copy waits for all files');
  rows[0].listeners.click();
  assert.equal(f.review.files[0].node.scrolled, true);

  f.secondResult.resolve({ text: '+second' });
  await loading;
  assert.equal(rows[1].disabled, false);
  assert.match(f.elements['diff-output'].textContent, /second\.txt/);
  assert.equal(f.elements['copy-diff'].disabled, false);
  assert.match(f.review.text, /first\.txt[\s\S]*second\.txt/);
});

test('a delayed result cannot restore a diff after the view is invalidated', async () => {
  const f = fixture();
  const loading = f.load();
  await f.secondStarted.promise;
  f.invalidate();
  f.secondResult.resolve({ text: '+second' });
  await loading;
  assert.equal(f.elements['diff-output'].textContent, '');
  assert.equal(f.elements['changed-files-list'].children.length, 0);
  assert.equal(f.elements['copy-diff'].disabled, true);
  assert.equal(f.review.text, '');
  assert.equal(f.review.files.length, 0);
});

test('a failed file leaves the completed diff available for copying and refresh can recover it', async () => {
  const f = fixture();
  const loading = f.load();
  await f.secondStarted.promise;
  f.secondResult.reject(new Error('connection interrupted'));
  await loading;
  assert.match(f.elements['diff-output'].textContent, /first\.txt/);
  assert.doesNotMatch(f.elements['diff-output'].textContent, /second\.txt/);
  assert.equal(f.elements['changed-files-list'].children[1].disabled, true);
  assert.match(f.elements['diff-note'].textContent, /connection interrupted/);
  assert.equal(f.elements['copy-diff'].disabled, false);
  assert.match(f.review.text, /first\.txt/);
  assert.doesNotMatch(f.review.text, /second\.txt/);

  await f.load();
  assert.match(f.review.text, /first\.txt[\s\S]*second-retried/);
  assert.equal(f.elements['changed-files-list'].children[1].disabled, false);
  assert.doesNotMatch(f.elements['diff-note'].textContent, /connection interrupted/);
});

test('an older untracked preview cannot replace a newer selection', async () => {
  const f = fixture();
  const first = deferred();
  f.scope.api = async (_url, body) => {
    if (body.scope !== 'untracked') return { files: [], incomplete: false };
    if (!body.path) return { files: [{ path: 'first.txt' }, { path: 'second.txt' }], incomplete: false };
    return body.path === 'first.txt' ? first.promise : { text: 'second content' };
  };
  await f.load();
  const rows = f.elements['untracked-list'].children;
  const pending = rows[0].listeners.click();
  await rows[1].listeners.click();
  assert.equal(f.elements['untracked-preview'].textContent, 'second content');
  first.resolve({ text: 'stale first content' });
  await pending;
  assert.equal(f.elements['untracked-preview'].textContent, 'second content');
});
