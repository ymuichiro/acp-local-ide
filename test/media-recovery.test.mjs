import test from 'node:test';
import assert from 'node:assert/strict';
import {
  validateUnconfirmedMedia,
  fetchUnconfirmedImage,
  validateMissingMedia,
  restoreMissingImage
} from '../public/media-recovery.mjs';

const id = `${'a'.repeat(64)}.png`;
const valid = { ids: [id], namesTruncated: false, unknownNames: 0, legacyPresent: true };

test('unconfirmed names are bounded, unique and never treated as deletion evidence', () => {
  assert.deepEqual(validateUnconfirmedMedia(valid), valid);
  for (const invalid of [
    { ...valid, ids: [id, id] },
    { ...valid, ids: ['../image.png'] },
    { ...valid, ids: [id.toUpperCase()] },
    { ...valid, unknownNames: 4000 },
    { ...valid, namesTruncated: 'false' },
    { ...valid, legacyPresent: null },
    { ...valid, ids: Array.from({ length: 4001 }, () => id) }
  ])
    assert.throws(() => validateUnconfirmedMedia(invalid));
});

test('explicit recovery sends one authenticated request and returns only bounded complete bytes', async () => {
  let request;
  const result = await fetchUnconfirmedImage({
    id,
    credential: 'test-token',
    current: () => true,
    fetcher: async (url, options) => {
      request = { url, options };
      return new Response(Uint8Array.of(1, 2, 3), {
        headers: {
          'Content-Type': 'application/octet-stream',
          'Content-Length': '3',
          'Content-Disposition': 'attachment; filename="image.bin"'
        }
      });
    }
  });
  assert.equal(request.url, '/api/media/unconfirmed/export');
  assert.equal(request.options.headers['X-Copilot-Local-Token'], 'test-token');
  assert.deepEqual(JSON.parse(request.options.body), { id, confirmation: 'export-unconfirmed-image' });
  assert.deepEqual([...new Uint8Array(await result.arrayBuffer())], [1, 2, 3]);
});

test('recovery rejects stale, partial, oversized and unexpected responses', async () => {
  const headers = {
    'Content-Type': 'application/octet-stream',
    'Content-Length': '3',
    'Content-Disposition': 'attachment'
  };
  const call = (response, current = () => true) =>
    fetchUnconfirmedImage({ id, credential: 'token', current, fetcher: async () => response });
  await assert.rejects(call(new Response(Uint8Array.of(1, 2), { headers })), /途中で終了/);
  await assert.rejects(call(new Response(Uint8Array.of(1, 2, 3, 4), { headers })), /サイズが不正/);
  await assert.rejects(
    call(new Response(Uint8Array.of(1), { headers: { ...headers, 'Content-Length': String(12 * 1024 * 1024 + 1) } })),
    /サイズを確認/
  );
  await assert.rejects(
    call(new Response(Uint8Array.of(1, 2, 3), { headers: { ...headers, 'Content-Type': 'image/png' } })),
    /取得できません/
  );
  await assert.rejects(
    call(new Response(Uint8Array.of(1, 2, 3), { headers: { ...headers, 'Content-Disposition': 'inline' } })),
    /取得できません/
  );
  await assert.rejects(
    call(new Response(Uint8Array.of(1, 2, 3), { headers }), () => false),
    /接続または画像/
  );
  let checks = 0;
  await assert.rejects(
    call(new Response(Uint8Array.of(1, 2, 3), { headers }), () => ++checks < 3),
    /接続が変わった/
  );
  await assert.rejects(
    fetchUnconfirmedImage({ id: '../outside', credential: 'token', current: () => true }),
    /接続または画像/
  );
});

test('missing image names are validated and bounded', () => {
  assert.deepEqual(validateMissingMedia({ ids: [id], truncated: false, legacyScanIncomplete: true }), {
    ids: [id],
    truncated: false,
    legacyScanIncomplete: true
  });
  for (const value of [
    { ids: [id, id], truncated: false, legacyScanIncomplete: false },
    { ids: ['../image.png'], truncated: false, legacyScanIncomplete: false },
    { ids: [id], truncated: 'false', legacyScanIncomplete: false },
    { ids: [id], truncated: false },
    { ids: Array.from({ length: 2001 }, () => id), truncated: true, legacyScanIncomplete: false }
  ])
    assert.throws(() => validateMissingMedia(value));
});

test('missing image restoration uploads one bounded copy with confirmation and authentication', async () => {
  const file = new Blob([Uint8Array.of(1, 2, 3)], { type: 'image/png' });
  let request,
    calls = 0;
  await restoreMissingImage({
    id,
    credential: 'test-token',
    file,
    current: () => true,
    fetcher: async (url, options) => {
      calls++;
      request = { url, options };
      return Response.json({ restored: true });
    }
  });
  assert.equal(calls, 1);
  assert.equal(request.url, '/api/media/missing/restore');
  assert.equal(request.options.body, file);
  assert.deepEqual(request.options.headers, {
    'X-Copilot-Local-Token': 'test-token',
    'X-Acp-Image-Id': id,
    'X-Acp-Image-Confirm': 'restore-missing-image',
    'Content-Type': 'application/octet-stream'
  });
  assert.equal(request.options.signal.aborted, true);
});

test('missing image restoration rejects invalid input and does not retry uncertain outcomes', async () => {
  const file = new Blob(['test']);
  let calls = 0;
  const fail = async () => {
    calls++;
    throw new Error('connection lost');
  };
  const call = (overrides = {}) =>
    restoreMissingImage({ id, credential: 'token', file, current: () => true, fetcher: fail, ...overrides });
  await assert.rejects(call({ file: new Blob([]) }), /不正/);
  await assert.rejects(call({ file: new Blob([new Uint8Array(12 * 1024 * 1024 + 1)]) }), /不正/);
  await assert.rejects(call({ id: '../outside' }), /不正/);
  await assert.rejects(call({ current: () => false }), /不正/);
  assert.equal(calls, 0);
  await assert.rejects(call(), /connection lost/);
  assert.equal(calls, 1);
  await assert.rejects(call({ fetcher: async () => new Response('', { status: 409 }) }), /復旧結果/);
  let current = true;
  await assert.rejects(
    call({
      current: () => current,
      fetcher: async () => {
        current = false;
        return Response.json({ restored: true });
      }
    }),
    /復旧結果/
  );
});
