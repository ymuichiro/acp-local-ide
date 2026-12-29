import test from 'node:test';
import assert from 'node:assert/strict';
import {
  createReplayConfirmation,
  createReplayLibrary,
  recoverReplaySuffix,
  saveReplayCapture,
  validateSavedReplays
} from '../public/replay-library.mjs';
import { fetchSavedReplay } from '../public/history.mjs';

const snapshot = {
  id: '11111111-1111-4111-8111-111111111111',
  capturedAt: '2026-11-05T00:00:00Z',
  entryCount: 2,
  byteCount: 200
};
const identity = { rowId: 1, agentProfileId: 'p', agentSessionId: 's' };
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
  close(value) {
    if (value !== undefined) this.returnValue = value;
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
const button = (root, label) => find(root, (node) => node.tag === 'button' && node.textContent === label);

test('replay confirmation presents literal text and resolves cancel, dismissal and acceptance once', async () => {
  const document = makeDocument(),
    confirmation = createReplayConfirmation({ document });
  const trigger = document.createElement('button');
  document.body.append(trigger);
  trigger.focus();
  const cancelled = confirmation.ask('<untrusted>');
  assert.equal(document.activeElement, button(confirmation.dialog, 'キャンセル'));
  assert.ok(find(confirmation.dialog, (node) => node.textContent === '<untrusted>'));
  assert.equal(
    find(confirmation.dialog, (node) => node.tag === 'untrusted'),
    null
  );
  assert.equal(await confirmation.ask('overlap'), false);
  button(confirmation.dialog, 'キャンセル').click();
  assert.equal(await cancelled, false);
  assert.equal(document.activeElement, trigger);
  const dismissed = confirmation.ask('again');
  confirmation.dialog.close();
  assert.equal(await dismissed, false);
  const accepted = confirmation.ask('confirm');
  button(confirmation.dialog, '続ける').click();
  assert.equal(await accepted, true);
  const dismissedAfterAccept = confirmation.ask('cancel following acceptance');
  confirmation.dialog.close();
  assert.equal(await dismissedAfterAccept, false);
  const laterFocus = document.createElement('input');
  document.body.append(laterFocus);
  const moved = confirmation.ask('another confirmation');
  laterFocus.focus();
  confirmation.dialog.close();
  assert.equal(await moved, false);
  assert.equal(document.activeElement, laterFocus);
});

test('saved replay metadata is bounded and uniquely identified', () => {
  assert.deepEqual(validateSavedReplays({ snapshots: [snapshot] }), [snapshot]);
  for (const snapshots of [
    null,
    [snapshot, snapshot],
    [{ ...snapshot, id: 'bad' }],
    [{ ...snapshot, entryCount: 0 }],
    [{ ...snapshot, byteCount: 65 * 1024 * 1024 + 1 }],
    [{ ...snapshot, capturedAt: 'not-a-date' }],
    Array(17).fill(snapshot)
  ]) {
    assert.throws(() => validateSavedReplays({ snapshots }), /一覧/);
  }
});

test('capture save requires current explicit intent and reports uncertain outcomes without retrying', async () => {
  let current = true,
    calls = 0;
  const options = {
    target: { sessionId: 's', epoch: 'e' },
    credential: 'secret',
    current: () => current,
    confirm: async () => true,
    request: async (path, body, credential) => {
      calls++;
      assert.equal(path, '/api/history/save-agent-replay');
      assert.equal(credential, 'secret');
      assert.deepEqual(body, { target: options.target });
      return { snapshot, alreadySaved: false };
    }
  };
  assert.equal((await saveReplayCapture({ ...options, confirm: () => false })).cancelled, true);
  assert.equal(calls, 0);
  await assert.rejects(
    saveReplayCapture({
      ...options,
      confirm: () => {
        current = false;
        return true;
      }
    }),
    /中止/
  );
  assert.equal(calls, 0);
  current = true;
  assert.deepEqual(await saveReplayCapture(options), { cancelled: false, snapshot, alreadySaved: false });
  await assert.rejects(
    saveReplayCapture({
      ...options,
      request: async () => {
        calls++;
        throw new Error('connection lost');
      }
    }),
    /結果を確認できません.*自動再試行していません/
  );
  assert.equal(calls, 2);
  await assert.rejects(
    saveReplayCapture({
      ...options,
      request: async () => {
        throw Object.assign(new Error('limit'), { status: 409, details: { kind: 'replay_snapshot_limit' } });
      }
    }),
    /上限に達しています/
  );
  await assert.rejects(
    saveReplayCapture({ ...options, request: async () => ({ snapshot, alreadySaved: 'yes' }) }),
    /結果を確認できません/
  );
});

test('replay recovery reviews the exact plan, requires confirmation, and never retries an unknown result', async () => {
  const target = { sessionId: 's', epoch: 'e' },
    plan = { matched: 2, remaining: 3, digest: 'a'.repeat(64) };
  let live = true,
    calls = [],
    accepted = false;
  const options = {
    target,
    credential: 'secret',
    current: () => live,
    confirm: async () => accepted,
    request: async (path, body, credential) => {
      calls.push({ path, body, credential });
      if (path.endsWith('/plan-replay-recovery')) return plan;
      assert.deepEqual(body, { target, plan });
      return { added: 3 };
    }
  };
  assert.deepEqual(await recoverReplaySuffix(options), { added: 0, cancelled: true });
  assert.equal(calls.length, 1);
  accepted = true;
  assert.deepEqual(await recoverReplaySuffix(options), { added: 3, cancelled: false });
  assert.equal(calls.length, 3);
  assert.ok(calls.every((call) => call.credential === 'secret'));
  await assert.rejects(
    recoverReplaySuffix({
      ...options,
      confirm: () => {
        live = false;
        return true;
      }
    }),
    /中止/
  );
  assert.equal(calls.length, 4);
  live = true;
  await assert.rejects(
    recoverReplaySuffix({
      ...options,
      request: async (path) => {
        calls.push({ path });
        if (path.endsWith('/plan-replay-recovery')) return plan;
        throw new Error('response lost');
      }
    }),
    /結果を確認できません.*自動再試行せず/
  );
  assert.equal(calls.length, 6);
  assert.deepEqual(await recoverReplaySuffix({ ...options, request: async () => ({ ...plan, remaining: 0 }) }), {
    added: 0,
    cancelled: false
  });
  await assert.rejects(
    recoverReplaySuffix({ ...options, request: async () => ({ ...plan, digest: 'invalid' }) }),
    /対象を確認/
  );
});

test('library scopes reads and deletion to the selected saved session and does not retry uncertain deletion', async () => {
  const document = makeDocument(),
    calls = [];
  let deleted = false,
    failDelete = true;
  const library = createReplayLibrary({
    document,
    confirm: async () => true,
    request: async (path, body, credential) => {
      calls.push({ path, body, credential });
      if (path.endsWith('/saved-replays')) return { snapshots: deleted ? [] : [snapshot] };
      if (path.endsWith('/saved-replay-page'))
        return {
          start: 0,
          total: 1,
          next: null,
          entries: [
            {
              index: 0,
              params: {
                sessionId: 's',
                update: {
                  sessionUpdate: 'agent_message_chunk',
                  content: { type: 'text', text: '<script>untrusted</script>' }
                }
              }
            }
          ]
        };
      if (path.endsWith('/delete-saved-replay')) {
        deleted = true;
        if (failDelete) throw new Error('response lost');
        return { deleted: true };
      }
      throw new Error('unexpected request');
    }
  });
  library.open({ identity, credential: 'secret', current: () => true });
  await tick();
  button(library.dialog, '表示').click();
  await tick();
  const viewer = document.body.children[1];
  assert.equal(find(viewer, (node) => node.tag === 'pre').textContent, '<script>untrusted</script>');
  assert.equal(
    find(viewer, (node) => node.tag === 'script'),
    null
  );
  assert.deepEqual(calls.at(-1).body, { ...identity, snapshotId: snapshot.id, start: 0 });
  button(viewer, '閉じる').click();
  button(library.dialog, '削除').click();
  await tick();
  assert.match(find(library.dialog, (node) => node.textContent.includes('自動再試行せず')).textContent, /一覧を更新/);
  assert.equal(button(library.dialog, '削除').disabled, true);
  assert.equal(calls.filter((call) => call.path.endsWith('/delete-saved-replay')).length, 1);
  assert.deepEqual(calls.at(-1).body, { ...identity, snapshotId: snapshot.id });
  failDelete = false;
  button(library.dialog, '一覧を更新').click();
  await tick();
  assert.equal(button(library.dialog, '削除'), null);
  assert.ok(calls.every((call) => call.credential === 'secret'));
});

test('library cancels delayed confirmation when selected session changes', async () => {
  const document = makeDocument();
  let current = true,
    finish,
    removed = 0;
  const library = createReplayLibrary({
    document,
    confirm: () =>
      new Promise((resolve) => {
        finish = resolve;
      }),
    request: async (path) => {
      if (path.endsWith('/saved-replays')) return { snapshots: [snapshot] };
      removed++;
      return { deleted: true };
    }
  });
  library.open({ identity, credential: 'secret', current: () => current });
  await tick();
  button(library.dialog, '削除').click();
  current = false;
  library.refresh();
  finish(true);
  await tick();
  assert.equal(removed, 0);
  assert.equal(library.dialog.open, false);
});

test('saved replay export uses a bounded authenticated stream for exactly the selected snapshot', async () => {
  let called = 0;
  const blob = await fetchSavedReplay({
    identity,
    snapshotId: snapshot.id,
    credential: 'secret',
    current: () => true,
    fetcher: async (path, options) => {
      called++;
      assert.equal(path, '/api/history/export-saved-replay');
      assert.equal(options.headers['X-Copilot-Local-Token'], 'secret');
      assert.deepEqual(JSON.parse(options.body), { ...identity, snapshotId: snapshot.id });
      return new Response('{"entry":1}\n', { headers: { 'Content-Type': 'application/x-ndjson' } });
    }
  });
  assert.equal(called, 1);
  assert.equal(await blob.text(), '{"entry":1}\n');
  await assert.rejects(
    fetchSavedReplay({
      identity,
      snapshotId: snapshot.id,
      credential: 'secret',
      current: () => true,
      fetcher: async () => new Response('wrong', { headers: { 'Content-Type': 'text/html' } })
    }),
    /形式/
  );
});
