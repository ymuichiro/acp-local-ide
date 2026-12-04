import test from 'node:test';
import assert from 'node:assert/strict';
import { searchLineOffset } from '../public/file-navigation.mjs';

const version = 'a'.repeat(64);
const other = 'b'.repeat(64);
const locate = (diskText, displayedText, line, expectedVersion = version) =>
  searchLineOffset({
    diskText,
    displayedText,
    line,
    expectedVersion,
    actualVersion: version
  });

test('search navigation checks saved version, draft and UTF-16 line position', () => {
  const disk = '一行目😀\r\n二行目\r\n末尾';
  const display = '一行目😀\n二行目\n末尾';
  assert.deepEqual(locate(disk, display, 3), { status: 'ready', offset: display.indexOf('末尾') });
  assert.deepEqual(locate(disk, display, 1), { status: 'ready', offset: 0 });
  assert.deepEqual(locate(disk, display, 3, other), { status: 'changed' });
  assert.deepEqual(locate(disk, display + '!', 3), { status: 'draft' });
  assert.deepEqual(locate(disk, display, 4), { status: 'changed' });
  assert.deepEqual(locate('a\r\nb\nc', 'a\nb\nc', 2), { status: 'changed' });
  assert.deepEqual(locate('a\rb', 'a\nb', 2), { status: 'changed' });
  assert.deepEqual(locate('a\n', 'a\n', 2), { status: 'changed' });
  assert.deepEqual(locate('a', 'a', 0), { status: 'changed' });
  assert.deepEqual(locate('a', 'a', 1, 'invalid'), { status: 'changed' });
});
