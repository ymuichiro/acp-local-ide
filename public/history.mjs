import { applyTimeline, transcriptMarkdown, validTimelineKind } from './model.mjs';
import { prepareSnapshot } from './reconnect.mjs';
import { savedSessionToUi } from './session-selection.mjs';

function validCursor(cursor) {
  return (
    cursor &&
    ['legacy', 'event'].includes(cursor.source) &&
    Number.isSafeInteger(cursor.position) &&
    cursor.position > 0
  );
}

function compareCursor(a, b) {
  if (a.source !== b.source) return a.source === 'legacy' ? -1 : 1;
  return Math.sign(a.position - b.position);
}

export function historyIdentity(active) {
  if (
    !Number.isSafeInteger(active?.rowId) ||
    active.rowId <= 0 ||
    typeof active.agentProfileId !== 'string' ||
    !active.agentProfileId.trim() ||
    typeof active.sessionId !== 'string' ||
    !active.sessionId.trim()
  ) {
    throw new Error('履歴の対象または位置を確認できませんでした。');
  }
  return { rowId: active.rowId, agentProfileId: active.agentProfileId, agentSessionId: active.sessionId };
}

export function historyUrl(active, before, through) {
  const identity = historyIdentity(active);
  if ((before != null && !validCursor(before)) || (through != null && !validCursor(through))) {
    throw new Error('履歴の対象または位置を確認できませんでした。');
  }
  const params = new URLSearchParams({ ...identity, rowId: String(identity.rowId), limit: '100' });
  if (before) {
    params.set('beforeSource', before.source);
    params.set('beforePosition', String(before.position));
  }
  if (through) {
    params.set('throughSource', through.source);
    params.set('throughPosition', String(through.position));
  }
  return `/api/history?${params}`;
}

export function historyImageUrl(active, image) {
  const identity = historyIdentity(active);
  if (!['image/png', 'image/jpeg', 'image/gif', 'image/webp'].includes(image?.mimeType)) {
    throw new Error('この会話の画像を確認できません。');
  }
  const asset = /^([a-f0-9]{64})\.(png|jpg|gif|webp)$/.test(image.assetId || '') ? image.assetId : null;
  const legacy = image.legacyImage;
  const validLegacy =
    legacy &&
    Number.isSafeInteger(legacy.position) &&
    legacy.position > 0 &&
    typeof legacy.pointer === 'string' &&
    legacy.pointer.startsWith('/') &&
    legacy.pointer.length <= 2048 &&
    /^[a-f0-9]{64}$/.test(legacy.contentHash || '');
  if (!asset && !validLegacy) throw new Error('この会話の画像を確認できません。');
  const params = new URLSearchParams(
    asset
      ? { ...identity, rowId: String(identity.rowId), id: asset }
      : {
          ...identity,
          rowId: String(identity.rowId),
          position: String(legacy.position),
          pointer: legacy.pointer,
          contentHash: legacy.contentHash
        }
  );
  return `${asset ? '/api/media' : '/api/media/legacy'}?${params}`;
}

const mediaTypes = {
  png: 'image/png',
  jpg: 'image/jpeg',
  gif: 'image/gif',
  webp: 'image/webp',
  wav: 'audio/wav',
  mp3: 'audio/mpeg',
  ogg: 'audio/ogg',
  flac: 'audio/flac',
  webm: 'audio/webm',
  m4a: 'audio/mp4',
  bin: 'application/octet-stream'
};

export function mediaAssetMime(id) {
  if (typeof id !== 'string') return null;
  const suffix = /^[a-f0-9]{64}\.([a-z0-9]{3,4})$/.exec(id)?.[1];
  return Object.hasOwn(mediaTypes, suffix) ? mediaTypes[suffix] : null;
}

export function historyMediaUrl(active, media) {
  const identity = historyIdentity(active);
  const mime = mediaAssetMime(media?.assetId);
  if (!mime || media.mimeType !== mime) {
    throw new Error('この会話の添付ファイルを確認できません。');
  }
  return `/api/media?${new URLSearchParams({ ...identity, rowId: String(identity.rowId), id: media.assetId })}`;
}

export function validateHistoryTarget(active) {
  if (active === null) return;
  if (
    !active ||
    typeof active !== 'object' ||
    Array.isArray(active) ||
    typeof active.epoch !== 'string' ||
    !active.epoch.trim() ||
    !Object.hasOwn(active, 'latestCursor') ||
    active.latestCursor === undefined
  ) {
    throw new Error('履歴の対象または位置を確認できませんでした。');
  }
  historyUrl(active, null, active.latestCursor);
}

export function prepareRustHistory(snapshot, loadHistory, current) {
  validateHistoryTarget(snapshot?.active);
  return prepareSnapshot(snapshot, loadHistory, current, (page, through) =>
    validateHistoryPage(page, { through, requireThrough: true })
  );
}

export function sameActive(a, b) {
  if (a == null || b == null) return a == null && b == null;
  return (
    a.rowId === b.rowId && a.agentProfileId === b.agentProfileId && a.sessionId === b.sessionId && a.epoch === b.epoch
  );
}

export function approvalTarget(permission, active) {
  if (
    typeof permission?.sessionId !== 'string' ||
    !permission.sessionId ||
    typeof permission.epoch !== 'string' ||
    !permission.epoch ||
    permission.sessionId !== active?.sessionId ||
    permission.epoch !== active?.epoch
  )
    return null;
  if (
    !Number.isSafeInteger(permission.rowId) ||
    permission.rowId <= 0 ||
    typeof permission.agentProfileId !== 'string' ||
    !permission.agentProfileId.trim() ||
    permission.rowId !== active.rowId ||
    permission.agentProfileId !== active.agentProfileId
  )
    return null;
  return { sessionId: permission.sessionId, epoch: permission.epoch };
}

export function validatePermissions(permissions, active) {
  const invalid = () => {
    throw new Error('承認要求の対象を確認できません。状態を更新してください。');
  };
  if (!Array.isArray(permissions)) invalid();
  const ids = new Set();
  return permissions.map((permission) => {
    const target = approvalTarget(permission, active);
    if (
      !target ||
      typeof permission.id !== 'string' ||
      !permission.id ||
      ids.has(permission.id) ||
      !Array.isArray(permission.choices) ||
      !permission.choices.length
    )
      invalid();
    ids.add(permission.id);
    const choices = new Set();
    for (const choice of permission.choices) {
      if (
        !['allow_once', 'reject_once'].includes(choice?.kind) ||
        typeof choice.optionId !== 'string' ||
        !choice.optionId ||
        choices.has(choice.optionId)
      )
        invalid();
      choices.add(choice.optionId);
    }
    return { permission, target };
  });
}

// Call only with choices returned by validatePermissions. A cancellation is
// separate from every agent-provided rejection option.
export function permissionActions(choices) {
  return [
    { optionId: null, kind: 'cancel', label: 'キャンセル' },
    ...choices.map((choice) => {
      // The agent's free-form name must not replace the actual ACP outcome.
      const action = choice.kind === 'allow_once' ? '今回のみ許可' : '拒否';
      const name = typeof choice.name === 'string' && choice.name.trim() ? choice.name : '';
      let label = action;
      const matchingNames = choice.kind === 'allow_once' ? ['allow once', '今回のみ許可'] : ['reject', '拒否'];
      const duplicate =
        matchingNames.includes(name.toLowerCase()) &&
        !choices.some((other) => other !== choice && other.kind === choice.kind);
      if (name && !duplicate) {
        const shown = visiblePermissionText(name.slice(0, 256)).replace(/\n/g, '\\n').replace(/\t/g, '\\t');
        label += `（提示された名称: ${shown}${name.length > 256 ? '…省略' : ''}）`;
      }
      return { optionId: choice.optionId, kind: choice.kind, label };
    })
  ];
}

// Display formatting only: these characters can alter the visible ordering of
// untrusted commands and paths. The underlying permission is never changed.
export function visiblePermissionText(value) {
  return String(value).replace(
    /[\u0000-\u0008\u000b-\u001f\u007f-\u009f\u061c\u200b-\u200f\u2028-\u202e\u2060\u2066-\u2069\ufeff]/g,
    (character) => `\\u${character.charCodeAt(0).toString(16).padStart(4, '0')}`
  );
}

export function permissionDetailsJson(toolCall) {
  return visiblePermissionText(JSON.stringify(toolCall ?? {}, null, 2) ?? '{}');
}

// This is a partial, explicitly attributed view of agent-supplied fields; the
// complete object must remain available alongside it when granting access.
export function permissionSummary(toolCall) {
  const call = toolCall && typeof toolCall === 'object' && !Array.isArray(toolCall) ? toolCall : {};
  const raw = call.rawInput && typeof call.rawInput === 'object' && !Array.isArray(call.rawInput) ? call.rawInput : {};
  const kinds = {
    read: '読み取り',
    edit: '編集',
    delete: '削除',
    move: '移動',
    search: '検索',
    execute: 'コマンド実行',
    think: '思考',
    fetch: '外部への取得',
    switch_mode: 'モード変更',
    other: 'その他'
  };
  const rows = [
    {
      label: '操作の種類',
      value: typeof call.kind === 'string' && Object.hasOwn(kinds, call.kind) ? kinds[call.kind] : '不明'
    }
  ];
  let targets = 0,
    omitted = false;
  const add = (label, value) => {
    if (typeof value !== 'string' || !value.length) return;
    targets++;
    if (rows.length >= 21) {
      omitted = true;
      return;
    }
    let shown = value.slice(0, 4096);
    if (shown.length < value.length && /[\ud800-\udbff]$/.test(shown)) shown = shown.slice(0, -1);
    if (shown.length < value.length) {
      shown += '\n…省略。全詳細を確認してください。';
      omitted = true;
    }
    rows.push({ label, value: visiblePermissionText(shown) });
  };
  add('提示されたコマンド', raw.command);
  if ((typeof raw.command !== 'string' || !raw.command.length) && Array.isArray(raw.commands)) {
    for (const command of raw.commands.slice(0, 21)) add('提示されたコマンド', command);
    omitted ||= raw.commands.length > 21;
  }
  for (const key of ['path', 'filePath', 'file_path']) add('提示されたパス', raw[key]);
  if (Array.isArray(raw.paths)) {
    for (const path of raw.paths.slice(0, 21)) add('提示されたパス', path);
    omitted ||= raw.paths.length > 21;
  }
  if (Array.isArray(call.locations)) {
    for (const location of call.locations.slice(0, 21)) {
      if (location && typeof location === 'object' && !Array.isArray(location)) add('提示された場所', location.path);
    }
    omitted ||= call.locations.length > 21;
  }
  add('提示された接続先', raw.url);
  if (!targets) rows.push({ label: '操作対象', value: '不明。全詳細を確認してください。' });
  if (omitted) rows.push({ label: '表示', value: '要約の一部を省略しています。全詳細を確認してください。' });
  return rows;
}

export function recordTargetsActive(record, active) {
  if (
    !Number.isSafeInteger(record?.rowId) ||
    record.rowId <= 0 ||
    typeof record.agentProfileId !== 'string' ||
    !record.agentProfileId.trim() ||
    typeof record.sessionId !== 'string' ||
    !record.sessionId ||
    typeof record.epoch !== 'string' ||
    !record.epoch
  ) {
    throw new Error('履歴通知の対象を確認できませんでした。');
  }
  return active != null && sameActive(record, active);
}

export function validateLiveCursor(cursor, previous) {
  if (
    !validCursor(cursor) ||
    cursor.source !== 'event' ||
    (previous != null && (!validCursor(previous) || compareCursor(previous, cursor) >= 0))
  ) {
    throw new Error('履歴通知の順序を確認できませんでした。');
  }
}

export function validateStateCursor(cursor, last) {
  if (
    (cursor === null && last === null) ||
    (validCursor(cursor) && validCursor(last) && compareCursor(cursor, last) === 0)
  )
    return;
  throw new Error('履歴の水位が一致しないため再同期します。');
}

export function rustStateNeedsHistory(previous, next, records) {
  validateHistoryTarget(next);
  if (!sameActive(previous, next)) return true;
  if (next) validateStateCursor(next.latestCursor, records.at(-1)?.cursor ?? null);
  return false;
}

export function appendRustLiveRecord(records, record, active) {
  if (!recordTargetsActive(record, active)) return false;
  validateLiveCursor(record.cursor, records.at(-1)?.cursor);
  if (records.length >= 5000) throw new Error('履歴が大きいため再同期します。');
  records.push({ cursor: record.cursor, payload: record });
  return true;
}

export function validateHistoryPage(page, { before = null, through = null, requireThrough = false } = {}) {
  const invalid = () => {
    throw new Error('履歴の応答または順序を確認できませんでした。');
  };
  if (
    (before != null && !validCursor(before)) ||
    (through != null && !validCursor(through)) ||
    !page ||
    !Array.isArray(page.records) ||
    page.records.length > 100 ||
    (page.nextBefore !== null && !validCursor(page.nextBefore))
  )
    invalid();
  let previous = null;
  for (const row of page.records) {
    const cursor = row?.cursor;
    if (
      !validCursor(cursor) ||
      (previous && compareCursor(previous, cursor) >= 0) ||
      (before && compareCursor(cursor, before) >= 0) ||
      (through && compareCursor(cursor, through) > 0)
    )
      invalid();
    previous = cursor;
  }
  if (page.nextBefore && (!page.records.length || compareCursor(page.nextBefore, page.records[0].cursor) !== 0))
    invalid();
  if (requireThrough && (!through || !previous || compareCursor(previous, through) !== 0)) invalid();
  return page;
}

export function initialSavedHistory(page) {
  validateHistoryPage(page);
  return { records: page.records, before: page.nextBefore, through: page.records.at(-1)?.cursor ?? null };
}

export function prependSavedHistory(history, page) {
  if (!history?.before || !history.through || !Array.isArray(history.records)) {
    throw new Error('履歴の続きを確認できませんでした。');
  }
  validateHistoryPage(page, { before: history.before, through: history.through });
  if (history.records.length + page.records.length > 5000) {
    throw new Error('一度に表示できる履歴は 5000 件までです。');
  }
  return { records: [...page.records, ...history.records], before: page.nextBefore, through: history.through };
}

export function timelineFromRecords(records, { strict = false } = {}) {
  let items = [];
  for (const row of records) {
    const id = `notice-${row.cursor?.source}-${row.cursor?.position}`;
    if (row.invalidLegacyLine || row.omittedBytes) {
      if (strict) throw new Error('表示できない履歴があるため Markdown を作成できません。JSONL で確認してください。');
      items.push({
        id,
        kind: 'notice',
        text: row.invalidLegacyLine
          ? '読み取れない旧履歴の行があります。元データは保持されています。'
          : `大きな履歴 (${row.omittedBytes} bytes) は省略されています。`,
        rawRecordCursor: validCursor(row.cursor) ? { ...row.cursor } : null
      });
    } else if (
      row.payload &&
      typeof row.payload === 'object' &&
      !Array.isArray(row.payload) &&
      typeof row.payload.type === 'string'
    ) {
      try {
        if (
          ['user', 'update'].includes(row.payload.type) &&
          (row.payload.data === null || (row.payload.data?.images != null && !Array.isArray(row.payload.data.images)))
        ) {
          throw new Error('Invalid timeline event');
        }
        const next = applyTimeline(items, row.payload);
        if (
          row.payload.type === 'history_snapshot' &&
          (!Array.isArray(next) ||
            next.some(
              (item) =>
                !item ||
                typeof item !== 'object' ||
                !validTimelineKind(item.kind) ||
                (item.images != null && !Array.isArray(item.images))
            ))
        ) {
          throw new Error('Invalid timeline snapshot');
        }
        items = next;
      } catch {
        if (strict) throw new Error('表示できない履歴があるため Markdown を作成できません。JSONL で確認してください。');
        items.push({
          id,
          kind: 'notice',
          text: '表示できない履歴があります。',
          rawRecordCursor: validCursor(row.cursor) ? { ...row.cursor } : null
        });
      }
    } else {
      if (strict) throw new Error('表示できない履歴があるため Markdown を作成できません。JSONL で確認してください。');
      items.push({ id, kind: 'notice', text: '表示できない履歴があります。' });
    }
  }
  return items;
}

export function markdownFromRustExport(text, target) {
  const invalid = () => {
    throw new Error('Markdown 用の履歴を確認できません。JSONL で確認してください。');
  };
  if (typeof text !== 'string' || !text.endsWith('\n')) invalid();
  const records = [];
  let offset = 0,
    manifest = null,
    stage = 0,
    lastEvent = 0;
  while (offset < text.length) {
    const end = text.indexOf('\n', offset);
    if (end < 0 || end === offset) invalid();
    let line;
    try {
      line = JSON.parse(text.slice(offset, end));
    } catch {
      invalid();
    }
    offset = end + 1;
    if (!line || typeof line !== 'object' || Array.isArray(line)) invalid();
    if (!manifest) {
      if (
        line.source !== 'manifest' ||
        line.format !== 'acp-local-ide-rust-history' ||
        line.schemaVersion !== 2 ||
        !Array.isArray(line.sessions) ||
        line.sessions.length !== 1
      )
        invalid();
      const session = savedSessionToUi(line.sessions[0]);
      if (
        !session ||
        session.rowId !== target.rowId ||
        session.agentProfileId !== target.agentProfileId ||
        session.sessionId !== target.agentSessionId
      )
        invalid();
      manifest = session;
      continue;
    }
    if (line.source === 'media') {
      stage = 2;
      continue;
    }
    if (
      !['legacy-client', 'client'].includes(line.source) ||
      stage === 2 ||
      line.rowId !== target.rowId ||
      line.agentProfileId !== target.agentProfileId ||
      line.sessionId !== target.agentSessionId ||
      typeof line.raw !== 'string'
    )
      invalid();
    const legacy = line.source === 'legacy-client';
    if (legacy && stage !== 0) invalid();
    if (!legacy) {
      stage = 1;
      if (!Number.isSafeInteger(line.cursor) || line.cursor <= lastEvent) invalid();
      lastEvent = line.cursor;
    }
    if (records.length >= 5000) throw new Error('Markdown は履歴 5000 件までです。JSONL で確認してください。');
    let payload;
    try {
      payload = JSON.parse(line.raw);
    } catch {
      invalid();
    }
    records.push({
      cursor: { source: legacy ? 'legacy' : 'event', position: legacy ? records.length + 1 : line.cursor },
      payload
    });
  }
  if (!manifest) invalid();
  return transcriptMarkdown(timelineFromRecords(records, { strict: true }), manifest);
}

// The older Node export wraps each client record as {source, sessionId, raw}.
// Keep this an explicit alternative: its sessionId-only identity cannot
// represent every Rust store, and it is not a backup or a CLI-side export.
export function legacyJsonlFromRustExport(text, target = null) {
  const invalid = () => {
    throw new Error('旧形式に変換できません。通常の JSONL で記録を確認してください。');
  };
  const tooLarge = () => {
    throw new Error('旧形式の変換上限を超えました。通常の JSONL で記録を確認してください。');
  };
  const maxBytes = 32 * 1024 * 1024,
    maxRecords = 100_000;
  if (typeof text !== 'string' || !text.endsWith('\n') || text.length > maxBytes) invalid();
  const records = [],
    assets = new Map(),
    sessions = new Map(),
    ids = new Set();
  let offset = 0,
    manifest = null,
    stage = 0,
    lastEvent = 0;
  let lastLegacyFile = null,
    lastLegacyLine = 0,
    legacyPartial = false;
  const legacyFiles = new Set();
  while (offset < text.length) {
    const end = text.indexOf('\n', offset);
    if (end <= offset) invalid();
    let line;
    try {
      line = JSON.parse(text.slice(offset, end));
    } catch {
      invalid();
    }
    offset = end + 1;
    if (!line || typeof line !== 'object' || Array.isArray(line)) invalid();
    if (!manifest) {
      if (
        line.source !== 'manifest' ||
        line.format !== 'acp-local-ide-rust-history' ||
        line.schemaVersion !== 2 ||
        typeof line.exportedAt !== 'string' ||
        !Array.isArray(line.sessions) ||
        line.sessions.length > 10_000
      )
        invalid();
      const rows = [];
      for (const row of line.sessions) {
        const session = savedSessionToUi(row);
        if (
          !session ||
          !row.metadata ||
          typeof row.metadata !== 'object' ||
          Array.isArray(row.metadata) ||
          (row.workspace !== null && typeof row.workspace !== 'string') ||
          ids.has(session.sessionId) ||
          sessions.has(session.rowId)
        )
          invalid();
        ids.add(session.sessionId);
        sessions.set(session.rowId, session);
        rows.push({
          ...row.metadata,
          sessionId: session.sessionId,
          cwd: row.workspace,
          acpLocalExport: {
            rowId: row.id,
            agentProfileId: row.agentProfileId,
            agentKind: row.agentKind,
            agentExecutable: row.agentExecutable,
            originalMetadata: row.metadata
          }
        });
      }
      if (
        target &&
        (rows.length !== 1 ||
          !sessions.has(target.rowId) ||
          sessions.get(target.rowId).agentProfileId !== target.agentProfileId ||
          sessions.get(target.rowId).sessionId !== target.agentSessionId)
      )
        invalid();
      manifest = {
        source: 'manifest',
        schemaVersion: 1,
        exportedAt: line.exportedAt,
        sessions: rows,
        scope:
          'App-side client records only; Copilot CLI events, drafts, goals, notifications and backups are not included.',
        sensitive: true,
        liveSnapshot: true,
        acpLocalFormat: 'node-jsonl-compatible-client-records'
      };
      continue;
    }
    if (line.source === 'media') {
      stage = 2;
      const mime = mediaAssetMime(line.assetId);
      if (
        !mime ||
        assets.has(line.assetId) ||
        line.mimeType !== mime ||
        line.encoding !== 'base64' ||
        typeof line.data !== 'string' ||
        !line.data ||
        line.data.length > 16 * 1024 * 1024 ||
        line.data.length % 4 !== 0 ||
        !/^[A-Za-z0-9+/]*={0,2}$/.test(line.data)
      )
        invalid();
      const padding = line.data.endsWith('==') ? 2 : line.data.endsWith('=') ? 1 : 0;
      const alphabet = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
      if (padding && alphabet.indexOf(line.data[line.data.length - padding - 1]) & (padding === 2 ? 15 : 3)) invalid();
      if (assets.size >= 256) tooLarge();
      assets.set(line.assetId, { mime: line.mimeType, data: line.data });
      continue;
    }
    if (stage === 2 || !['legacy-client', 'client'].includes(line.source) || typeof line.raw !== 'string') invalid();
    if (records.length >= maxRecords) tooLarge();
    if (line.rowId === null) {
      if (target || line.agentProfileId !== null || line.sessionId !== null) invalid();
    } else {
      const session = sessions.get(line.rowId);
      if (!session || line.agentProfileId !== session.agentProfileId || line.sessionId !== session.sessionId) invalid();
    }
    if (line.source === 'legacy-client') {
      if (
        stage !== 0 ||
        typeof line.fileName !== 'string' ||
        !line.fileName ||
        !Number.isSafeInteger(line.lineNumber) ||
        line.lineNumber < 1 ||
        typeof line.partial !== 'boolean' ||
        line.lineEnding !== (line.partial ? 'none' : 'lf')
      )
        invalid();
      if (line.fileName !== lastLegacyFile) {
        if (legacyFiles.has(line.fileName)) invalid();
        legacyFiles.add(line.fileName);
        lastLegacyFile = line.fileName;
        lastLegacyLine = 0;
        legacyPartial = false;
      }
      if (legacyPartial || line.lineNumber <= lastLegacyLine) invalid();
      lastLegacyLine = line.lineNumber;
      legacyPartial = line.partial;
    } else {
      stage = 1;
      if (!Number.isSafeInteger(line.cursor) || line.cursor <= lastEvent) invalid();
      lastEvent = line.cursor;
    }
    records.push(line);
  }
  if (!manifest) invalid();
  const encoder = new TextEncoder(),
    output = [];
  let outputBytes = 0,
    expandedBytes = 0;
  const write = (value) => {
    const line = JSON.stringify(value) + '\n';
    outputBytes += encoder.encode(line).byteLength;
    if (outputBytes > maxBytes) tooLarge();
    output.push(line);
  };
  write(manifest);
  for (const record of records) {
    let value,
      parsed = true;
    try {
      value = JSON.parse(record.raw);
    } catch {
      parsed = false;
    }
    if (parsed) {
      const pending = [{ value, depth: 0, resource: false }];
      let visited = 0;
      while (pending.length) {
        const current = pending.pop(),
          node = current.value;
        if (!node || typeof node !== 'object') continue;
        if (++visited > 1_000_000 || current.depth > 128) tooLarge();
        const declared = node.assetMimeType ?? node.mimeType;
        if (
          !Array.isArray(node) &&
          typeof node.assetId === 'string' &&
          (current.resource ||
            (typeof declared === 'string' && /^(image\/|audio\/|application\/octet-stream$)/.test(declared)))
        ) {
          const asset = assets.get(node.assetId);
          const key = current.resource ? 'blob' : 'data';
          const expected = current.resource ? 'application/octet-stream' : declared;
          if (!asset || asset.mime !== expected || Object.hasOwn(node, key)) invalid();
          expandedBytes += asset.data.length;
          if (expandedBytes > maxBytes) tooLarge();
          delete node.assetId;
          delete node.assetMimeType;
          node[key] = asset.data;
        }
        for (const [key, child] of Object.entries(node))
          if (child && typeof child === 'object') {
            pending.push({
              value: child,
              depth: current.depth + 1,
              resource: node.type === 'resource' && key === 'resource'
            });
          }
      }
    }
    const converted = {
      source: 'client',
      sessionId: record.sessionId,
      raw: parsed ? JSON.stringify(value) : record.raw,
      rowId: record.rowId,
      agentProfileId: record.agentProfileId
    };
    if (record.source === 'legacy-client') {
      Object.assign(converted, {
        fileName: record.fileName,
        lineNumber: record.lineNumber,
        lineEnding: record.lineEnding,
        ...(record.partial ? { partial: true } : {})
      });
    } else converted.cursor = record.cursor;
    write(converted);
  }
  return output.join('');
}

async function fetchReplay({ fetcher, credential, body, current, path, maxBytes }) {
  const check = () => {
    if (!current()) throw new Error('会話または認証が変わったため、再生履歴の書き出しを中止しました。');
  };
  check();
  const response = await fetcher(path, {
    method: 'POST',
    cache: 'no-store',
    headers: { 'X-Copilot-Local-Token': credential, 'Content-Type': 'application/json' },
    body: JSON.stringify(body)
  });
  if (!current()) await response.body?.cancel().catch(() => {});
  check();
  if (!response.ok) {
    const error = await response.json().catch(() => ({}));
    throw new Error(error.error || `HTTP ${response.status}`);
  }
  if (!/^application\/x-ndjson(?:\s*;|$)/i.test(response.headers.get('content-type') ?? '') || !response.body) {
    await response.body?.cancel().catch(() => {});
    throw new Error('再生履歴の形式を確認できません。');
  }
  const reader = response.body.getReader(),
    chunks = [];
  let total = 0;
  try {
    while (true) {
      const { value, done } = await reader.read();
      check();
      if (done) break;
      total += value.length;
      if (total > maxBytes) throw new Error('再生履歴の容量上限を超えました。');
      chunks.push(value);
    }
  } catch (error) {
    await reader.cancel().catch(() => {});
    throw error;
  } finally {
    reader.releaseLock();
  }
  return new Blob(chunks, { type: 'application/x-ndjson;charset=utf-8' });
}

export function fetchAgentReplay({ fetcher = fetch, credential, target, current }) {
  return fetchReplay({
    fetcher,
    credential,
    body: { target },
    current,
    path: '/api/history/export-agent-replay',
    maxBytes: 65 * 1024 * 1024
  });
}

export function fetchSavedReplay({ fetcher = fetch, credential, identity, snapshotId, current }) {
  return fetchReplay({
    fetcher,
    credential,
    body: { ...identity, snapshotId },
    current,
    path: '/api/history/export-saved-replay',
    maxBytes: 66 * 1024 * 1024
  });
}

// Downloads exactly one stored record, not its referenced images or an entire
// history. Enforce the server limit and length before making a saveable blob.
export async function fetchRawHistoryRecord({ fetcher = fetch, credential, active, cursor, current }) {
  const identity = historyIdentity(active),
    maxBytes = 64 * 1024 * 1024;
  if (typeof credential !== 'string' || !credential || !validCursor(cursor) || typeof current !== 'function') {
    throw new Error('履歴の対象または位置を確認できません。');
  }
  const check = () => {
    if (!current()) throw new Error('会話または認証が変わったため書き出しを中止しました。');
  };
  check();
  const response = await fetcher('/api/history/export-record', {
    method: 'POST',
    cache: 'no-store',
    headers: { 'X-Copilot-Local-Token': credential, 'Content-Type': 'application/json' },
    body: JSON.stringify({ ...identity, cursor: { source: cursor.source, position: cursor.position } })
  });
  if (!current()) await response.body?.cancel().catch(() => {});
  check();
  if (!response.ok) {
    const error = await response.json().catch(() => ({}));
    throw new Error(error.error || `HTTP ${response.status}`);
  }
  const length = response.headers.get('content-length');
  if (
    response.headers.get('content-type') !== 'application/octet-stream' ||
    !response.body ||
    !/^(0|[1-9]\d*)$/.test(length ?? '') ||
    !Number.isSafeInteger(Number(length)) ||
    Number(length) > maxBytes
  ) {
    await response.body?.cancel().catch(() => {});
    throw new Error('記録の形式または容量を確認できません。');
  }
  const expected = Number(length),
    reader = response.body.getReader(),
    chunks = [];
  let total = 0;
  try {
    while (true) {
      const { value, done } = await reader.read();
      check();
      if (done) break;
      total += value.length;
      if (total > expected || total > maxBytes) throw new Error('記録の容量を確認できません。');
      chunks.push(value);
    }
    if (total !== expected) throw new Error('記録の容量を確認できません。');
    check();
  } catch (error) {
    await reader.cancel().catch(() => {});
    throw error;
  } finally {
    reader.releaseLock();
  }
  return new Blob(chunks, { type: 'application/octet-stream' });
}

export function downloadRawHistoryRecord(document, blob) {
  const uri = URL.createObjectURL(blob),
    link = document.createElement('a');
  link.href = uri;
  link.download = 'acp-local-ide-record.bin';
  document.body.append(link);
  try {
    link.click();
  } finally {
    link.remove();
    setTimeout(() => URL.revokeObjectURL(uri), 10000);
  }
}
