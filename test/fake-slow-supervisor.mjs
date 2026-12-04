#!/usr/bin/env node
// Bounded test-only supervisor. It relays to a synthetic ACP peer and waits
// for a temporary test signal before reporting a clean exit.
import fs from 'node:fs';
import { spawn } from 'node:child_process';

if (process.argv[2] !== '--internal-acp-supervisor' || process.argv.length < 5) process.exit(2);
const fd = Number(process.env.ACP_LOCAL_IDE_SUPERVISOR_FD);
const receipt = Number(process.env.ACP_LOCAL_IDE_SUPERVISOR_RECEIPT_FD);
const release = process.env.FAKE_SUPERVISOR_RELEASE;
if (!Number.isInteger(fd) || fd < 3 || !Number.isInteger(receipt) || receipt < 3 || receipt === fd || !release)
  process.exit(2);
const env = { ...process.env, FAKE_IGNORE_EOF: '0' };
delete env.ACP_LOCAL_IDE_SUPERVISOR_FD;
delete env.ACP_LOCAL_IDE_SUPERVISOR_RECEIPT_FD;
const child = spawn(process.argv[3], process.argv.slice(4), { env, stdio: ['pipe', 'pipe', 'pipe'] });
if (!child.pid) process.exit(2);
let childExited = false;
child.on('close', () => {
  childExited = true;
});
child.on('error', () => process.exit(1));
child.stdin.on('error', () => {});
const reply = Buffer.alloc(5);
reply.writeUInt32BE(child.pid, 1);
fs.writeSync(fd, reply);
child.stdout.pipe(process.stdout, { end: false });
child.stderr.pipe(process.stderr, { end: false });
process.stdin.pipe(child.stdin);
process.stdin.on('end', () => {
  setInterval(() => {
    if (childExited && fs.existsSync(release)) {
      const done = Buffer.from('original-group-stopped\n');
      fs.ftruncateSync(receipt, 0);
      fs.writeSync(receipt, done, 0, done.length, 0);
      fs.fsyncSync(receipt);
      process.exit(0);
    }
  }, 25);
});
// This is a fixture only; never leave its synthetic child alive indefinitely.
setTimeout(() => {
  child.kill('SIGKILL');
  process.exit(1);
}, 12000).unref();
