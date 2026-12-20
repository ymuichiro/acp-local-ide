import test from 'node:test';
import assert from 'node:assert/strict';
import { goalDraftKey, otherAttachmentBytes } from '../dev-web/draft-keys.mjs';

test('draft identities distinguish profiles and unambiguous components', () => {
  const first = { agentProfileId: 'a:b', sessionId: 'c' };
  const second = { agentProfileId: 'a', sessionId: 'b:c' };
  assert.notEqual(goalDraftKey(first, 1), goalDraftKey(second, 1));
  assert.notEqual(goalDraftKey(first, 1), goalDraftKey(first, 2));
  assert.equal(goalDraftKey(first, 1), 'acp-preview-v2:["goal","a:b","c",1]');
  assert.throws(() => goalDraftKey({ sessionId: 'c' }, 1));
  assert.throws(() => goalDraftKey({ agentProfileId: 'a', sessionId: '' }, 1));
  assert.throws(() => goalDraftKey(first, null));
});

test('attachment limits count other drafts without counting the current draft twice', () => {
  const current = JSON.stringify(['a', 'same']);
  const other = JSON.stringify(['b', 'same']);
  const drafts = new Map([
    [current, [{ size: 5 }]],
    [other, [{ size: 3 }, { size: 4 }]]
  ]);
  assert.equal(otherAttachmentBytes(drafts, current), 7);
  assert.equal(otherAttachmentBytes(drafts, other), 5);
  assert.equal(otherAttachmentBytes(drafts, null), 12);
});
