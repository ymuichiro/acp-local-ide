import test from 'node:test';
import assert from 'node:assert/strict';
import { applyTimeline, itemText, planEntryPresentation } from '../public/model.mjs';

test('a priority-only plan replacement changes the displayed history text', () => {
  let timeline = [];
  const update = (priority) => ({
    type: 'update',
    turn: 't',
    seq: 1,
    data: { sessionUpdate: 'plan', entries: [{ content: '確認', priority, status: 'in_progress' }] }
  });
  timeline = applyTimeline(timeline, update('high'));
  assert.match(itemText(timeline[0]), /進行中 \/ 優先度: 高/);
  const previousText = itemText(timeline[0]);
  timeline = applyTimeline(timeline, update('low'));
  assert.equal(timeline.length, 1);
  assert.match(itemText(timeline[0]), /進行中 \/ 優先度: 低/);
  assert.notEqual(itemText(timeline[0]), previousText);
});

test('malformed or unknown plan fields are displayed as unknown rather than inferred', () => {
  assert.deepEqual(planEntryPresentation({ content: 'example', status: '__proto__', priority: '__proto__' }), {
    marker: '?',
    status: '不明',
    priority: '不明',
    content: 'example'
  });
  assert.deepEqual(planEntryPresentation(null), {
    marker: '?',
    status: '不明',
    priority: '不明',
    content: '表示できない項目'
  });
  assert.equal(itemText({ kind: 'plan', entries: 'invalid' }), 'プランを読み取れませんでした。');
});
