import test from 'node:test';
import assert from 'node:assert/strict';
import {
  historyIdentity,
  historyUrl,
  historyImageUrl,
  initialSavedHistory,
  prependSavedHistory,
  timelineFromRecords,
  markdownFromRustExport,
  legacyJsonlFromRustExport,
  fetchAgentReplay,
  fetchRawHistoryRecord,
  validateHistoryPage,
  validateHistoryTarget,
  prepareRustHistory,
  sameActive,
  validatePermissions,
  permissionActions,
  permissionSummary,
  permissionDetailsJson,
  recordTargetsActive,
  validateLiveCursor,
  validateStateCursor,
  rustStateNeedsHistory,
  appendRustLiveRecord
} from '../public/history.mjs';

const row = (source, position, payload, extra = {}) => ({ cursor: { source, position }, payload, ...extra });
const chunk = (seq, text) => ({
  type: 'update',
  bootId: 'b',
  seq,
  turn: 1,
  data: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text } }
});

test('Markdown export uses the complete scoped JSONL snapshot and rejects uncertain records', () => {
  const target = { rowId: 1, agentProfileId: 'p', agentSessionId: 's' };
  const manifest = {
    source: 'manifest',
    format: 'acp-local-ide-rust-history',
    schemaVersion: 2,
    sessions: [
      { id: 1, agentProfileId: 'p', agentSessionId: 's', workspace: '/work', metadata: { alias: 'My session' } }
    ]
  };
  const identity = { rowId: 1, agentProfileId: 'p', sessionId: 's' };
  const legacy = { source: 'legacy-client', ...identity, raw: JSON.stringify({ type: 'user', data: { text: 'old' } }) };
  const event = { source: 'client', ...identity, cursor: 3, raw: JSON.stringify(chunk(1, 'answer')) };
  const media = { source: 'media', assetId: 'test', data: 'image-bytes' };
  const encode = (lines) => lines.map(JSON.stringify).join('\n') + '\n';
  const markdown = markdownFromRustExport(encode([manifest, legacy, event, media]), target);
  assert.match(markdown, /# My session/);
  assert.match(markdown, /old/);
  assert.match(markdown, /answer/);
  assert.doesNotMatch(markdown, /image-bytes/);
  for (const lines of [
    [{ ...manifest, schemaVersion: 1 }, event],
    [{ ...manifest, format: 'other' }, event],
    [{ ...manifest, format: undefined }, event],
    [{ ...manifest, sessions: [{ ...manifest.sessions[0], agentProfileId: 'wrong' }] }, event],
    [manifest, { ...event, rowId: 2 }],
    [manifest, { ...legacy, raw: undefined, rawBase64: '/w==' }],
    [manifest, { ...event, raw: '{invalid' }],
    [manifest, { ...event, raw: JSON.stringify({ type: 'history_snapshot', data: { items: 'invalid' } }) }],
    [manifest, event, event],
    [manifest, media, event]
  ])
    assert.throws(() => markdownFromRustExport(encode(lines), target), /Markdown/);
  assert.throws(() => markdownFromRustExport(encode([manifest, event]).slice(0, -1), target), /Markdown/);
  assert.throws(
    () =>
      markdownFromRustExport(
        encode([manifest, ...Array.from({ length: 5001 }, (_, i) => ({ ...event, cursor: i + 1 }))]),
        target
      ),
    /5000/
  );
});

test('Node-compatible export retains malformed and partial legacy lines and expands recognized images', () => {
  const target = { rowId: 1, agentProfileId: 'p', agentSessionId: 's' };
  const id = 'a'.repeat(64) + '.png';
  const manifest = {
    source: 'manifest',
    format: 'acp-local-ide-rust-history',
    schemaVersion: 2,
    exportedAt: '2026-11-04T00:00:00Z',
    sessions: [
      {
        id: 1,
        agentProfileId: 'p',
        agentKind: 'copilot',
        agentExecutable: '/cli',
        agentSessionId: 's',
        workspace: '/work',
        metadata: { alias: '名称' }
      }
    ]
  };
  const identity = { rowId: 1, agentProfileId: 'p', sessionId: 's' };
  const old = {
    source: 'legacy-client',
    ...identity,
    fileName: 's.jsonl',
    lineNumber: 1,
    partial: false,
    lineEnding: 'lf',
    raw: JSON.stringify({ type: 'user', data: { images: [{ assetId: id, mimeType: 'image/png' }] } })
  };
  const partial = { ...old, lineNumber: 2, partial: true, lineEnding: 'none', raw: '{"unfinished":' };
  const event = { source: 'client', ...identity, cursor: 10, raw: JSON.stringify(chunk(1, '日本語')) };
  const media = { source: 'media', assetId: id, mimeType: 'image/png', encoding: 'base64', data: 'AQID' };
  const encode = (lines) => lines.map(JSON.stringify).join('\n') + '\n';
  const result = legacyJsonlFromRustExport(encode([manifest, old, partial, event, media]), target)
    .trimEnd()
    .split('\n')
    .map(JSON.parse);
  assert.equal(result[0].schemaVersion, 1);
  assert.equal(result[0].sessions[0].sessionId, 's');
  assert.equal(result[0].sessions[0].cwd, '/work');
  assert.equal(result[0].sessions[0].acpLocalExport.agentProfileId, 'p');
  assert.deepEqual(JSON.parse(result[1].raw).data.images, [{ mimeType: 'image/png', data: 'AQID' }]);
  assert.equal(result[1].source, 'client');
  assert.equal(result[2].raw, partial.raw);
  assert.equal(result[2].partial, true);
  assert.equal(result[2].lineEnding, 'none');
  assert.deepEqual(JSON.parse(result[3].raw), chunk(1, '日本語'));
  assert.equal(result.length, 4); // Media was expanded, not left as an unsupported record.

  const unassociated = { ...old, rowId: null, agentProfileId: null, sessionId: null, fileName: 'orphan.jsonl' };
  const all = legacyJsonlFromRustExport(encode([manifest, unassociated, media]))
    .trimEnd()
    .split('\n')
    .map(JSON.parse);
  assert.equal(all[1].sessionId, null);
  assert.equal(all[1].fileName, 'orphan.jsonl');
  assert.throws(() => legacyJsonlFromRustExport(encode([manifest, unassociated, media]), target), /旧形式/);
});

test('Node-compatible export refuses ambiguous identities, unknown images and records it cannot preserve', () => {
  const target = { rowId: 1, agentProfileId: 'p', agentSessionId: 's' },
    id = 'b'.repeat(64) + '.png';
  const session = {
    id: 1,
    agentProfileId: 'p',
    agentKind: 'copilot',
    agentExecutable: '/cli',
    agentSessionId: 's',
    workspace: '/work',
    metadata: {}
  };
  const manifest = {
    source: 'manifest',
    format: 'acp-local-ide-rust-history',
    schemaVersion: 2,
    exportedAt: '2026-11-04T00:00:00Z',
    sessions: [session]
  };
  const event = {
    source: 'client',
    rowId: 1,
    agentProfileId: 'p',
    sessionId: 's',
    cursor: 1,
    raw: JSON.stringify({ image: { assetId: id, mimeType: 'image/png' } })
  };
  const media = { source: 'media', assetId: id, mimeType: 'image/png', encoding: 'base64', data: 'AQID' };
  const encode = (lines) => lines.map(JSON.stringify).join('\n') + '\n';
  const legacy = {
    source: 'legacy-client',
    rowId: 1,
    agentProfileId: 'p',
    sessionId: 's',
    fileName: 's.jsonl',
    lineNumber: 1,
    partial: false,
    lineEnding: 'lf',
    raw: '{}'
  };
  const invalid = [
    [{ ...manifest, sessions: [session, { ...session, id: 2, agentProfileId: 'other' }] }, event, media],
    [manifest, { ...event, agentProfileId: 'wrong' }, media],
    [manifest, { ...event, raw: undefined, rawBase64: '/w==' }, media],
    [manifest, event],
    [manifest, event, { ...media, mimeType: 'image/jpeg' }],
    [manifest, event, { ...media, data: 'invalid=' }],
    [manifest, event, event, media],
    [manifest, media, event],
    [manifest, legacy, legacy],
    [manifest, { ...legacy, partial: true, lineEnding: 'none' }, { ...legacy, lineNumber: 2 }]
  ];
  for (const rows of invalid) assert.throws(() => legacyJsonlFromRustExport(encode(rows), target), /旧形式/);
  assert.throws(() => legacyJsonlFromRustExport(encode([manifest, event, media]).slice(0, -1), target), /旧形式/);
  assert.throws(() => legacyJsonlFromRustExport(encode([manifest, event, media]), { ...target, rowId: 2 }), /旧形式/);
  let nested = {};
  for (let depth = 0; depth < 130; depth++) nested = { child: nested };
  assert.throws(
    () => legacyJsonlFromRustExport(encode([manifest, { ...event, raw: JSON.stringify(nested) }]), target),
    /上限/
  );
});

test('agent replay download authenticates the exact target and cancels a stale response', async () => {
  const target = { sessionId: 's', epoch: 'e' },
    credential = 'synthetic';
  let request;
  const fetcher = async (url, options) => {
    request = { url, options };
    return new Response('{"source":"manifest"}\n', {
      headers: { 'Content-Type': 'application/x-ndjson; charset=utf-8' }
    });
  };
  const blob = await fetchAgentReplay({ fetcher, credential, target, current: () => true });
  assert.equal(await blob.text(), '{"source":"manifest"}\n');
  assert.equal(request.url, '/api/history/export-agent-replay');
  assert.equal(request.options.headers['X-Copilot-Local-Token'], credential);
  assert.deepEqual(JSON.parse(request.options.body), { target });
  await assert.rejects(
    fetchAgentReplay({ fetcher: async () => new Response('wrong type'), credential, target, current: () => true }),
    /形式/
  );
  await assert.rejects(
    fetchAgentReplay({
      fetcher: async () => new Response('{"error":"unavailable"}', { status: 404 }),
      credential,
      target,
      current: () => true
    }),
    /unavailable/
  );
  let current = true,
    cancelled = false;
  const stale = async () => {
    current = false;
    return new Response(
      new ReadableStream({
        cancel() {
          cancelled = true;
        }
      }),
      { headers: { 'Content-Type': 'application/x-ndjson' } }
    );
  };
  await assert.rejects(fetchAgentReplay({ fetcher: stale, credential, target, current: () => current }), /変わった/);
  assert.equal(cancelled, true);
});

test('raw record download preserves bytes and rejects stale or incomplete responses', async () => {
  const active = { rowId: 1, agentProfileId: 'p', sessionId: 's' };
  const cursor = { source: 'legacy', position: 4 },
    credential = 'synthetic';
  const bytes = new Uint8Array([0xff, 0, 0x0a]);
  let request;
  const fetcher = async (url, options) => {
    request = { url, options };
    return new Response(bytes, { headers: { 'Content-Type': 'application/octet-stream', 'Content-Length': '3' } });
  };
  const blob = await fetchRawHistoryRecord({ fetcher, credential, active, cursor, current: () => true });
  assert.deepEqual(new Uint8Array(await blob.arrayBuffer()), bytes);
  assert.equal(request.url, '/api/history/export-record');
  assert.equal(request.options.headers['X-Copilot-Local-Token'], credential);
  assert.deepEqual(JSON.parse(request.options.body), { rowId: 1, agentProfileId: 'p', agentSessionId: 's', cursor });
  await assert.rejects(
    fetchRawHistoryRecord({
      fetcher,
      credential,
      active,
      cursor: { source: 'other', position: 4 },
      current: () => true
    }),
    /位置/
  );
  for (const headers of [
    { 'Content-Type': 'text/plain', 'Content-Length': '3' },
    { 'Content-Type': 'application/octet-stream' },
    { 'Content-Type': 'application/octet-stream', 'Content-Length': '67108865' },
    { 'Content-Type': 'application/octet-stream', 'Content-Length': '4' },
    { 'Content-Type': 'application/octet-stream', 'Content-Length': '2' }
  ])
    await assert.rejects(
      fetchRawHistoryRecord({
        fetcher: async () => new Response(bytes, { headers }),
        credential,
        active,
        cursor,
        current: () => true
      }),
      /形式|容量/
    );
  let isCurrent = true,
    cancelled = false;
  const stale = async () => {
    isCurrent = false;
    return new Response(
      new ReadableStream({
        cancel() {
          cancelled = true;
        }
      }),
      { headers: { 'Content-Type': 'application/octet-stream', 'Content-Length': '3' } }
    );
  };
  await assert.rejects(
    fetchRawHistoryRecord({ fetcher: stale, credential, active, cursor, current: () => isCurrent }),
    /変わった/
  );
  assert.equal(cancelled, true);
});

test('permission lists reject ambiguous choices and unscoped targets', () => {
  const active = { rowId: 1, agentProfileId: 'p', sessionId: 's', epoch: 'e' };
  const permission = {
    ...active,
    id: 'request',
    choices: [
      { kind: 'allow_once', optionId: 'allow' },
      { kind: 'reject_once', optionId: 'reject' }
    ]
  };
  assert.deepEqual(validatePermissions([permission], active), [
    {
      permission,
      target: { sessionId: 's', epoch: 'e' }
    }
  ]);
  for (const invalid of [
    null,
    [permission, permission],
    [{ ...permission, rowId: 2 }],
    [{ ...permission, choices: null }],
    [{ ...permission, choices: [] }],
    [{ ...permission, choices: [{ kind: 'allow_always', optionId: 'always' }] }],
    [{ ...permission, choices: [{ kind: 'allow_once', optionId: '' }] }],
    [
      {
        ...permission,
        choices: [
          { kind: 'allow_once', optionId: 'same' },
          { kind: 'reject_once', optionId: 'same' }
        ]
      }
    ]
  ])
    assert.throws(() => validatePermissions(invalid, active), /承認要求の対象/);
  const unscoped = { sessionId: 's', epoch: 'e' };
  assert.throws(
    () => validatePermissions([{ ...unscoped, id: 'request', choices: permission.choices }], unscoped),
    /承認要求の対象/
  );
});

test('permission actions preserve offered rejection separately from cancellation', () => {
  const choices = [
    { kind: 'allow_once', optionId: 'allow', name: 'Allow this action' },
    { kind: 'reject_once', optionId: 'reject', name: 'Reject this action' }
  ];
  assert.deepEqual(permissionActions(choices), [
    { kind: 'cancel', optionId: null, label: 'キャンセル' },
    { kind: 'allow_once', optionId: 'allow', label: '今回のみ許可（提示された名称: Allow this action）' },
    { kind: 'reject_once', optionId: 'reject', label: '拒否（提示された名称: Reject this action）' }
  ]);
  assert.deepEqual(permissionActions([]), [{ kind: 'cancel', optionId: null, label: 'キャンセル' }]);
  assert.deepEqual(
    permissionActions([
      { kind: 'allow_once', optionId: 'allow', name: 'Allow once' },
      { kind: 'reject_once', optionId: 'reject', name: 'Reject' }
    ]).map(({ label }) => label),
    ['キャンセル', '今回のみ許可', '拒否']
  );
  assert.match(
    permissionActions([
      { kind: 'allow_once', optionId: 'first', name: 'Allow once' },
      { kind: 'allow_once', optionId: 'second', name: 'Allow selected file' }
    ])[1].label,
    /Allow once/
  );
  const spoofed = permissionActions([{ kind: 'allow_once', optionId: 'a', name: '拒否\u202e\n' }])[1];
  assert.equal(spoofed.label, '今回のみ許可（提示された名称: 拒否\\u202e\\n）');
});

test('permission summary shows supplied fields without hiding the full untrusted details', () => {
  const command = 'printf "<img src=x>"\u202e';
  const call = {
    kind: 'execute',
    rawInput: { command, path: '/tmp/対象', url: 'https://example.test/' },
    locations: [{ path: '/tmp/other' }],
    extra: { mustRemainVisible: true }
  };
  const summary = permissionSummary(call);
  assert.deepEqual(
    summary.map((row) => row.label),
    ['操作の種類', '提示されたコマンド', '提示されたパス', '提示された場所', '提示された接続先']
  );
  assert.equal(summary[0].value, 'コマンド実行');
  assert.equal(summary[1].value, 'printf "<img src=x>"\\u202e');
  assert.equal(summary[2].value, '/tmp/対象');
  const details = permissionDetailsJson(call);
  assert.match(details, /mustRemainVisible/);
  assert.match(details, /\\u202e/);
  assert.equal(details.includes('\u202e'), false);
  assert.equal(call.rawInput.command, command);
});

test('permission summary marks unknown and truncated data without inferring safety', () => {
  assert.deepEqual(permissionSummary({ kind: '__proto__', rawInput: {} }), [
    { label: '操作の種類', value: '不明' },
    { label: '操作対象', value: '不明。全詳細を確認してください。' }
  ]);
  const long = 'x'.repeat(5000);
  const summary = permissionSummary({ kind: 'edit', rawInput: { command: long, paths: Array(100).fill('/tmp/file') } });
  assert.ok(summary.some((row) => row.label === '表示' && row.value.includes('省略')));
  assert.ok(summary.find((row) => row.label === '提示されたコマンド').value.includes('全詳細を確認'));
  assert.ok(summary.length <= 22);
  assert.ok(permissionDetailsJson({ rawInput: { command: long } }).includes(long));
});

test('live records and active changes distinguish row, profile, session and epoch', () => {
  const active = { rowId: 1, agentProfileId: 'profile-1', sessionId: 'shared-id', epoch: 'epoch-1' };
  assert.equal(sameActive(null, null), true);
  assert.equal(recordTargetsActive(active, active), true);
  for (const other of [
    { ...active, rowId: 2 },
    { ...active, agentProfileId: 'profile-2' },
    { ...active, sessionId: 'other' },
    { ...active, epoch: 'epoch-2' }
  ]) {
    assert.equal(sameActive(active, other), false);
    assert.equal(recordTargetsActive(other, active), false);
  }
  assert.equal(recordTargetsActive(active, null), false);
  for (const invalid of [
    {},
    { ...active, rowId: 0 },
    { ...active, agentProfileId: ' ' },
    { ...active, agentProfileId: undefined },
    { ...active, epoch: '' },
    { ...active, sessionId: null }
  ]) {
    assert.throws(() => recordTargetsActive(invalid, active), /通知の対象/);
  }
});

test('live records advance beyond the last loaded cursor without duplication', () => {
  const live = { source: 'event', position: 8 };
  validateLiveCursor(live, null);
  validateLiveCursor(live, { source: 'legacy', position: 100 });
  validateLiveCursor(live, { source: 'event', position: 7 });
  for (const previous of [
    { source: 'event', position: 8 },
    { source: 'event', position: 9 },
    { source: 'event', position: 0 }
  ]) {
    assert.throws(() => validateLiveCursor(live, previous), /通知の順序/);
  }
  for (const cursor of [null, { source: 'legacy', position: 9 }, { source: 'event', position: 0 }]) {
    assert.throws(() => validateLiveCursor(cursor, null), /通知の順序/);
  }
});

test('same-session state watermark must match the last displayed history record', () => {
  validateStateCursor(null, null);
  for (const source of ['legacy', 'event']) {
    validateStateCursor({ source, position: 2 }, { source, position: 2 });
  }
  for (const [cursor, last] of [
    [null, { source: 'event', position: 1 }],
    [{ source: 'event', position: 1 }, null],
    [
      { source: 'event', position: 2 },
      { source: 'event', position: 1 }
    ],
    [
      { source: 'event', position: 1 },
      { source: 'event', position: 2 }
    ],
    [
      { source: 'event', position: 1 },
      { source: 'legacy', position: 1 }
    ],
    [undefined, null]
  ])
    assert.throws(() => validateStateCursor(cursor, last), /水位が一致しない/);
});

test('history URL keeps the row, exclusive cursor and inclusive watermark distinct', () => {
  const active = { rowId: 42, agentProfileId: 'p&1', sessionId: 's+1' };
  assert.deepEqual(historyIdentity(active), { rowId: 42, agentProfileId: 'p&1', agentSessionId: 's+1' });
  const url = new URL(
    historyUrl(active, { source: 'legacy', position: 7 }, { source: 'event', position: 15 }),
    'http://local'
  );
  assert.equal(url.pathname, '/api/history');
  assert.deepEqual(Object.fromEntries(url.searchParams), {
    rowId: '42',
    agentProfileId: 'p&1',
    agentSessionId: 's+1',
    limit: '100',
    beforeSource: 'legacy',
    beforePosition: '7',
    throughSource: 'event',
    throughPosition: '15'
  });
  assert.deepEqual(
    Object.fromEntries(new URL(historyUrl({ ...active, rowId: 3 }, null, null), 'http://local').searchParams),
    { rowId: '3', agentProfileId: 'p&1', agentSessionId: 's+1', limit: '100' }
  );
});

test('history image URLs retain the complete target and reject invalid image references', () => {
  const target = { rowId: 42, agentProfileId: 'p&1', sessionId: 's+1' };
  const hash = 'a'.repeat(64);
  const asset = { assetId: `${hash}.png`, mimeType: 'image/png' };
  const legacy = {
    mimeType: 'image/jpeg',
    legacyImage: { position: 3, pointer: '/data/images/0~1x', contentHash: hash }
  };
  const assetUrl = new URL(historyImageUrl(target, asset), 'http://local');
  assert.equal(assetUrl.pathname, '/api/media');
  assert.deepEqual(Object.fromEntries(assetUrl.searchParams), {
    rowId: '42',
    agentProfileId: 'p&1',
    agentSessionId: 's+1',
    id: asset.assetId
  });
  const legacyUrl = new URL(historyImageUrl(target, legacy), 'http://local');
  assert.equal(legacyUrl.pathname, '/api/media/legacy');
  assert.deepEqual(Object.fromEntries(legacyUrl.searchParams), {
    rowId: '42',
    agentProfileId: 'p&1',
    agentSessionId: 's+1',
    position: '3',
    pointer: '/data/images/0~1x',
    contentHash: hash
  });
  for (const image of [
    null,
    {},
    { ...asset, mimeType: 'image/svg+xml' },
    { ...asset, assetId: `${hash.toUpperCase()}.png` },
    { ...asset, assetId: `${hash}.svg` },
    { ...legacy, legacyImage: { ...legacy.legacyImage, position: 0 } },
    { ...legacy, legacyImage: { ...legacy.legacyImage, pointer: 'data' } },
    { ...legacy, legacyImage: { ...legacy.legacyImage, pointer: `/${'x'.repeat(2048)}` } },
    { ...legacy, legacyImage: { ...legacy.legacyImage, contentHash: 'bad' } }
  ])
    assert.throws(() => historyImageUrl(target, image), /画像を確認/);
  assert.throws(() => historyImageUrl({ ...target, rowId: 0 }, asset), /対象または位置/);
});

test('history targets must retain a safe row ID and an explicit valid watermark', () => {
  validateHistoryTarget(null);
  const active = { rowId: 1, agentProfileId: 'p', sessionId: 's', epoch: 'epoch' };
  validateHistoryTarget({ ...active, latestCursor: null });
  validateHistoryTarget({ ...active, latestCursor: { source: 'legacy', position: 2 } });
  for (const invalid of [
    undefined,
    {},
    { rowId: 1 },
    { rowId: 0, latestCursor: null },
    { rowId: Number.MAX_SAFE_INTEGER + 1, latestCursor: null },
    { ...active, epoch: undefined, latestCursor: null },
    { ...active, epoch: ' ', latestCursor: null },
    { ...active, latestCursor: { source: 'event', position: 0 } },
    { ...active, latestCursor: { source: 'unknown', position: 1 } }
  ])
    assert.throws(() => validateHistoryTarget(invalid), /対象または位置/);
  for (const invalid of [
    { ...active, agentProfileId: '' },
    { ...active, sessionId: ' ' }
  ]) {
    assert.throws(() => validateHistoryTarget({ ...invalid, latestCursor: null }), /対象または位置/);
    assert.throws(() => historyIdentity(invalid), /対象または位置/);
  }
});

test('Rust snapshot history requires the exact watermark and drops replaced streams', async () => {
  const cursor = { source: 'event', position: 5 };
  const snapshot = { active: { rowId: 7, agentProfileId: 'p', sessionId: 's', epoch: 'e', latestCursor: cursor } };
  const record = row('event', 5, chunk(5, 'saved'));
  const history = await prepareRustHistory(
    snapshot,
    async (id, through) => {
      assert.equal(id, 7);
      assert.deepEqual(through, cursor);
      return { records: [record], nextBefore: null };
    },
    () => true
  );
  assert.deepEqual(history, { records: [record], before: null, through: cursor });
  await assert.rejects(
    prepareRustHistory(
      snapshot,
      async () => ({ records: [], nextBefore: null }),
      () => true
    ),
    /履歴の応答または順序/
  );
  assert.throws(
    () =>
      prepareRustHistory(
        { active: { ...snapshot.active, epoch: '' } },
        async () => assert.fail('invalid target must not be loaded'),
        () => true
      ),
    /対象または位置/
  );
  let resolve,
    current = true;
  const pending = prepareRustHistory(
    snapshot,
    () =>
      new Promise((done) => {
        resolve = done;
      }),
    () => current
  );
  current = false;
  resolve({ records: [], nextBefore: null });
  assert.equal(await pending, null);
  assert.deepEqual(
    await prepareRustHistory(
      { active: null },
      async () => assert.fail('no target'),
      () => true
    ),
    { records: [], before: null, through: null }
  );
});

test('Rust state and live records keep history tied to the complete target and cursor', () => {
  const active = { rowId: 7, agentProfileId: 'p', sessionId: 's', epoch: 'e', latestCursor: null };
  const records = [];
  assert.equal(rustStateNeedsHistory(null, active, records), true);
  assert.equal(rustStateNeedsHistory(active, { ...active }, records), false);
  const event = { ...active, cursor: { source: 'event', position: 3 }, type: 'user', data: { text: 'saved' } };
  assert.equal(appendRustLiveRecord(records, { ...event, rowId: 8 }, active), false);
  assert.equal(records.length, 0);
  assert.equal(appendRustLiveRecord(records, event, active), true);
  assert.equal(records[0].payload, event);
  assert.throws(() => appendRustLiveRecord(records, event, active), /通知の順序/);
  assert.throws(() => rustStateNeedsHistory(active, active, records), /水位が一致しない/);
  assert.equal(rustStateNeedsHistory(active, { ...active, latestCursor: event.cursor }, records), false);
  assert.equal(rustStateNeedsHistory(active, { ...active, epoch: 'next' }, records), true);
  assert.equal(rustStateNeedsHistory(active, null, records), true);
  assert.throws(
    () =>
      appendRustLiveRecord(
        Array(5000).fill(records[0]),
        { ...event, cursor: { source: 'event', position: 4 } },
        active
      ),
    /大きいため/
  );
});

test('history pages reject missing, reordered, repeated or out-of-bound records', () => {
  const legacy = { source: 'legacy', position: 3 },
    event = { source: 'event', position: 9 };
  const page = { records: [row('legacy', 3, {}), row('event', 9, {})], nextBefore: legacy };
  assert.equal(validateHistoryPage(page, { through: event, requireThrough: true }), page);
  assert.equal(
    validateHistoryPage({ records: [row('legacy', 1, {})], nextBefore: null }, { before: legacy, through: event })
      .records.length,
    1
  );
  const badPages = [
    null,
    {},
    { records: [], nextBefore: legacy },
    { records: [row('event', 9, {}), row('legacy', 3, {})], nextBefore: null },
    { records: [row('event', 9, {}), row('event', 9, {})], nextBefore: null },
    { records: [row('event', 10, {})], nextBefore: null },
    { records: [row('legacy', 3, {})], nextBefore: event },
    { records: [row('event', Number.MAX_SAFE_INTEGER + 1, {})], nextBefore: null },
    { records: [row('legacy', 3, {})], nextBefore: null }
  ];
  for (const value of badPages)
    assert.throws(() => validateHistoryPage(value, { through: event, requireThrough: true }), /履歴の応答または順序/);
  assert.throws(() => validateHistoryPage(page, { before: event }), /履歴の応答または順序/);
});

test('saved history fixes its initial watermark and rejects duplicate or excessive older pages', () => {
  const newer = [row('legacy', 7, chunk(1, 'new ')), row('event', 2, chunk(2, 'tail'))];
  const initial = initialSavedHistory({ records: newer, nextBefore: newer[0].cursor });
  assert.deepEqual(initial.through, { source: 'event', position: 2 });
  const older = row('legacy', 3, chunk(0, 'old '));
  const combined = prependSavedHistory(initial, { records: [older], nextBefore: null });
  assert.deepEqual(combined.records, [older, ...newer]);
  assert.deepEqual(combined.through, initial.through);
  assert.equal(combined.before, null);
  assert.equal(initial.records.length, 2);
  assert.throws(() => prependSavedHistory(initial, { records: [newer[0]], nextBefore: null }), /履歴の応答または順序/);
  assert.throws(() => prependSavedHistory(combined, { records: [], nextBefore: null }), /履歴の続き/);
  assert.throws(
    () =>
      prependSavedHistory({ ...initial, records: Array(5000).fill(newer[0]) }, { records: [older], nextBefore: null }),
    /5000 件/
  );
  assert.deepEqual(initialSavedHistory({ records: [], nextBefore: null }), {
    records: [],
    before: null,
    through: null
  });
});

test('adjacent pages are reduced in order, including messages spanning their boundary', () => {
  const older = [row('legacy', 1, chunk(1, 'old '))];
  const newer = [
    row('event', 2, chunk(2, 'new')),
    row('event', 3, { type: 'user', bootId: 'b', seq: 3, turn: 2, data: { text: 'next' } })
  ];
  const items = timelineFromRecords([...older, ...newer]);
  assert.deepEqual(
    items.map(({ kind, text }) => ({ kind, text })),
    [
      { kind: 'assistant', text: 'old new' },
      { kind: 'user', text: 'next' }
    ]
  );
});

test('unreadable, oversized and invalid snapshots remain visible without losing other records', () => {
  const items = timelineFromRecords([
    row('legacy', 1, null, { invalidLegacyLine: true }),
    row('legacy', 2, null, { omittedBytes: 12345 }),
    row('event', 3, { type: 'history_snapshot', data: {} }),
    row('event', 4, chunk(4, 'after'))
  ]);
  assert.deepEqual(
    items.map((item) => item.id),
    ['notice-legacy-1', 'notice-legacy-2', 'notice-event-3', 'assistant-b-4']
  );
  assert.match(items[0].text, /読み取れない旧履歴/);
  assert.match(items[1].text, /12345 bytes/);
  assert.deepEqual(items[0].rawRecordCursor, { source: 'legacy', position: 1 });
  assert.deepEqual(items[1].rawRecordCursor, { source: 'legacy', position: 2 });
  assert.deepEqual(items[2].rawRecordCursor, { source: 'event', position: 3 });
  assert.match(items[2].text, /表示できない履歴/);
  assert.equal(items[3].text, 'after');
});

test('valid history snapshots replace preceding timeline as in the shared model', () => {
  const items = timelineFromRecords([
    row('legacy', 1, chunk(1, 'superseded')),
    row('legacy', 2, {
      type: 'history_snapshot',
      data: { items: [{ id: 'snapshot', kind: 'assistant', text: 'saved' }] }
    }),
    row('event', 3, { type: 'user', seq: 3, data: { text: 'later' } })
  ]);
  assert.deepEqual(
    items.map((item) => item.text),
    ['saved', 'later']
  );
});

test('unknown snapshot kinds become an exportable notice without hiding later history', () => {
  const records = [
    row('legacy', 1, chunk(1, 'before')),
    row('legacy', 2, {
      type: 'history_snapshot',
      data: { items: [{ id: 'hostile', kind: 'auth message', text: 'fake' }] }
    }),
    row('event', 3, chunk(3, 'after'))
  ];
  const items = timelineFromRecords(records);
  assert.deepEqual(
    items.map((item) => item.kind),
    ['assistant', 'notice', 'assistant']
  );
  assert.deepEqual(items[1].rawRecordCursor, { source: 'legacy', position: 2 });
  assert.equal(items[2].text, 'after');
  assert.throws(() => timelineFromRecords(records, { strict: true }), /Markdown/);
});

test('malformed legacy payloads and snapshots are visible without replacing valid history', () => {
  const items = timelineFromRecords([
    row('legacy', 1, chunk(1, 'kept')),
    row('legacy', 2, null),
    row('legacy', 3, []),
    row('legacy', 4, { type: 'history_snapshot', data: { items: [null] } }),
    row('legacy', 5, { type: 'history_snapshot', data: { items: [{ kind: 'user', images: 'invalid' }] } }),
    row('event', 6, { type: 'user', data: { text: 'bad', images: 'invalid' } }),
    row('event', 7, chunk(7, 'later'))
  ]);
  assert.equal(items[0].text, 'kept');
  assert.deepEqual(
    items.slice(1, 6).map((item) => item.text),
    Array(5).fill('表示できない履歴があります。')
  );
  assert.equal(items[6].text, 'later');
});
