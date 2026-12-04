import assert from 'node:assert/strict';
import test from 'node:test';
import { applyTimeline } from '../public/model.mjs';
import { createMessageContent, describeMessageMedia, resourceHref } from '../public/message-content.mjs';
import { historyMediaUrl } from '../public/history.mjs';

const update = (seq, data) => ({ type: 'update', seq, turn: 'turn', data });
const assistant = (seq, content) => update(seq, { sessionUpdate: 'agent_message_chunk', content });

test('an unavailable follow-up adds an actionable notice and keeps the agent reply', () => {
  const items = [];
  applyTimeline(items, assistant(1, { type: 'text', text: '作業対象を教えてください。' }));
  applyTimeline(items, { type: 'turn_end', seq: 2, turn: 'turn', data: { stopReason: 'end_turn' } });
  applyTimeline(items, { type: 'follow_up_unavailable', seq: 3, turn: 'turn', data: {} });
  assert.equal(items[0].text, '作業対象を教えてください。');
  assert.equal(items[0].closed, true);
  assert.equal(items[1].kind, 'notice');
  assert.match(items[1].text, /通常のメッセージで答えてください/);
});

test('assistant keeps media between the surrounding streamed text', () => {
  const items = [];
  const image = { type: 'image', mimeType: 'image/png', assetId: 'a'.repeat(64) + '.png' };
  applyTimeline(items, assistant(1, { type: 'text', text: '冒頭' }));
  applyTimeline(items, assistant(2, image));
  applyTimeline(items, assistant(3, { type: 'text', text: '末尾の' }));
  applyTimeline(items, assistant(4, { type: 'text', text: '**続き**' }));
  assert.deepEqual(items[0].blocks, [{ type: 'text', text: '冒頭' }, image, { type: 'text', text: '末尾の**続き**' }]);
});

test('absent and malformed tool fields preserve earlier results', () => {
  const items = [];
  const content = [{ type: 'content', content: { type: 'text', text: 'result' } }];
  const locations = [{ path: 'docs/readme.md', line: 3 }];
  applyTimeline(
    items,
    update(1, {
      sessionUpdate: 'tool_call',
      toolCallId: 'x',
      title: 'Read',
      status: 'pending',
      content,
      locations,
      rawOutput: ''
    })
  );
  applyTimeline(
    items,
    update(2, {
      sessionUpdate: 'tool_call_update',
      toolCallId: 'x',
      title: null,
      status: 'completed',
      content: { malformed: true },
      locations: null,
      rawOutput: null
    })
  );
  assert.equal(items[0].title, 'Read');
  assert.equal(items[0].status, 'completed');
  assert.deepEqual(items[0].content, content);
  assert.deepEqual(items[0].locations, locations);
  assert.equal(items[0].rawOutput, '');
  applyTimeline(items, update(3, { sessionUpdate: 'tool_call_update', status: 'failed' }));
  assert.equal(items[0].status, 'completed');
  assert.equal(items[1].kind, 'notice');
});

test('media type must match its session asset and executable resource links stay inert', () => {
  const active = { rowId: 1, agentProfileId: 'agent', sessionId: 'saved' };
  const audio = describeMessageMedia({ type: 'audio', mimeType: 'audio/wav', assetId: 'a'.repeat(64) + '.wav' });
  assert.equal(audio.inline, 'audio');
  assert.match(historyMediaUrl(active, audio), /rowId=1.*id=a{64}\.wav/);
  assert.throws(() => historyMediaUrl(active, { ...audio, mimeType: 'text/html' }), /確認できません/);
  const unsafe = describeMessageMedia({ type: 'image', mimeType: 'image/svg+xml', data: 'AQID' });
  assert.equal(unsafe.inline, null);
  assert.equal(unsafe.mimeType, 'application/octet-stream');
  for (const value of ['javascript:alert(1)', 'file:///private/synthetic', 'https://user:pass@example.com/']) {
    assert.equal(resourceHref(value), null);
  }
  assert.equal(resourceHref('https://example.com/docs'), 'https://example.com/docs');
});

class AttachmentNode {
  constructor(tag) {
    this.tag = tag;
    this.children = [];
    this.listeners = new Map();
  }
  get isConnected() {
    return this.tag === 'root' || Boolean(this.parent?.isConnected);
  }
  setAttribute() {}
  addEventListener(type, listener) {
    this.listeners.set(type, listener);
  }
  click() {
    return this.listeners.get('click')();
  }
  remove() {
    if (this.parent) this.parent.children = this.parent.children.filter((child) => child !== this);
    this.parent = null;
  }
  append(...children) {
    for (const child of children) {
      child.remove();
      child.parent = this;
      this.children.push(child);
    }
  }
  replaceChildren() {
    for (const child of [...this.children]) child.remove();
  }
  replaceWith(node) {
    const parent = this.parent;
    parent.children[parent.children.indexOf(this)] = node;
    node.parent = parent;
    this.parent = null;
  }
  querySelectorAll(selector) {
    return this.children.flatMap((child) => [
      ...(selector === child.tag || selector === `.${child.className}` ? [child] : []),
      ...child.querySelectorAll(selector)
    ]);
  }
}

test('a pending attachment is discarded when the credential, conversation or attachment changes', async () => {
  for (const change of ['credential', 'conversation', 'attachment']) {
    const root = new AttachmentNode('root');
    let credential = 'original',
      conversation = 'current',
      data = 'AA==';
    const content = createMessageContent({
      document: { createElement: (tag) => new AttachmentNode(tag) },
      context: () => {
        const startedWithCredential = credential,
          startedInConversation = conversation;
        return {
          credential,
          valid: () => credential === startedWithCredential && conversation === startedInConversation
        };
      }
    });
    const render = () => {
      const append = content.beforeRender(root);
      root.replaceChildren();
      append(root, 'same-message-id', [{ type: 'image', mimeType: 'image/png', data }], () =>
        assert.fail('unexpected text')
      );
      content.prune();
    };
    render();
    const [original] = root.querySelectorAll('button');
    const pending = original.click();
    if (change === 'credential') credential = 'replacement';
    if (change === 'conversation') conversation = 'different';
    if (change === 'attachment') data = 'AQ==';
    render();
    await pending;
    const [retry] = root.querySelectorAll('button');
    assert.ok(retry && retry !== original && !retry.disabled, change);
    assert.equal(root.querySelectorAll('img').length, 0, change);
    await retry.click();
    const [preview] = root.querySelectorAll('img');
    const url = preview.src;
    conversation = 'closed';
    content.prune();
    assert.equal(root.querySelectorAll('img').length, 0);
    assert.equal(root.querySelectorAll('button')[0], retry);
    await assert.rejects(fetch(url));
  }
});
