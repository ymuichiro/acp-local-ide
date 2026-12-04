import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import { gitFilePresentation } from '../public/model.mjs';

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
  let resolve;
  const promise = new Promise((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

function fixture() {
  const source = readFileSync(new URL('../public/app.mjs', import.meta.url), 'utf8');
  const start = source.indexOf('async function loadRustDiff()');
  const end = source.indexOf('\nfunction openManage(', start);
  const invalidateStart = source.indexOf('function invalidateDiff()');
  const invalidateEnd = source.indexOf('\nfunction closeUsagePopover(', invalidateStart);
  assert.ok(start >= 0 && end > start && invalidateStart >= 0 && invalidateEnd > invalidateStart);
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
  elements['diff-scope'].value = 'worktree';
  elements['copy-diff'].disabled = true;
  const secondStarted = deferred(),
    secondResult = deferred();
  const files = ['first.txt', 'second.txt'].map((path) => ({ path, oldPath: null, kind: 'modified' }));
  const scope = {
    S: { active: { sessionId: 'one', epoch: 'epoch', cwd: '/workspace' } },
    rustWorkspaces: [{ id: 1, path: '/workspace' }],
    previewSession: null,
    diffRequest: 1,
    untrackedRequest: 0,
    diffController: null,
    currentDiff: '',
    diffFiles: [],
    AbortController,
    TextEncoder,
    gitFilePresentation,
    rustActiveTarget: (active) => ({ epoch: active.epoch }),
    sessionIdentity: (active) => active?.sessionId ?? null,
    $: (id) => {
      assert.ok(elements[id], `unexpected element: ${id}`);
      return elements[id];
    },
    el: (_tag, _className, text = '') => new Element(text),
    document: { createDocumentFragment: () => new Element('', true), createTextNode: (text) => new Element(text) },
    T: { noChanges: 'No changes' },
    guard: (fn) => fn,
    fileReferenceLabels: () => [],
    api: async (_url, body) => {
      if (body.scope === 'untracked') return { files: [], incomplete: false };
      if (!body.path) return { files, incomplete: false };
      if (body.path === 'first.txt') return { text: '+first' };
      secondStarted.resolve();
      return secondResult.promise;
    }
  };
  const load = vm.runInNewContext(`(${source.slice(start, end)})`, scope);
  const invalidate = vm.runInNewContext(`(${source.slice(invalidateStart, invalidateEnd)})`, scope);
  return { scope, elements, secondStarted, secondResult, load, invalidate };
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
  assert.equal(f.scope.diffFiles[0].node.scrolled, true);

  f.secondResult.resolve({ text: '+second' });
  await loading;
  assert.equal(rows[1].disabled, false);
  assert.match(f.elements['diff-output'].textContent, /second\.txt/);
  assert.equal(f.elements['copy-diff'].disabled, false);
  assert.match(f.scope.currentDiff, /first\.txt[\s\S]*second\.txt/);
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
  assert.equal(f.scope.currentDiff, '');
  assert.equal(f.scope.diffFiles.length, 0);
});
