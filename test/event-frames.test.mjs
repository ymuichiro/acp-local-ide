import test from 'node:test';
import assert from 'node:assert/strict';
import { EventFrames, EventFrameTooLarge } from '../public/event-frames.mjs';

test('accepts a batch larger than the limit when each frame fits', () => {
  const frames = new EventFrames(5);
  assert.deepEqual([...frames.push('12345\n\nabcde\n\n')], ['12345', 'abcde']);
});

test('accepts fragmented CRLF boundaries and retains partial frames', () => {
  const frames = new EventFrames(5);
  assert.deepEqual([...frames.push('12345\r\n\r')], []);
  assert.deepEqual([...frames.push('\nxy')], ['12345']);
  assert.deepEqual([...frames.push('\n\n')], ['xy']);
});

test('preserves UTF-8 characters split across network chunks', () => {
  const frames = new EventFrames();
  const decoder = new TextDecoder();
  const bytes = new TextEncoder().encode('event: record\ndata: {"text":"日本語"}\n\n');
  const split = bytes.indexOf(0xe6) + 1;
  assert.deepEqual([...frames.push(decoder.decode(bytes.slice(0, split), { stream: true }))], []);
  assert.deepEqual(
    [...frames.push(decoder.decode(bytes.slice(split), { stream: true }))],
    ['event: record\ndata: {"text":"日本語"}']
  );
});

test('rejects oversized complete and incomplete frames', () => {
  assert.throws(() => [...new EventFrames(5).push('123456\n\n')], EventFrameTooLarge);
  const frames = new EventFrames(5);
  assert.deepEqual([...frames.push('12345')], []);
  assert.throws(() => [...frames.push('6789')], EventFrameTooLarge);
});
