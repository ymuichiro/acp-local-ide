import test from 'node:test';
import assert from 'node:assert/strict';
import { gitFilePresentation } from '../public/model.mjs';

test('Git review displays the reported change kind and does not invent an unknown kind', () => {
  for (const [kind, status] of Object.entries({
    added: '追加',
    modified: '変更',
    deleted: '削除',
    renamed: '名前変更',
    copied: 'コピー',
    conflict: '競合',
    type_changed: '種類変更'
  })) {
    assert.equal(gitFilePresentation({ path: 'src/file', oldPath: null, kind }).status, status);
  }
  for (const kind of ['future-kind', '__proto__', null]) {
    assert.deepEqual(gitFilePresentation({ path: 'src/file', oldPath: null, kind }), {
      kind: 'unknown',
      status: '不明',
      path: 'src/file'
    });
  }
});

test('Git review labels expose direction controls without altering the requested paths', () => {
  const file = { path: 'src/new\u202efile.txt', oldPath: 'src/old.txt', kind: 'renamed' };
  assert.deepEqual(gitFilePresentation(file), {
    kind: 'renamed',
    status: '名前変更',
    path: 'src/old.txt → src/new\\u202efile.txt'
  });
  assert.equal(file.path, 'src/new\u202efile.txt');
  assert.equal(gitFilePresentation({ path: '', oldPath: null, kind: 'added' }), null);
  assert.equal(gitFilePresentation({ path: 'file', oldPath: 42, kind: 'renamed' }), null);
});
