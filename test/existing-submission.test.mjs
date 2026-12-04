import test from 'node:test';
import assert from 'node:assert/strict';
import { webcrypto } from 'node:crypto';
import {
  readPendingSubmission,
  writePendingSubmission,
  submissionDigest,
  validReferences
} from '../public/submission.mjs';

function storage() {
  let value = null;
  return {
    getItem: () => value,
    setItem: (_key, next) => {
      value = next;
    },
    removeItem: () => {
      value = null;
    }
  };
}

test('pending operations survive reload without storing prompt or image data', async () => {
  const store = storage();
  const text = 'sensitive prompt',
    images = [{ mimeType: 'image/png', data: 'c2VjcmV0' }];
  const digest = await submissionDigest(webcrypto, text, images);
  const record = { version: 1, identity: 'session', epoch: 'epoch', digest, operationId: webcrypto.randomUUID() };
  writePendingSubmission(store, record);
  assert.deepEqual(readPendingSubmission(store), record);
  assert.ok(!store.getItem().includes(text));
  assert.ok(!store.getItem().includes(images[0].data));
  assert.notEqual(await submissionDigest(webcrypto, `${text}x`, images), digest);
  assert.notEqual(await submissionDigest(webcrypto, text, [{ ...images[0], data: 'YQ==' }]), digest);
  assert.notEqual(await submissionDigest(webcrypto, text, [{ ...images[0], mimeType: 'image/jpeg' }]), digest);
  writePendingSubmission(store, null);
  assert.equal(readPendingSubmission(store), null);
});

test('corrupt or unsupported pending records require explicit discard', () => {
  const store = storage();
  for (const value of ['{', 'null', '{}', '{"version":2}']) {
    store.setItem('', value);
    assert.deepEqual(readPendingSubmission(store), { invalid: true });
  }
});

test('reference digests distinguish saved versions without changing older no-reference operations', async () => {
  const ref = { workspaceId: 1, path: 'src/file.txt', version: 'a'.repeat(64) };
  const old = await submissionDigest(webcrypto, 'text', []);
  assert.equal(await submissionDigest(webcrypto, 'text', [], []), old);
  const digest = await submissionDigest(webcrypto, 'text', [], [ref]);
  assert.notEqual(digest, old);
  assert.notEqual(await submissionDigest(webcrypto, 'text', [], [{ ...ref, version: 'b'.repeat(64) }]), digest);
  assert.equal(validReferences([ref]), true);
  for (const refs of [[ref, ref], [{ ...ref, path: '../escape' }], [{ ...ref, version: 'broken' }]]) {
    assert.equal(validReferences(refs), false);
  }
});

test('eight distinct file references are accepted and the ninth is rejected', async () => {
  const references = Array.from({ length: 9 }, (_, index) => ({
    workspaceId: 1,
    path: `src/file-${index}.txt`,
    version: 'a'.repeat(64)
  }));
  const accepted = references.slice(0, 8);
  assert.equal(validReferences(accepted), true);
  assert.equal(validReferences(references), false);
  assert.notEqual(
    await submissionDigest(webcrypto, 'text', [], accepted),
    await submissionDigest(webcrypto, 'text', [], accepted.slice(0, -1))
  );
});
