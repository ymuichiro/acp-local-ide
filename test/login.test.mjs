import assert from 'node:assert/strict';
import test from 'node:test';
import { requestApi } from '../public/login.mjs';

test('API requests stay on the exact HTTPS origin and omit ambient credentials', async () => {
  const origin = 'https://127.0.0.1:4317';
  const calls = [];
  const fetcher = async (...args) => calls.push(args);
  const page = { origin, protocol: 'https:' };
  await requestApi(
    '/api/health',
    {
      credentials: 'include',
      mode: 'cors',
      redirect: 'follow',
      headers: { 'X-Copilot-Local-Token': 'test-session' }
    },
    page,
    fetcher
  );
  assert.deepEqual(calls, [
    [
      `${origin}/api/health`,
      {
        credentials: 'omit',
        mode: 'same-origin',
        redirect: 'error',
        cache: 'no-store',
        referrerPolicy: 'same-origin',
        headers: { 'X-Copilot-Local-Token': 'test-session' }
      }
    ]
  ]);
  for (const invalid of [
    'https://127.0.0.1:4318/api/health',
    '//example.invalid/api/health',
    '/api/../health',
    '/api/health#fragment'
  ])
    assert.throws(() => requestApi(invalid, {}, page, fetcher));
  assert.throws(() => requestApi('/api/health', {}, { origin: 'http://127.0.0.1:4317', protocol: 'http:' }, fetcher));
  assert.equal(calls.length, 1);
});
