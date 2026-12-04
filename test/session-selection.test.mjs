import test from 'node:test';
import assert from 'node:assert/strict';
import {
  selectSavedSession,
  selectSavedHistory,
  selectNotificationSession,
  savedSessionToUi,
  savedSessionsToUi,
  savedOutcomesMatchRuntime,
  forgetSavedOutcome,
  savedSessionForActive,
  historySearchPageToUi,
  workspacesToUi,
  chooseWorkspaceFolder,
  isRustRuntimePhase,
  localDeletionMediaSummary,
  runLocalDeletion,
  LocalDeletionOutcomeUnknown,
  formatMediaAudit
} from '../public/session-selection.mjs';

test('the Rust UI accepts the session closing state and rejects unknown states', () => {
  assert.equal(isRustRuntimePhase('closing'), true);
  assert.equal(isRustRuntimePhase('idle'), true);
  assert.equal(isRustRuntimePhase('unexpected'), false);
  assert.equal(isRustRuntimePhase(null), false);
});

test('media inspection reports incomplete and missing legacy references without treating names as deletion candidates', () => {
  const result = {
    referencedChecked: 2,
    valid: 1,
    missing: 1,
    invalidOrUnavailable: 0,
    metadataMismatch: 0,
    unconfirmedNames: 3,
    unknownNames: 1,
    referencedTruncated: false,
    namesTruncated: false,
    byteBudgetExceeded: false,
    legacyPresent: true,
    legacyRecordsScanned: 3,
    legacyRecordsInvalid: 1,
    legacyReferencesChecked: 2,
    legacyValid: 1,
    legacyMissing: 1,
    legacyInvalidOrUnavailable: 0,
    legacyMetadataMismatch: 0,
    legacyScanTruncated: true
  };
  const summary = formatMediaAudit(result);
  assert.match(summary, /旧記録 3 件中 1 件.*旧画像参照 2 件.*欠落 1/);
  assert.match(summary, /上限に達したため検査は一部のみ.*削除対象の判定ではありません/);
  for (const invalid of [
    null,
    { ...result, valid: 2 },
    { ...result, legacyMissing: 0 },
    { ...result, legacyRecordsInvalid: 4 },
    { ...result, unknownNames: -1 },
    { ...result, legacyScanTruncated: 'true' },
    { ...result, legacyPresent: false },
    { ...result, unconfirmedNames: 4001 }
  ]) {
    assert.throws(() => formatMediaAudit(invalid), /応答を確認できません/);
  }
});

test('local deletion describes retained legacy images and rejects ambiguous scopes', () => {
  const target = { rowId: 1, agentProfileId: 'p', agentSessionId: 's' };
  const preview = {
    ...target,
    eventCount: 2,
    legacyRecordCount: 1,
    draftCount: 3,
    notificationCount: 1,
    mediaCount: 4,
    unsharedMediaCount: 0,
    replaySnapshotCount: 2,
    replaySnapshotBytes: 500,
    legacyMediaRetained: true,
    fingerprint: 'a'.repeat(64)
  };
  assert.match(localDeletionMediaSummary(preview, target), /再生 2 件（500 バイト）も削除/);
  assert.match(localDeletionMediaSummary(preview, target), /移行済み記録.*画像ファイルは保持/);
  assert.match(
    localDeletionMediaSummary(
      { ...preview, legacyRecordCount: 0, legacyMediaRetained: false, unsharedMediaCount: 2 },
      target
    ),
    /共有されていない 2 件.*削除を試み/
  );
  for (const bad of [
    { ...preview, rowId: 2 },
    { ...preview, agentProfileId: 'other' },
    { ...preview, agentSessionId: 'other' },
    { ...preview, unsharedMediaCount: 1 },
    { ...preview, legacyMediaRetained: false },
    { ...preview, fingerprint: 'invalid' },
    { ...preview, draftCount: -1 },
    { ...preview, replaySnapshotCount: undefined },
    { ...preview, replaySnapshotBytes: -1 }
  ]) {
    assert.throws(() => localDeletionMediaSummary(bad, target), /削除対象/);
  }
});

test('local deletion never acts on changed intent or retries an uncertain removal', async () => {
  const target = { rowId: 1, agentProfileId: 'p', agentSessionId: 's' };
  const scope = {
    ...target,
    eventCount: 2,
    legacyRecordCount: 0,
    draftCount: 3,
    notificationCount: 1,
    mediaCount: 1,
    unsharedMediaCount: 1,
    replaySnapshotCount: 0,
    replaySnapshotBytes: 0,
    legacyMediaRetained: false,
    fingerprint: 'a'.repeat(64)
  };
  let valid = true,
    removed = 0,
    confirmed = 0;
  const base = {
    target,
    current: () => valid,
    preview: async () => scope,
    confirm: async () => {
      confirmed++;
      return true;
    },
    remove: async () => {
      removed++;
      return { deleted: true, agentDeleted: false, pendingMediaCleanup: 0 };
    }
  };
  const cancelled = await runLocalDeletion({ ...base, confirm: async () => false });
  assert.equal(cancelled.cancelled, true);
  assert.equal(removed, 0);
  await assert.rejects(runLocalDeletion({ ...base, preview: async () => ({ ...scope, rowId: 2 }) }), /削除対象/);
  assert.equal(confirmed, 0);
  assert.equal(removed, 0);
  let release;
  const delayed = runLocalDeletion({
    ...base,
    preview: () =>
      new Promise((resolve) => {
        release = resolve;
      })
  });
  valid = false;
  release(scope);
  await assert.rejects(delayed, /変わった/);
  assert.equal(confirmed, 0);
  assert.equal(removed, 0);
  valid = true;
  await assert.rejects(
    runLocalDeletion({
      ...base,
      confirm: async () => {
        valid = false;
        return true;
      }
    }),
    /変わった/
  );
  assert.equal(removed, 0);
  valid = true;
  await assert.rejects(
    runLocalDeletion({
      ...base,
      remove: async () => {
        removed++;
        throw new Error('lost response');
      }
    }),
    LocalDeletionOutcomeUnknown
  );
  assert.equal(removed, 1);
  await assert.rejects(
    runLocalDeletion({ ...base, remove: async () => ({ deleted: true, agentDeleted: true, pendingMediaCleanup: 0 }) }),
    LocalDeletionOutcomeUnknown
  );
  const success = await runLocalDeletion(base);
  assert.equal(success.cancelled, false);
  assert.equal(success.preview.draftCount, 3);
  assert.equal(success.result.deleted, true);
  assert.equal(removed, 2);
});

test('native folder selection keeps later input, dialog changes and credentials intact', async () => {
  for (const change of [
    (context) => {
      context.path = '/later';
    },
    (context) => {
      context.intent++;
    },
    (context) => {
      context.open = false;
    },
    (context) => {
      context.online = false;
    },
    (context) => {
      context.credential = 'replacement';
    }
  ]) {
    const context = { online: true, open: true, credential: 'session', intent: 1, path: '/before' };
    let finish;
    const response = new Promise((resolve) => {
      finish = resolve;
    });
    const applied = [];
    const pending = chooseWorkspaceFolder({
      getContext: () => ({ ...context }),
      request: () => response,
      apply: (path) => applied.push(path)
    });
    change(context);
    finish({ path: '/chosen' });
    assert.equal(await pending, false);
    assert.deepEqual(applied, []);
  }
  const context = { online: true, open: true, credential: 'session', intent: 1, path: '/before' };
  const applied = [];
  const choose = (result) =>
    chooseWorkspaceFolder({
      getContext: () => ({ ...context }),
      request: async () => result,
      apply: (path) => applied.push(path)
    });
  assert.equal(await choose({ path: null }), false);
  await assert.rejects(choose({}), /結果/);
  assert.equal(await choose({ path: '/chosen' }), true);
  assert.deepEqual(applied, ['/chosen']);
  let reject;
  const pending = chooseWorkspaceFolder({
    getContext: () => ({ ...context }),
    request: () =>
      new Promise((_, fail) => {
        reject = fail;
      }),
    apply: (path) => applied.push(path)
  });
  context.intent++;
  reject(new Error('old failure'));
  assert.equal(await pending, false);
});

test('workspace conversion preserves canonical targets and rejects ambiguous lists', () => {
  const row = { id: 1, path: '/canonical/project', displayPath: '/display/project' };
  const other = { id: 2, path: '/canonical/other', displayPath: '/display/project' };
  const converted = workspacesToUi([row]);
  row.path = '/changed';
  assert.equal(converted[0].path, '/canonical/project');
  for (const invalid of [
    null,
    [row, { ...other, id: row.id }],
    [row, { ...other, path: row.path }],
    [{ ...row, id: 0 }],
    [{ ...row, id: Number.MAX_SAFE_INTEGER + 1 }],
    [{ ...row, path: '' }],
    [{ ...row, displayPath: null }]
  ])
    assert.throws(() => workspacesToUi(invalid), /作業場所/);
});

test('saved selection retains the displayed identity while confirmation is pending', async () => {
  const row = {
    id: 7,
    agentProfileId: 'profile-a',
    agentSessionId: 'same-id',
    workspace: '/first',
    metadata: { alias: 'First' }
  };
  const selected = selectSavedSession(row);
  let finish;
  const confirmation = new Promise((resolve) => {
    finish = resolve;
  });
  const requested = confirmation.then(() => selected);
  row.agentProfileId = 'profile-b';
  row.agentSessionId = 'other';
  row.workspace = '/second';
  row.metadata.alias = 'Second';
  finish();
  assert.deepEqual(await requested, {
    session: { rowId: 7, agentProfileId: 'profile-a', agentSessionId: 'same-id', workspace: '/first' },
    name: 'First',
    workspace: '/first'
  });
});

test('notification requires a matching saved row and nonempty identity', () => {
  const row = { id: 7, agentProfileId: 'profile-a', agentSessionId: 'same-id', workspace: '/first' };
  assert.deepEqual(
    selectNotificationSession({ sessionId: 7, agentSessionId: 'same-id', agentProfileId: 'profile-a' }, [row]).session,
    { rowId: 7, agentProfileId: 'profile-a', agentSessionId: 'same-id', workspace: '/first' }
  );
  assert.equal(
    selectNotificationSession({ sessionId: 7, agentSessionId: 'old-id', agentProfileId: 'profile-a' }, [row]),
    null
  );
  assert.equal(
    selectNotificationSession({ sessionId: 8, agentSessionId: 'same-id', agentProfileId: 'profile-a' }, [row]),
    null
  );
  assert.equal(
    selectNotificationSession({ sessionId: 7, agentSessionId: 'same-id', agentProfileId: 'profile-b' }, [row]),
    null
  );
  assert.equal(selectNotificationSession({ sessionId: 7 }, [row]), null);
  assert.equal(
    selectNotificationSession({ sessionId: 7, agentSessionId: 'same-id', agentProfileId: 'profile-a' }, [row, row]),
    null
  );
  assert.equal(
    selectNotificationSession({ sessionId: 7, agentSessionId: 'same-id', agentProfileId: 'profile-a' }, [
      row,
      { ...row, agentProfileId: 'profile-b' }
    ]),
    null
  );
  for (const invalid of [
    { ...row, id: 0 },
    { ...row, agentProfileId: ' ' },
    { ...row, agentSessionId: '' }
  ]) {
    assert.equal(selectSavedSession(invalid), null);
  }
});

test('saved row conversion preserves identity and does not allow metadata to overwrite it', () => {
  const row = {
    id: 7,
    agentProfileId: 'profile-a',
    agentSessionId: 'same-id',
    workspace: '/first',
    metadata: { rowId: 8, agentProfileId: 'profile-b', sessionId: 'wrong', alias: 'Name', branches: ['main'] }
  };
  const ui = savedSessionToUi(row);
  assert.equal(ui.rowId, 7);
  assert.equal(ui.agentProfileId, 'profile-a');
  assert.equal(ui.sessionId, 'same-id');
  assert.equal(ui.cwd, '/first');
  assert.equal(ui.alias, 'Name');
  row.metadata.branches.push('changed');
  assert.deepEqual(ui.branches, ['main']);
  assert.equal(savedSessionToUi({ ...row, id: Number.MAX_SAFE_INTEGER + 1 }), null);
  assert.equal(selectSavedSession({ ...row, workspace: null }), null);
  assert.deepEqual(selectSavedHistory({ ...row, workspace: null }), {
    target: { rowId: 7, agentProfileId: 'profile-a', sessionId: 'same-id' },
    name: 'Name'
  });
  assert.equal(selectSavedHistory({ ...row, agentProfileId: '' }), null);
});

test('saved outcomes require a matching runtime watermark and are forgotten by full identity', () => {
  const raw = { id: 7, agentProfileId: 'profile-a', agentSessionId: 'same', persistedOutcome: 'completed' };
  const row = savedSessionToUi(raw);
  assert.equal(row.persistedOutcome, 'completed');
  for (const value of [undefined, null, ['completed'], '__proto__', 'future']) {
    assert.equal(savedSessionToUi({ ...raw, persistedOutcome: value }).persistedOutcome, 'unknown');
  }
  const active = { rowId: 7, agentProfileId: 'profile-a', sessionId: 'same', epoch: 'epoch', lastOutcome: 'completed' };
  const runtime = { active, bootId: 'boot', seq: 8, phase: 'idle', connected: true };
  assert.equal(savedOutcomesMatchRuntime(runtime, runtime, 8), true);
  for (const different of [
    { bootId: 'other' },
    { seq: 7 },
    { phase: 'running' },
    { connected: false },
    { active: null },
    { active: { ...active, rowId: 8 } },
    { active: { ...active, agentProfileId: 'other' } },
    { active: { ...active, epoch: 'old' } },
    { active: { ...active, lastOutcome: 'unknown' } }
  ])
    assert.equal(savedOutcomesMatchRuntime({ ...runtime, ...different }, runtime, 8), false);
  assert.equal(savedOutcomesMatchRuntime(runtime, runtime, 9), false);
  assert.equal(savedOutcomesMatchRuntime({ ...runtime, active: null }, { ...runtime, active: null }, 8), true);
  const other = { ...row, rowId: 8, agentProfileId: 'profile-b' };
  const cleared = forgetSavedOutcome([row, other], active);
  assert.equal(cleared[0].persistedOutcome, 'unknown');
  assert.equal(cleared[1].persistedOutcome, 'completed');
  assert.equal(row.persistedOutcome, 'completed');
});

test('saved label revisions are safe to use for conditional edits', () => {
  const row = { id: 7, agentProfileId: 'profile-a', agentSessionId: 'session-a' };
  assert.equal(savedSessionToUi(row).labelsRevision, 0);
  assert.equal(savedSessionToUi({ ...row, metadata: { _acpLocalLabelsRevision: 4 } }).labelsRevision, 4);
  for (const revision of [-1, 1.5, '1', null, Number.MAX_SAFE_INTEGER]) {
    assert.equal(savedSessionToUi({ ...row, metadata: { _acpLocalLabelsRevision: revision } }).labelsRevision, null);
  }
  for (const metadata of [null, [], { alias: 3 }, { archived: 'false' }]) {
    assert.equal(savedSessionToUi({ ...row, metadata }).labelsValid, false);
  }
});

test('saved agent deletion records are distinct from missing or invalid metadata', () => {
  const row = { id: 7, agentProfileId: 'profile-a', agentSessionId: 'session-a' };
  const attemptId = '12345678-1234-1234-1234-123456789abc';
  assert.equal(savedSessionToUi(row).agentDeletion, null);
  assert.deepEqual(
    savedSessionToUi({ ...row, metadata: { _acpLocalAgentDeletion: { attemptId, status: 'unknown' } } }).agentDeletion,
    { attemptId, status: 'unknown' }
  );
  for (const deletion of [null, {}, { attemptId: 'invalid', status: 'unknown' }, { attemptId, status: 'unexpected' }]) {
    assert.equal(savedSessionToUi({ ...row, metadata: { _acpLocalAgentDeletion: deletion } }).agentDeletion, undefined);
  }
});

test('saved list conversion rejects duplicate or incomplete identities', () => {
  const row = { id: 7, agentProfileId: 'profile-a', agentSessionId: 'same-id', workspace: '/first' };
  const otherProfile = { ...row, id: 8, agentProfileId: 'profile-b' };
  assert.deepEqual(
    savedSessionsToUi([row, otherProfile]).map((ui) => [ui.rowId, ui.agentProfileId, ui.sessionId]),
    [
      [7, 'profile-a', 'same-id'],
      [8, 'profile-b', 'same-id']
    ]
  );
  assert.throws(() => savedSessionsToUi([row, { ...otherProfile, id: 7 }]), /重複/);
  assert.throws(() => savedSessionsToUi([row, { ...row, id: 8 }]), /重複/);
  assert.throws(() => savedSessionsToUi([row, { ...otherProfile, agentSessionId: '' }]), /識別情報/);
  assert.throws(() => savedSessionsToUi(null), /一覧/);
});

test('active display requires the whole identity and refuses ambiguity', () => {
  const row = { id: 7, agentProfileId: 'profile-a', agentSessionId: 'same-id', workspace: '/first' };
  const active = { rowId: 7, agentProfileId: 'profile-a', sessionId: 'same-id' };
  assert.equal(savedSessionForActive(active, [row]), row);
  assert.equal(savedSessionForActive(active, [{ ...row, agentProfileId: 'profile-b' }]), null);
  assert.equal(savedSessionForActive(active, [{ ...row, agentSessionId: 'different' }]), null);
  assert.equal(savedSessionForActive(active, [{ ...row, id: 8 }]), null);
  assert.equal(savedSessionForActive(active, [row, row]), null);
  assert.equal(savedSessionForActive(active, [row, { ...row, agentProfileId: 'profile-b' }]), null);
  assert.equal(savedSessionForActive({ ...active, agentProfileId: '' }, [row]), null);
});

test('history search pages keep saved identities, snippets and partial results', () => {
  const row = {
    id: 8,
    agentProfileId: 'profile-a',
    agentSessionId: 'same-id',
    workspace: '/first',
    metadata: { alias: 'First', rowId: 99 }
  };
  const other = { ...row, id: 7, agentProfileId: 'profile-b', metadata: {} };
  const page = {
    hits: [
      { session: row, matched: 'body', snippet: '合成本文' },
      { session: other, matched: 'metadata', snippet: null }
    ],
    nextBefore: 7,
    partial: true,
    truncatedSession: false
  };
  const result = historySearchPageToUi(page, null);
  assert.deepEqual(
    result.sessions.map((hit) => [hit.row.rowId, hit.row.agentProfileId, hit.row.sessionId, hit.snippet]),
    [
      [8, 'profile-a', 'same-id', '合成本文'],
      [7, 'profile-b', 'same-id', null]
    ]
  );
  assert.deepEqual(result.sessions[0].selection.session, {
    rowId: 8,
    agentProfileId: 'profile-a',
    agentSessionId: 'same-id',
    workspace: '/first'
  });
  assert.equal(result.partial, true);
  assert.equal(result.nextBefore, 7);
  const missingWorkspace = historySearchPageToUi(
    { ...page, hits: [{ ...page.hits[0], session: { ...row, workspace: null } }], nextBefore: null },
    null
  ).sessions[0];
  assert.equal(missingWorkspace.selection, null);
  assert.deepEqual(missingWorkspace.historySelection.target, {
    rowId: 8,
    agentProfileId: 'profile-a',
    sessionId: 'same-id'
  });
});

test('history search rejects malformed, duplicate or out-of-order pages before display', () => {
  const row = { id: 8, agentProfileId: 'a', agentSessionId: 'one', workspace: '/first' };
  const hit = { session: row, matched: 'body', snippet: 'text' };
  const page = { hits: [hit], nextBefore: null, partial: false, truncatedSession: false };
  for (const invalid of [
    { ...page, hits: [hit, { ...hit, session: { ...row, id: 9 } }] },
    { ...page, hits: [hit, { ...hit, session: { ...row, id: 7 } }] },
    { ...page, hits: [{ ...hit, snippet: {} }] },
    { ...page, hits: [{ ...hit, matched: 'unexpected' }] },
    { ...page, nextBefore: 9 },
    { ...page, nextBefore: 0 },
    { ...page, partial: 'false' },
    { ...page, truncatedSession: undefined }
  ])
    assert.throws(() => historySearchPageToUi(invalid, null));
  assert.throws(() => historySearchPageToUi(page, 8));
  assert.throws(() => historySearchPageToUi({ ...page, hits: [], nextBefore: 8 }, 8));
  assert.deepEqual(historySearchPageToUi({ ...page, hits: [], nextBefore: 6, partial: true }, 7).sessions, []);
});
