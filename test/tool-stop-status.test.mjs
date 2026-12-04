import test from 'node:test';
import assert from 'node:assert/strict';
import { applyTimeline, toolStatusLabel } from '../public/model.mjs';

test('a stopped turn leaves an unconfirmed tool outcome explicit without rewriting CLI status', () => {
  const items = applyTimeline([], {
    seq: 1,
    turn: 'stopped',
    type: 'update',
    data: { sessionUpdate: 'tool_call', toolCallId: 'command', status: 'pending' }
  });
  assert.equal(toolStatusLabel(items[0]), 'pending');
  applyTimeline(items, { seq: 2, turn: 'other', type: 'turn_end', data: { stopReason: 'cancelled' } });
  assert.equal(toolStatusLabel(items[0]), 'pending');
  applyTimeline(items, { seq: 3, turn: 'stopped', type: 'turn_end', data: { stopReason: 'cancelled' } });
  assert.equal(toolStatusLabel(items[0]), '結果未確認（CLI の最終通知なし）');
  assert.equal(items[0].status, 'pending');
  applyTimeline(items, {
    seq: 4,
    turn: 'stopped',
    type: 'update',
    data: { sessionUpdate: 'tool_call_update', toolCallId: 'command', status: 'failed' }
  });
  assert.equal(toolStatusLabel(items[0]), 'failed');
});
