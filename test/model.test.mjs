import test from 'node:test';
import assert from 'node:assert/strict';
import { applyTimeline, fileReferenceLabels, itemText, transcriptMarkdown } from '../public/model.mjs';

test('file reference history identifies links without interpreting unsafe names', () => {
  const references = [{ path: 'readme.txt' }, { path: 'evil\n\u202etxt' }, null];
  assert.deepEqual(fileReferenceLabels(references), [
    'readme.txt',
    'evil\\u000a\\u202etxt',
    '読み取れないファイル参照'
  ]);
  assert.match(itemText({ kind: 'user', text: 'inspect', references }), /\[file link: readme\.txt\]/);
  assert.deepEqual(fileReferenceLabels({ path: 'invalid' }), ['読み取れないファイル参照']);
  assert.match(fileReferenceLabels([{ path: 'x'.repeat(4100) }])[0], /省略/);
  assert.match(fileReferenceLabels(Array.from({ length: 65 }, () => ({ path: 'x' }))).at(-1), /省略/);
});

test('Timeline merges tool updates, suppresses user echoes, and retains replay snapshots', () => {
  let items = [];
  const event = (seq, type, data, extra = {}) => ({
    seq,
    type,
    data,
    bootId: 'boot1',
    turn: 't1',
    at: 'now',
    ...extra
  });
  items = applyTimeline(items, event(1, 'user', { id: 'u1', text: 'hi' }));
  items = applyTimeline(
    items,
    event(2, 'update', { sessionUpdate: 'user_message_chunk', content: { type: 'text', text: 'hi' } })
  );
  items = applyTimeline(
    items,
    event(3, 'update', {
      sessionUpdate: 'tool_call',
      toolCallId: 'tool',
      kind: 'read',
      status: 'pending',
      rawInput: { cmd: 'read' }
    })
  );
  items = applyTimeline(
    items,
    event(4, 'update', { sessionUpdate: 'tool_call_update', toolCallId: 'tool', status: 'completed', rawOutput: 'ok' })
  );
  assert.equal(items.length, 2);
  assert.equal(items[1].rawInput.cmd, 'read');
  assert.equal(items[1].rawOutput, 'ok');
  assert.equal(items[1].kind, 'tool');
  assert.equal(items[1].toolKind, 'read');
  items = applyTimeline(
    items,
    event(5, 'history_snapshot', { items: [{ id: 'restored', kind: 'assistant', text: 'previous answer' }] })
  );
  assert.equal(items.length, 1);
  assert.match(transcriptMarkdown(items), /previous answer/);
});

test('ACP tool updates keep omitted and null metadata while accepting false values', () => {
  const event = (seq, data) => ({ seq, type: 'update', data, bootId: 'boot', turn: 'turn' });
  const items = applyTimeline(
    [],
    event(1, {
      sessionUpdate: 'tool_call',
      toolCallId: 'one',
      name: 'read_file',
      rawInput: { path: 'a.txt' },
      rawOutput: 0
    })
  );
  applyTimeline(
    items,
    event(2, {
      sessionUpdate: 'tool_call_update',
      toolCallId: 'one',
      name: null,
      rawInput: null,
      rawOutput: false,
      status: 'in_progress'
    })
  );
  assert.equal(items[0].name, 'read_file');
  assert.deepEqual(items[0].rawInput, { path: 'a.txt' });
  assert.equal(items[0].rawOutput, false);
  applyTimeline(items, event(3, { sessionUpdate: 'tool_call_update', toolCallId: 'one', rawOutput: null }));
  assert.equal(items[0].rawOutput, false);
});

test('ACP tool fields cannot replace timeline identity or its prototype', () => {
  const first = {
    seq: 1,
    type: 'update',
    bootId: 'boot',
    turn: 'turn',
    at: 'first',
    data: { sessionUpdate: 'tool_call', toolCallId: 'one', kind: 'read' }
  };
  const items = applyTimeline([], first);
  const update = JSON.parse(
    '{"sessionUpdate":"tool_call_update","toolCallId":"one",' +
      '"id":"other-item","at":"changed","turn":"other","closed":true,' +
      '"toolKind":"forged","messageKey":"assistant:other","__proto__":{"polluted":true},' +
      '"constructor":"forged","prototype":"forged","status":"completed","extension":"retained"}'
  );
  applyTimeline(items, { ...first, seq: 2, data: update });
  assert.equal(items.length, 1);
  assert.equal(items[0].id, 'tool-boot-1');
  assert.equal(items[0].at, 'first');
  assert.equal(items[0].turn, 'turn');
  assert.equal(items[0].closed, undefined);
  assert.equal(items[0].kind, 'tool');
  assert.equal(items[0].toolKind, 'read');
  assert.equal(items[0].status, 'completed');
  assert.equal(items[0].extension, 'retained');
  assert.equal(Object.getPrototypeOf(items[0]), Object.prototype);
  assert.equal(Object.hasOwn(items[0], 'constructor'), false);
  assert.equal(Object.hasOwn(items[0], 'prototype'), false);
  assert.equal(update.id, 'other-item');
  assert.equal(Object.hasOwn(update, '__proto__'), true);
});

test('form interaction history describes actions without revealing or inventing an answer', () => {
  const items = [];
  applyTimeline(items, { seq: 1, bootId: 'boot', type: 'elicitation_requested', data: { id: 'q' }, turn: 't' });
  applyTimeline(items, {
    seq: 2,
    bootId: 'boot',
    type: 'elicitation_result',
    data: { id: 'q', action: 'accept' },
    turn: 't'
  });
  applyTimeline(items, { seq: 3, bootId: 'boot', type: 'elicitation_delivery_unknown', data: { id: 'q' }, turn: 't' });
  assert.equal(items.length, 3);
  assert.match(items[0].text, /本文は保存していません/);
  assert.match(items[1].text, /選択しました/);
  assert.match(items[2].text, /届いたか確認できません/);
});

test('form history distinguishes a question timeout and browser disconnect from other cancellations', () => {
  const generic = '質問のキャンセルを記録しました。';
  const cases = [
    [{ action: 'cancel', reason: 'Question timeout' }, '回答期限を過ぎたため、質問を取り消しました。'],
    [{ action: 'cancel', reason: 'Browser disconnected' }, 'ブラウザーとの接続が切れたため、質問を取り消しました。'],
    [{ action: 'cancel' }, generic],
    [{ action: 'cancel', reason: 'Turn stopped' }, generic],
    [{ action: 'cancel', reason: 'Agent disconnected' }, generic],
    [{ action: 'cancel', reason: 'External reason <private fixture>' }, generic],
    [{ action: 'cancel', reason: ['Question timeout'] }, generic],
    [{ action: 'unknown', reason: 'Question timeout' }, generic],
    [
      { action: 'accept', reason: 'Question timeout' },
      '質問への回答を選択しました。送信結果は会話の状態を確認してください。'
    ],
    [{ action: 'decline', reason: 'Browser disconnected' }, '質問への回答拒否を選択しました。']
  ];
  for (const [data, expected] of cases) {
    const [notice] = applyTimeline([], { seq: 1, type: 'elicitation_result', data, turn: 't' });
    assert.equal(notice.text, expected, JSON.stringify(data));
  }
});

test('an ACP refusal explains which input will be absent from the next prompt', () => {
  const items = applyTimeline([], { seq: 1, type: 'turn_end', data: { stopReason: 'refusal' }, turn: 't' });
  assert.equal(items[0].kind, 'notice');
  assert.match(items[0].text, /拒否された入力.*次の指示の文脈に含まれません/);
});
test('Message DOM ids stay distinct after server restart', () => {
  let items = [];
  for (const bootId of ['a', 'b']) {
    items = applyTimeline(items, {
      bootId,
      seq: 1,
      turn: bootId,
      type: 'update',
      data: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: bootId } }
    });
  }
  assert.notEqual(items[0].id, items[1].id);
});
