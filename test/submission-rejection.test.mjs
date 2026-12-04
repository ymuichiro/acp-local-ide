import test from 'node:test';
import assert from 'node:assert/strict';
import { submissionRejectedBeforeSend } from '../public/submission.mjs';

test('only explicit pre-send rejections allow discarding the pending operation', () => {
  for (const kind of ['reference_changed', 'command_rejected', 'agent_images_not_advertised']) {
    assert.equal(submissionRejectedBeforeSend({ status: 409, details: { kind } }), true);
    assert.equal(submissionRejectedBeforeSend({ details: { kind } }), false);
    assert.equal(submissionRejectedBeforeSend({ status: 500, details: { kind } }), false);
  }
  for (const error of [
    new Error('connection lost'),
    { status: 409 },
    { status: 409, details: { kind: 'delivery_unknown' } },
    { status: 500 },
    { status: 409, details: { kind: 'operation_already_recorded' } }
  ]) {
    assert.equal(submissionRejectedBeforeSend(error), false);
  }
});
