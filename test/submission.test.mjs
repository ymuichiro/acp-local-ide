import test from 'node:test';
import assert from 'node:assert/strict';
import { createSubmissionGuard, discardPendingSubmission } from '../dev-web/submission.mjs';

test('does not allow another submission or discarding while a request is in flight', async () => {
  const changes = [];
  const gate = createSubmissionGuard(() => changes.push(gate.isBusy()));
  let finish,
    calls = 0;
  const first = gate.run(() => {
    calls++;
    return new Promise((resolve) => {
      finish = resolve;
    });
  });
  assert.equal(gate.isBusy(), true);
  assert.equal(
    await gate.run(() => {
      calls++;
    }),
    false
  );
  assert.equal(calls, 1);
  finish();
  assert.equal(await first, true);
  assert.equal(gate.isBusy(), false);
  assert.deepEqual(changes, [true, false]);
});

test('releases the guard after an error so an uncertain request can be retried', async () => {
  const gate = createSubmissionGuard(() => {});
  await assert.rejects(
    gate.run(async () => {
      throw new Error('network failure');
    }),
    /network failure/
  );
  assert.equal(gate.isBusy(), false);
  assert.equal(await gate.run(async () => {}), true);
});

test('discard requires confirmation and no in-flight or replaced submission', async () => {
  const gate = createSubmissionGuard(() => {});
  let pending = { operationId: 'first' },
    finish,
    confirm;
  const options = {
    guard: gate,
    current: () => pending,
    confirm: () =>
      new Promise((resolve) => {
        confirm = resolve;
      }),
    discard: () => {
      pending = null;
    }
  };
  const confirmation = discardPendingSubmission(options);
  const request = gate.run(
    () =>
      new Promise((resolve) => {
        finish = resolve;
      })
  );
  assert.equal(await discardPendingSubmission(options), false);
  confirm(true);
  assert.equal(await confirmation, false);
  assert.equal(pending.operationId, 'first');
  finish();
  await request;
  const replaced = discardPendingSubmission(options);
  pending = { operationId: 'second' };
  confirm(true);
  assert.equal(await replaced, false);
  assert.equal(pending.operationId, 'second');
  const cancelled = discardPendingSubmission(options);
  confirm(false);
  assert.equal(await cancelled, false);
  const approved = discardPendingSubmission(options);
  confirm(true);
  assert.equal(await approved, true);
  assert.equal(pending, null);
});
