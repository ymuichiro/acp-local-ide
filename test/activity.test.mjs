import test from 'node:test';
import assert from 'node:assert/strict';
import { sessionStatus, sessionIdentity, findSessionForReference } from '../public/activity.mjs';
import { approvalTarget, recordTargetsActive } from '../public/history.mjs';

test('Live records distinguish profile-scoped rows and active incarnations', () => {
  const active = { rowId: 1, agentProfileId: 'profile', sessionId: 'same', epoch: 'current' };
  assert.equal(recordTargetsActive(active, active), true);
  for (const record of [
    { ...active, rowId: 2 },
    { ...active, agentProfileId: 'other' },
    { ...active, sessionId: 'other' },
    { ...active, epoch: 'old' }
  ]) {
    assert.equal(recordTargetsActive(record, active), false);
  }
  assert.throws(() => recordTargetsActive({ sessionId: 'same', epoch: 'current' }, active), /通知の対象/);
  const node = { sessionId: 'same', epoch: 'current' };
  assert.throws(() => recordTargetsActive(node, node), /通知の対象/);
  assert.equal(recordTargetsActive(active, null), false);
});

test('Session identity separates agent profiles and saved rows', () => {
  const first = { sessionId: 'same', agentProfileId: 'one', rowId: 1 };
  const second = { sessionId: 'same', agentProfileId: 'two', rowId: 2 };
  assert.notEqual(sessionIdentity(first), sessionIdentity(second));
  assert.throws(() => sessionIdentity({ sessionId: 'same' }));
  assert.notEqual(sessionIdentity(first), sessionIdentity({ ...first, rowId: 3 }));
  assert.equal(sessionIdentity(null), null);
  assert.throws(() => sessionIdentity({ sessionId: 'same', rowId: 1 }));
  assert.throws(() => sessionIdentity({ sessionId: 'same', agentProfileId: 'one' }));
  assert.equal(sessionStatus(second, { active: first, connected: true, phase: 'running' }), 'unknown');
  assert.equal(sessionStatus(first, { active: first, connected: true, phase: 'running' }), 'running');
});

test('References resolve only an unambiguous session with matching profile and row', () => {
  const node = { sessionId: 'same' };
  const first = { sessionId: 'same', agentProfileId: 'one', rowId: 1 };
  const second = { sessionId: 'same', agentProfileId: 'two', rowId: 2 };
  const rows = [node, first, second];
  assert.equal(findSessionForReference(rows, { sessionId: 'same' }), null);
  assert.equal(
    findSessionForReference([first, { ...first, rowId: 3 }], { sessionId: 'same', agentProfileId: 'one' }),
    null
  );
  assert.equal(findSessionForReference([first, second], { sessionId: 'same' }), null);
  assert.equal(findSessionForReference(rows, { sessionId: 'same', agentProfileId: 'two', rowId: 2 }), second);
  assert.equal(findSessionForReference(rows, { sessionId: 'same', agentProfileId: 'one', rowId: 2 }), null);
  assert.equal(findSessionForReference(rows, { sessionId: 'same', rowId: 1 }), null);
  assert.equal(findSessionForReference([node, { ...node }], node), null);
  assert.equal(findSessionForReference(rows, null), null);
  assert.equal(
    sessionStatus(first, {
      active: first,
      connected: true,
      phase: 'running',
      permissions: [{ sessionId: 'same', agentProfileId: 'two' }]
    }),
    'running'
  );
});

test('Profile-scoped approval status requires the exact row and active incarnation', () => {
  const active = { sessionId: 'same', agentProfileId: 'one', rowId: 1, epoch: 'current' };
  const snapshot = { active, connected: true, phase: 'running', permissions: [{ ...active }] };
  assert.equal(sessionStatus(active, snapshot), 'approval');
  for (const permission of [
    { ...active, rowId: 2 },
    { ...active, agentProfileId: 'two' },
    { ...active, epoch: 'old' },
    { ...active, epoch: undefined },
    { ...active, rowId: undefined }
  ]) {
    assert.equal(sessionStatus(active, { ...snapshot, permissions: [permission] }), 'running');
  }
});

test('question waiting status requires the current profile, row and epoch', () => {
  const active = { sessionId: 'same', agentProfileId: 'one', rowId: 1, epoch: 'current' };
  const snapshot = { active, connected: true, phase: 'running', permissions: [], elicitations: [{ ...active }] };
  assert.equal(sessionStatus(active, snapshot), 'question');
  for (const request of [
    { ...active, rowId: 2 },
    { ...active, agentProfileId: 'two' },
    { ...active, epoch: 'old' },
    { ...active, epoch: undefined },
    { ...active, rowId: undefined }
  ]) {
    assert.equal(sessionStatus(active, { ...snapshot, elicitations: [request] }), 'running');
  }
  assert.equal(sessionStatus(active, { ...snapshot, connected: false }), 'unknown');
});

test('Profile-scoped active outcome is shown only for the matching saved row', () => {
  const row = { sessionId: 'same', agentProfileId: 'one', rowId: 1 };
  const snapshot = {
    active: { ...row, epoch: 'current', lastOutcome: 'completed' },
    connected: true,
    phase: 'idle',
    permissions: []
  };
  for (const [outcome, status] of [
    ['completed', 'complete'],
    ['stopped', 'cancelled'],
    ['limit_reached', 'attention'],
    ['refused', 'attention'],
    ['unknown', 'unknown'],
    ['unexpected', 'unknown'],
    ['__proto__', 'unknown'],
    [['completed'], 'unknown']
  ]) {
    snapshot.active.lastOutcome = outcome;
    assert.equal(sessionStatus(row, snapshot), status);
  }
  snapshot.active.lastOutcome = 'completed';
  assert.equal(sessionStatus({ ...row, rowId: 2 }, snapshot), 'unknown');
  assert.equal(sessionStatus(row, { ...snapshot, phase: 'running' }), 'running');
  assert.equal(sessionStatus(row, { ...snapshot, connected: false, phase: 'offline' }), 'complete');
});

test('Inactive saved outcomes are conservative and never override the active runtime', () => {
  const row = { sessionId: 'same', agentProfileId: 'one', rowId: 1, persistedOutcome: 'completed' };
  const other = { sessionId: 'other', agentProfileId: 'one', rowId: 2, epoch: 'active', lastOutcome: 'unknown' };
  const snapshot = { active: other, connected: true, phase: 'idle', permissions: [] };
  assert.equal(sessionStatus(row, snapshot), 'complete');
  assert.equal(sessionStatus({ ...row, persistedOutcome: 'stopped' }, snapshot), 'cancelled');
  assert.equal(sessionStatus({ ...row, persistedOutcome: 'refused' }, snapshot), 'attention');
  assert.equal(sessionStatus({ ...row, persistedOutcome: ['completed'] }, snapshot), 'unknown');
  assert.equal(sessionStatus(row, { ...snapshot, active: { ...row, epoch: 'active', lastOutcome: null } }), 'unknown');
  assert.equal(
    sessionStatus(row, { ...snapshot, active: { ...row, epoch: 'active', lastOutcome: 'unknown' } }),
    'unknown'
  );
});

test('Approval cards require the request and active incarnation to match', () => {
  const node = { sessionId: 'same', epoch: 'current' };
  assert.equal(approvalTarget(node, node), null);
  assert.equal(approvalTarget({ sessionId: 'same' }, node), null);
  assert.equal(approvalTarget({ ...node, epoch: 'old' }, node), null);
  assert.equal(approvalTarget({ ...node, sessionId: 'other' }, node), null);
  const scoped = { ...node, rowId: 1, agentProfileId: 'one' };
  assert.deepEqual(approvalTarget(scoped, scoped), node);
  for (const permission of [
    node,
    { ...scoped, rowId: 2 },
    { ...scoped, agentProfileId: 'other' },
    { ...scoped, epoch: 'old' },
    { ...scoped, rowId: undefined }
  ]) {
    assert.equal(approvalTarget(permission, scoped), null);
  }
  assert.equal(approvalTarget(scoped, node), null);
});
