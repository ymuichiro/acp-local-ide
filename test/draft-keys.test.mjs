import test from 'node:test';
import assert from 'node:assert/strict';
import { draftKey, otherAttachmentBytes } from '../dev-web/draft-keys.mjs';

test('draft identities distinguish profiles and unambiguous components', () => {
  const first = { agentProfileId: 'a:b', sessionId: 'c' };
  const second = { agentProfileId: 'a', sessionId: 'b:c' };
  for (const kind of ['file', 'goal']) {
    assert.notEqual(draftKey(kind, first, 1, 'x:y'), draftKey(kind, second, 1, 'x:y'));
  }
  assert.notEqual(draftKey('file', first, 1, 'x:y'), draftKey('file', first, 1, 'x', 'y'));
  assert.throws(() => draftKey('file', { sessionId: 'c' }));
  assert.throws(() => draftKey('file', { agentProfileId: 'a', sessionId: '' }));
  assert.throws(() => draftKey('prompt', first));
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
