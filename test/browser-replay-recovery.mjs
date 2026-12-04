// Isolated end-to-end recovery with synthetic ACP data and no model requests.
import assert from 'node:assert/strict';
import { fixtureTrust, openFixture } from './browser-https.mjs';
import { spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';

const profile = await fs.mkdtemp(path.join(os.tmpdir(), 'acp-recovery-chrome-'));
const chromePath = process.env.ACP_TEST_CHROME || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
const fixture = spawn(
  'cargo',
  [
    'test',
    '--test',
    'chrome_media_preview',
    'replay_recovery_browser_fixture',
    '--',
    '--ignored',
    '--exact',
    '--nocapture'
  ],
  {
    env: { ...process.env, ACP_TEST_NODE: process.execPath },
    stdio: ['pipe', 'pipe', 'pipe']
  }
);
let output = '',
  errors = '',
  chrome,
  socket;
fixture.stdout.setEncoding('utf8');
fixture.stderr.setEncoding('utf8');
fixture.stdout.on('data', (chunk) => {
  output += chunk;
});
fixture.stderr.on('data', (chunk) => {
  errors += chunk;
});

async function waitFor(check, label, timeout = 30000) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    const result = await check();
    if (result) return result;
    await sleep(50);
  }
  throw new Error(`Timed out waiting for ${label}`);
}

try {
  const setup = await waitFor(
    () => {
      const match = /ACPBROWSER_FIXTURE=([^\r\n]+)/.exec(output);
      if (match) return JSON.parse(match[1]);
      if (fixture.exitCode !== null || fixture.signalCode !== null) throw new Error(`Fixture failed: ${errors}`);
      return null;
    },
    'synthetic fixture',
    120000
  );
  chrome = spawn(
    chromePath,
    [
      '--headless=new',
      fixtureTrust(setup.ca),
      '--remote-debugging-port=0',
      `--user-data-dir=${profile}`,
      '--disable-background-networking',
      '--disable-component-update',
      '--disable-sync',
      '--no-first-run',
      'about:blank'
    ],
    { stdio: 'ignore' }
  );
  const port = await waitFor(async () => {
    if (chrome.exitCode !== null || chrome.signalCode !== null) throw new Error('Chrome exited early');
    try {
      return Number((await fs.readFile(path.join(profile, 'DevToolsActivePort'), 'utf8')).split('\n')[0]);
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
      return 0;
    }
  }, 'Chrome DevTools');
  const pages = await (await fetch(`http://127.0.0.1:${port}/json`)).json();
  socket = new WebSocket(pages.find((entry) => entry.type === 'page').webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    socket.addEventListener('open', resolve, { once: true });
    socket.addEventListener('error', reject, { once: true });
  });
  let sequence = 0;
  const pending = new Map();
  socket.addEventListener('message', ({ data }) => {
    const message = JSON.parse(data),
      promise = pending.get(message.id);
    if (!promise) return;
    pending.delete(message.id);
    message.error ? promise.reject(new Error(message.error.message)) : promise.resolve(message.result);
  });
  const command = (method, params = {}) =>
    new Promise((resolve, reject) => {
      const id = ++sequence;
      pending.set(id, { resolve, reject });
      socket.send(JSON.stringify({ id, method, params }));
    });
  const evaluate = async (expression) => {
    const result = await command('Runtime.evaluate', {
      expression,
      returnByValue: true,
      awaitPromise: true,
      userGesture: true
    });
    if (result.exceptionDetails) throw new Error(result.exceptionDetails.text);
    return result.result.value;
  };
  const ready = (expression, label) => waitFor(() => evaluate(expression), label);
  await command('Page.enable');
  await openFixture(command, evaluate, setup);
  await ready(
    "!location.hash && !document.querySelector('#rust-recover-agent-replay')?.disabled && document.querySelector('#messages')?.textContent.includes('recovery synthetic prompt')",
    'initial history'
  );
  assert.equal(
    await evaluate("document.querySelector('#messages').textContent.includes('recovery synthetic answer')"),
    false
  );
  assert.equal(await evaluate("document.querySelector('.replay-details').open"), false);
  await evaluate("document.querySelector('.replay-details summary').click()");
  assert.equal(
    await evaluate(
      "document.querySelector('.replay-details').open && document.querySelector('#rust-recover-agent-replay').getClientRects().length > 0"
    ),
    true
  );
  const clickRecovery = () => evaluate("document.querySelector('#rust-recover-agent-replay').click()");
  const dialog = "document.querySelector('dialog[aria-labelledby^=replay-confirmation-title][open]')";
  await clickRecovery();
  await ready(`!!${dialog}`, 'recovery confirmation');
  await evaluate(
    `[...${dialog}.querySelectorAll('button')].find(button => button.textContent === 'キャンセル').click()`
  );
  await ready("document.querySelector('.replay-warning').textContent.includes('取り消しました')", 'cancellation');
  assert.equal(
    await evaluate("document.querySelector('#messages').textContent.includes('recovery synthetic answer')"),
    false
  );
  await clickRecovery();
  await ready(`!!${dialog}`, 'second confirmation');
  await evaluate(`[...${dialog}.querySelectorAll('button')].find(button => button.textContent === '続ける').click()`);
  await ready(
    "document.querySelector('.replay-warning').textContent.includes('件の通知を履歴に追加') && document.querySelector('#messages').textContent.includes('recovery synthetic answer')",
    'recovered history'
  );
  const counts = () =>
    evaluate(
      `['recovery synthetic prompt','recovery synthetic answer'].map(value => document.querySelector('#messages').textContent.split(value).length - 1)`
    );
  assert.deepEqual(await counts(), [1, 1]);
  await evaluate('location.reload()');
  await ready(
    "!location.hash && document.querySelector('#messages')?.textContent.includes('recovery synthetic answer')",
    'history after reload'
  );
  assert.deepEqual(await counts(), [1, 1]);
  console.log(
    'PASS: isolated Chrome reviewed, cancelled, recovered and reloaded a synthetic replay without duplication.'
  );
} finally {
  socket?.close();
  if (chrome && chrome.exitCode === null && chrome.signalCode === null) {
    chrome.kill('SIGTERM');
    await new Promise((resolve) => {
      chrome.once('exit', resolve);
      setTimeout(resolve, 5000).unref();
    });
    if (chrome.exitCode === null && chrome.signalCode === null) chrome.kill('SIGKILL');
  }
  fixture.stdin.end();
  if (fixture.exitCode === null && fixture.signalCode === null) {
    await new Promise((resolve) => {
      fixture.once('exit', resolve);
      setTimeout(resolve, 10000).unref();
    });
    if (fixture.exitCode === null && fixture.signalCode === null) fixture.kill('SIGTERM');
  }
  await fs.rm(profile, { recursive: true, force: true });
}
if (fixture.exitCode !== 0) throw new Error(`Fixture did not shut down cleanly: ${errors}`);
