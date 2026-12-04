import test from 'node:test';
import assert from 'node:assert/strict';
import { requestedStartupModel } from '../public/model.mjs';

test('an optional startup model is bounded and cannot be a CLI flag or implicit Fusion request', () => {
  assert.equal(requestedStartupModel(''), null);
  assert.equal(requestedStartupModel('  gpt-6-luna  '), 'gpt-6-luna');
  assert.equal(requestedStartupModel('vendor/model:version'), 'vendor/model:version');
  assert.equal(requestedStartupModel('a'.repeat(256)), 'a'.repeat(256));
  for (const value of [null, '-yolo', 'fusion', 'name\nother', 'a'.repeat(257), 'あ'.repeat(86)])
    assert.throws(() => requestedStartupModel(value), /モデル ID/);
});
