import test from 'node:test';
import assert from 'node:assert/strict';
import { mentionAtCaret, removeSelectedMention } from '../public/mentions.mjs';

test('@ candidates preserve Japanese text, caret position and composition boundaries', () => {
  const text = '確認 @日本語 後続';
  const mention = mentionAtCaret(text, 7, 7);
  assert.deepEqual(mention, { start: 3, end: 7, query: '日本語' });
  assert.equal(removeSelectedMention(text, mention), '確認  後続');
  assert.equal(removeSelectedMention('確認 @変更 後続', mention), null);
  assert.equal(mentionAtCaret(text, 7, 7, true), null);
  assert.equal(mentionAtCaret(text, 3, 7), null);
  assert.equal(mentionAtCaret('name@example.com', 16, 16), null);
  assert.equal(mentionAtCaret(`@${'日'.repeat(100)}`, 101, 101), null);
});
