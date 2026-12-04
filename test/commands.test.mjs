import test from 'node:test';
import assert from 'node:assert/strict';
import { rustCommandAllowed, rustCommandInsertion, rustCommandLabel } from '../public/commands.mjs';

test('Slash command suggestions match the supported Rust commands', () => {
  for (const command of ['usage', 'context', 'rename', 'help', 'plan', 'review', 'session'])
    assert.equal(rustCommandAllowed(command), true);
  for (const command of ['permissions', 'unknown', 'Usage', '', null]) assert.equal(rustCommandAllowed(command), false);
  assert.equal(rustCommandLabel('session'), 'session info');
  assert.equal(rustCommandInsertion('session', true), '/session info');
  assert.equal(rustCommandInsertion('rename', true), '/rename ');
  assert.equal(rustCommandInsertion('usage'), '/usage');
});
