const rustRuntimePhases = new Set([
  'offline',
  'closing',
  'loading',
  'idle',
  'listing',
  'deleting',
  'configuring',
  'preparing',
  'running',
  'stopping'
]);
export function isRustRuntimePhase(phase) {
  return rustRuntimePhases.has(phase);
}

// The inspection is a bounded, read-only snapshot, not a deletion decision.
export function formatMediaAudit(result) {
  const counts = [
    'referencedChecked',
    'valid',
    'missing',
    'invalidOrUnavailable',
    'metadataMismatch',
    'unconfirmedNames',
    'unknownNames',
    'legacyRecordsScanned',
    'legacyRecordsInvalid',
    'legacyReferencesChecked',
    'legacyValid',
    'legacyMissing',
    'legacyInvalidOrUnavailable',
    'legacyMetadataMismatch'
  ];
  const flags = ['referencedTruncated', 'namesTruncated', 'byteBudgetExceeded', 'legacyPresent', 'legacyScanTruncated'];
  if (
    !result ||
    counts.some((key) => !Number.isSafeInteger(result[key]) || result[key] < 0) ||
    flags.some((key) => typeof result[key] !== 'boolean') ||
    result.referencedChecked > 2000 ||
    result.valid + result.missing + result.invalidOrUnavailable + result.metadataMismatch !==
      result.referencedChecked ||
    result.unconfirmedNames + result.unknownNames > 4000 ||
    result.legacyRecordsScanned > 1000 ||
    result.legacyRecordsInvalid > result.legacyRecordsScanned ||
    result.legacyReferencesChecked > 2000 ||
    (!result.legacyPresent &&
      (result.legacyRecordsScanned !== 0 || result.legacyReferencesChecked !== 0 || result.legacyScanTruncated)) ||
    result.legacyValid + result.legacyMissing + result.legacyInvalidOrUnavailable + result.legacyMetadataMismatch !==
      result.legacyReferencesChecked
  )
    throw new Error('画像検査の応答を確認できません。');
  const legacy = result.legacyPresent
    ? `旧記録 ${result.legacyRecordsScanned} 件中 ${result.legacyRecordsInvalid} 件は解析できませんでした。既知の旧画像参照 ${result.legacyReferencesChecked} 件（正常 ${result.legacyValid}、欠落 ${result.legacyMissing}、不正または取得不能 ${result.legacyInvalidOrUnavailable}、種類の不一致 ${result.legacyMetadataMismatch}）。旧形式の参照は網羅できません。`
    : '';
  return `参照画像の確認 ${result.referencedChecked} 件（正常 ${result.valid}、欠落 ${result.missing}、不正または取得不能 ${result.invalidOrUnavailable}、記録との不一致 ${result.metadataMismatch}）。新形式の参照未確認の名前 ${result.unconfirmedNames} 件、不明な名前 ${result.unknownNames} 件。${legacy}${result.referencedTruncated || result.namesTruncated || result.byteBudgetExceeded || result.legacyScanTruncated ? '上限に達したため検査は一部のみです。' : ''}検査時点の参考値であり、削除対象の判定ではありません。`;
}

export function localDeletionMediaSummary(preview, target) {
  const counts = [
    'eventCount',
    'legacyRecordCount',
    'draftCount',
    'notificationCount',
    'mediaCount',
    'unsharedMediaCount',
    'replaySnapshotCount',
    'replaySnapshotBytes'
  ];
  if (
    !target ||
    !Number.isSafeInteger(target.rowId) ||
    target.rowId <= 0 ||
    typeof target.agentProfileId !== 'string' ||
    !target.agentProfileId ||
    typeof target.agentSessionId !== 'string' ||
    !target.agentSessionId ||
    !preview ||
    preview.rowId !== target.rowId ||
    preview.agentProfileId !== target.agentProfileId ||
    preview.agentSessionId !== target.agentSessionId ||
    counts.some((key) => !Number.isSafeInteger(preview[key]) || preview[key] < 0) ||
    preview.unsharedMediaCount > preview.mediaCount ||
    typeof preview.legacyMediaRetained !== 'boolean' ||
    (preview.legacyMediaRetained && preview.unsharedMediaCount !== 0) ||
    (!preview.legacyMediaRetained && preview.legacyRecordCount !== 0) ||
    typeof preview.fingerprint !== 'string' ||
    !/^[a-f0-9]{64}$/.test(preview.fingerprint)
  ) {
    throw new Error('削除対象または削除範囲を確認できません。');
  }
  const replay = `保存したエージェント再生 ${preview.replaySnapshotCount} 件（${preview.replaySnapshotBytes} バイト）も削除します。`;
  if (preview.legacyMediaRetained) {
    return `${replay}新形式で記録された画像 ${preview.mediaCount} 件があります。移行済み記録があるため、共有関係を完全には確認できず、画像ファイルは保持します。`;
  }
  return `${replay}新形式で記録された画像 ${preview.mediaCount} 件のうち、ほかの会話と共有されていない ${preview.unsharedMediaCount} 件のファイル削除を試みます。`;
}

export class LocalDeletionOutcomeUnknown extends Error {
  constructor() {
    super('削除結果を確認できません。自動再試行していません。会話一覧と画像の状態を確認してから操作してください。');
    this.name = 'LocalDeletionOutcomeUnknown';
  }
}

export async function runLocalDeletion({ target, current, preview, confirm, remove }) {
  const check = () => {
    if (!current()) throw new Error('会話または一覧が変わったため削除を中止しました。');
  };
  check();
  const scope = await preview(target);
  const mediaSummary = localDeletionMediaSummary(scope, target);
  check();
  if (!(await confirm(scope, mediaSummary))) return { cancelled: true };
  check();
  let result;
  try {
    result = await remove(scope);
  } catch {
    throw new LocalDeletionOutcomeUnknown();
  }
  if (
    result?.deleted !== true ||
    result?.agentDeleted !== false ||
    !(
      result.pendingMediaCleanup === null ||
      (Number.isSafeInteger(result.pendingMediaCleanup) && result.pendingMediaCleanup >= 0)
    )
  ) {
    throw new LocalDeletionOutcomeUnknown();
  }
  return { cancelled: false, result, preview: scope };
}

export function workspacesToUi(rows) {
  if (!Array.isArray(rows)) throw new Error('作業場所の一覧を確認できません。');
  const ids = new Set(),
    paths = new Set();
  return rows.map((row) => {
    if (
      !Number.isSafeInteger(row?.id) ||
      row.id <= 0 ||
      typeof row.path !== 'string' ||
      !row.path.trim() ||
      typeof row.displayPath !== 'string' ||
      !row.displayPath.trim()
    ) {
      throw new Error('作業場所の識別情報を確認できません。');
    }
    if (ids.has(row.id) || paths.has(row.path)) throw new Error('作業場所の識別情報が重複しています。');
    ids.add(row.id);
    paths.add(row.path);
    return { id: row.id, path: row.path, displayPath: row.displayPath };
  });
}

export function savedSessionToUi(row) {
  if (
    !Number.isSafeInteger(row?.id) ||
    row.id <= 0 ||
    typeof row.agentProfileId !== 'string' ||
    !row.agentProfileId.trim() ||
    typeof row.agentSessionId !== 'string' ||
    !row.agentSessionId.trim()
  )
    return null;
  const metadata = row.metadata && typeof row.metadata === 'object' && !Array.isArray(row.metadata) ? row.metadata : {};
  const optionalText = (value) => (typeof value === 'string' ? value : undefined);
  const revision = metadata._acpLocalLabelsRevision;
  const deletion = metadata._acpLocalAgentDeletion;
  const validDeletion =
    deletion &&
    typeof deletion === 'object' &&
    !Array.isArray(deletion) &&
    typeof deletion.attemptId === 'string' &&
    /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(deletion.attemptId) &&
    ['pending', 'unknown', 'reviewed_unknown', 'removed_from_list'].includes(deletion.status);
  return {
    rowId: row.id,
    agentProfileId: row.agentProfileId,
    sessionId: row.agentSessionId,
    cwd: optionalText(row.workspace),
    alias: optionalText(metadata.alias),
    title: optionalText(metadata.title),
    updatedAt: optionalText(metadata.updatedAt),
    branch: optionalText(metadata.branch),
    branches:
      Array.isArray(metadata.branches) && metadata.branches.every((branch) => typeof branch === 'string')
        ? [...metadata.branches]
        : undefined,
    archived: metadata.archived === true,
    persistedOutcome: ['completed', 'stopped', 'limit_reached', 'refused', 'unknown'].includes(row.persistedOutcome)
      ? row.persistedOutcome
      : 'unknown',
    agentDeletion:
      deletion === undefined
        ? null
        : validDeletion
          ? { attemptId: deletion.attemptId, status: deletion.status }
          : undefined,
    labelsRevision:
      revision === undefined
        ? 0
        : Number.isSafeInteger(revision) && revision >= 0 && revision < Number.MAX_SAFE_INTEGER
          ? revision
          : null,
    labelsValid:
      (row.metadata === undefined ||
        (row.metadata !== null && typeof row.metadata === 'object' && !Array.isArray(row.metadata))) &&
      (metadata.alias === undefined || typeof metadata.alias === 'string') &&
      (metadata.archived === undefined || typeof metadata.archived === 'boolean')
  };
}

export function savedOutcomesMatchRuntime(snapshot, runtime, seenSeq) {
  if (
    !snapshot ||
    !runtime ||
    typeof snapshot.bootId !== 'string' ||
    !snapshot.bootId ||
    snapshot.bootId !== runtime.bootId ||
    !Number.isSafeInteger(snapshot.seq) ||
    snapshot.seq !== seenSeq ||
    snapshot.phase !== runtime.phase ||
    snapshot.connected !== runtime.connected
  )
    return false;
  const a = snapshot.active,
    b = runtime.active;
  if (!a || !b) return a === null && b === null;
  return (
    Number.isSafeInteger(a.rowId) &&
    a.rowId > 0 &&
    a.rowId === b.rowId &&
    typeof a.agentProfileId === 'string' &&
    !!a.agentProfileId &&
    a.agentProfileId === b.agentProfileId &&
    typeof a.sessionId === 'string' &&
    !!a.sessionId &&
    a.sessionId === b.sessionId &&
    typeof a.epoch === 'string' &&
    !!a.epoch &&
    a.epoch === b.epoch &&
    a.lastOutcome === b.lastOutcome
  );
}

export function forgetSavedOutcome(rows, active) {
  if (!active) return rows;
  return rows.map((row) =>
    row.rowId === active.rowId && row.agentProfileId === active.agentProfileId && row.sessionId === active.sessionId
      ? { ...row, persistedOutcome: 'unknown' }
      : row
  );
}

export function savedSessionsToUi(rows) {
  if (!Array.isArray(rows)) throw new Error('保存済み会話の一覧を確認できません。');
  const rowIds = new Set(),
    identities = new Set();
  return rows.map((row) => {
    const ui = savedSessionToUi(row);
    if (!ui) throw new Error('保存済み会話の識別情報を確認できません。');
    const identity = JSON.stringify([ui.agentProfileId, ui.sessionId]);
    if (rowIds.has(ui.rowId) || identities.has(identity)) {
      throw new Error('保存済み会話の識別情報が重複しています。');
    }
    rowIds.add(ui.rowId);
    identities.add(identity);
    return ui;
  });
}

export function savedSessionForActive(active, sessions) {
  if (
    !Number.isSafeInteger(active?.rowId) ||
    active.rowId <= 0 ||
    typeof active.agentProfileId !== 'string' ||
    !active.agentProfileId.trim() ||
    typeof active.sessionId !== 'string' ||
    !active.sessionId.trim()
  )
    return null;
  const matches = sessions.filter((row) => row.id === active.rowId);
  const row = matches.length === 1 ? matches[0] : null;
  return row?.agentProfileId === active.agentProfileId &&
    row.agentSessionId === active.sessionId &&
    savedSessionToUi(row)
    ? row
    : null;
}

export function selectSavedSession(row) {
  const ui = savedSessionToUi(row);
  if (!ui || typeof ui.cwd !== 'string' || !ui.cwd.trim()) return null;
  return {
    session: { rowId: ui.rowId, agentProfileId: ui.agentProfileId, agentSessionId: ui.sessionId, workspace: ui.cwd },
    name: ui.alias || ui.title || ui.sessionId,
    workspace: ui.cwd
  };
}

export function selectSavedHistory(row) {
  const ui = savedSessionToUi(row);
  if (!ui) return null;
  return {
    target: { rowId: ui.rowId, agentProfileId: ui.agentProfileId, sessionId: ui.sessionId },
    name: ui.alias || ui.title || ui.sessionId
  };
}

export function historySearchPageToUi(page, before) {
  const validCursor = (value) => value === null || (Number.isSafeInteger(value) && value > 0);
  if (
    !validCursor(before) ||
    !page ||
    !Array.isArray(page.hits) ||
    page.hits.length > 50 ||
    !validCursor(page.nextBefore) ||
    typeof page.partial !== 'boolean' ||
    typeof page.truncatedSession !== 'boolean'
  ) {
    throw new Error('履歴検索の結果を確認できません。');
  }
  const rows = savedSessionsToUi(page.hits.map((hit) => hit?.session));
  let previous = before;
  const sessions = page.hits.map((hit, index) => {
    const row = rows[index];
    if (
      (previous !== null && row.rowId >= previous) ||
      !['body', 'metadata'].includes(hit.matched) ||
      (hit.snippet !== null && typeof hit.snippet !== 'string')
    ) {
      throw new Error('履歴検索の結果を確認できません。');
    }
    previous = row.rowId;
    return {
      row,
      selection: selectSavedSession(hit.session),
      historySelection: selectSavedHistory(hit.session),
      snippet: hit.snippet
    };
  });
  if (
    page.nextBefore !== null &&
    ((before !== null && page.nextBefore >= before) ||
      (rows.length > 0 && page.nextBefore > rows[rows.length - 1].rowId))
  ) {
    throw new Error('履歴検索の続きの位置を確認できません。');
  }
  return { sessions, nextBefore: page.nextBefore, partial: page.partial, truncatedSession: page.truncatedSession };
}

export function selectNotificationSession(notice, sessions) {
  if (!notice?.agentSessionId || !notice.agentProfileId) return null;
  const rows = sessions.filter((item) => item.id === notice.sessionId);
  const row = rows.length === 1 ? rows[0] : null;
  return row?.agentSessionId === notice.agentSessionId && row.agentProfileId === notice.agentProfileId
    ? selectSavedSession(row)
    : null;
}
// A native picker can remain open while the browser changes screens or
// credentials. A late result must never replace the user's later input.
export async function chooseWorkspaceFolder({ getContext, request, apply }) {
  const before = getContext();
  if (!before.online || !before.open) throw new Error('接続後にフォルダーを選択してください。');
  const isCurrent = () => {
    const after = getContext();
    return (
      after.online &&
      after.open &&
      after.credential === before.credential &&
      after.intent === before.intent &&
      after.path === before.path
    );
  };
  let result;
  try {
    result = await request();
  } catch (error) {
    if (!isCurrent()) return false;
    throw error;
  }
  if (!isCurrent()) return false;
  if (
    !result ||
    !Object.hasOwn(result, 'path') ||
    (result.path !== null && (typeof result.path !== 'string' || !result.path))
  )
    throw new Error('フォルダー選択の結果を確認できません。');
  if (result.path === null) return false;
  apply(result.path);
  return true;
}
