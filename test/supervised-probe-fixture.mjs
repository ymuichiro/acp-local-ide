// Synthetic ACP peer with a controllable child only during CLI probing.
// The child stops after a short deadline even if a test aborts.
import fs from 'node:fs';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { setTimeout as sleep } from 'node:timers/promises';

const args = process.argv.slice(2);
if (args.includes('--probe-child')) {
  fs.writeFileSync(process.env.FAKE_PROBE_READY, 'ready', { flag: 'wx' });
  const deadline = Date.now() + 12_000;
  while (Date.now() < deadline) {
    if (fs.existsSync(process.env.FAKE_PROBE_TRIGGER)) {
      fs.writeFileSync(process.env.FAKE_PROBE_COMPLETED, 'observed', { flag: 'wx' });
      break;
    }
    await sleep(20);
  }
} else if (args.includes('--help')) {
  if (process.env.ACP_LOCAL_IDE_SUPERVISOR_FD || process.env.ACP_LOCAL_IDE_SUPERVISOR_REPORT_EXIT) process.exit(73);
  if (process.env.FAKE_PROBE_KILL_SUPERVISOR === '1') {
    if (process.ppid <= 1) process.exit(75);
    process.kill(process.ppid, 'SIGKILL');
    await sleep(2_000);
    process.exit(76);
  }
  if (process.env.FAKE_PROBE_READY) {
    const child = spawn(process.execPath, [fileURLToPath(import.meta.url), '--probe-child'], { stdio: 'ignore' });
    child.unref();
    const deadline = Date.now() + 2_000;
    while (!fs.existsSync(process.env.FAKE_PROBE_READY)) {
      if (Date.now() >= deadline) process.exit(74);
      await sleep(10);
    }
  }
  if (process.env.FAKE_PROBE_HANG === '1') await sleep(12_000);
  await new Promise((resolve) => process.stdout.write('--model MODEL (fusion)\n--fusion-tier TIER\n', resolve));
  process.exit(process.env.FAKE_PROBE_FAIL === '1' ? 42 : 0);
} else if (args.includes('--version')) {
  process.stdout.write('1.0.104\n');
} else {
  await import('./fake-copilot.mjs');
}
