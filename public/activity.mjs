export function sessionIdentity(row) {
  if (row == null) return null;
  if (typeof row.sessionId !== 'string' || !row.sessionId) throw new Error('会話の識別情報を確認できません。');
  if (
    typeof row.agentProfileId !== 'string' ||
    !row.agentProfileId ||
    !Number.isSafeInteger(row.rowId) ||
    row.rowId <= 0
  )
    throw new Error('会話のプロフィールまたは保存行を確認できません。');
  return JSON.stringify(['profile', row.agentProfileId, row.sessionId, row.rowId]);
}

export function findSessionForReference(rows, reference) {
  if (typeof reference?.sessionId !== 'string' || !reference.sessionId) return null;
  const profile = reference.agentProfileId;
  if (
    typeof profile !== 'string' ||
    !profile ||
    (reference.rowId !== undefined && (!Number.isSafeInteger(reference.rowId) || reference.rowId <= 0))
  )
    return null;
  const matches = rows.filter(
    (row) =>
      row.sessionId === reference.sessionId &&
      row.agentProfileId === profile &&
      (reference.rowId === undefined || row.rowId === reference.rowId)
  );
  return matches.length === 1 ? matches[0] : null;
}

function outcomeStatus(outcome) {
  switch (outcome) {
    case 'completed':
      return 'complete';
    case 'stopped':
      return 'cancelled';
    case 'limit_reached':
    case 'refused':
      return 'attention';
    default:
      return 'unknown';
  }
}

export function sessionStatus(row, snapshot) {
  if (row && snapshot?.active && sessionIdentity(row) === sessionIdentity(snapshot.active)) {
    if (snapshot.connected) {
      const matchesActive = (request) =>
        request?.sessionId === row.sessionId &&
        request.agentProfileId === row.agentProfileId &&
        request.rowId === row.rowId &&
        typeof request.epoch === 'string' &&
        !!request.epoch &&
        request.epoch === snapshot.active.epoch;
      if (snapshot.permissions?.some(matchesActive)) return 'approval';
      if (snapshot.elicitations?.some(matchesActive)) return 'question';
      if (snapshot.phase === 'running') return 'running';
    }
    return outcomeStatus(snapshot.active.lastOutcome);
  }
  return outcomeStatus(row?.persistedOutcome);
}

export const needsAttention = (status) =>
  ['approval', 'question', 'attention', 'failed', 'interrupted'].includes(status);
