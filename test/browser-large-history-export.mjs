// Isolated Chrome + real Rust HTTP/SQLite + synthetic ACP; no model requests.
// The save picker is simulated because this test must not open a native dialog.
import assert from 'node:assert/strict';
import { fixtureTrust, openFixture } from './browser-https.mjs';
import { spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout as sleep } from 'node:timers/promises';

const root = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const temp = await fs.mkdtemp(path.join(os.tmpdir(), 'acp-large-export-browser-'));
const profile = path.join(temp, 'chrome');
const fixture = spawn(
  'cargo',
  [
    'test',
    '--test',
    'chrome_media_preview',
    'elicitation_browser_fixture',
    '--',
    '--ignored',
    '--exact',
    '--nocapture'
  ],
  {
    cwd: root,
    env: {
      ...process.env,
      ACP_TEST_NODE: process.execPath,
      ACP_TEST_BROWSER_EXISTING: '1',
      ACP_TEST_BROWSER_LARGE_HISTORY: '1',
      FAKE_SESSION_FILE: path.join(temp, 'sessions.json')
    },
    stdio: ['pipe', 'pipe', 'pipe']
  }
);
let stdout = '',
  stderr = '',
  chrome,
  socket;
fixture.stdout.setEncoding('utf8');
fixture.stderr.setEncoding('utf8');
fixture.stdout.on('data', (chunk) => {
  stdout += chunk;
});
fixture.stderr.on('data', (chunk) => {
  stderr += chunk;
});

try {
  let setup;
  for (let deadline = Date.now() + 120_000; Date.now() < deadline && !setup; ) {
    const match = /ACPBROWSER_FIXTURE=([^\r\n]+)/.exec(stdout);
    if (match) setup = JSON.parse(match[1]);
    else {
      if (fixture.exitCode !== null) throw new Error(`Rust fixture exited: ${stderr}`);
      await sleep(50);
    }
  }
  assert.ok(setup, `Rust fixture did not start: ${stderr}`);
  const chromePath = process.env.ACP_TEST_CHROME || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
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
  let port;
  for (let deadline = Date.now() + 30_000; Date.now() < deadline && !port; ) {
    try {
      port = Number((await fs.readFile(path.join(profile, 'DevToolsActivePort'), 'utf8')).split('\n')[0]);
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
      await sleep(50);
    }
  }
  assert.ok(port, 'isolated Chrome did not start');
  const pages = await (await fetch(`http://127.0.0.1:${port}/json`)).json();
  socket = new WebSocket(pages.find((entry) => entry.type === 'page').webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    socket.addEventListener('open', resolve, { once: true });
    socket.addEventListener('error', reject, { once: true });
  });
  let id = 0;
  const pending = new Map();
  socket.addEventListener('message', ({ data }) => {
    const message = JSON.parse(data),
      callback = pending.get(message.id);
    if (callback) {
      pending.delete(message.id);
      message.error ? callback.reject(new Error(message.error.message)) : callback.resolve(message.result);
    }
  });
  const command = (method, params = {}) =>
    new Promise((resolve, reject) => {
      const request = ++id;
      pending.set(request, { resolve, reject });
      socket.send(JSON.stringify({ id: request, method, params }));
    });
  const evaluate = async (expression) => {
    const result = await command('Runtime.evaluate', {
      expression,
      returnByValue: true,
      awaitPromise: true,
      userGesture: true
    });
    if (result.exceptionDetails)
      throw new Error(result.exceptionDetails.exception?.description || result.exceptionDetails.text);
    return result.result.value;
  };
  const waitFor = async (expression) => {
    for (let deadline = Date.now() + 120_000; Date.now() < deadline; ) {
      try {
        if (await evaluate(expression)) return;
      } catch (error) {
        if (!/navigat|context|target/i.test(error.message)) throw error;
      }
      await sleep(50);
    }
    const status = await evaluate(`JSON.stringify({error:document.querySelector('#error-message')?.textContent,
      active:document.querySelector('#run-status')?.textContent, dialog:document.querySelector('#export-dialog')?.open,
      bytes:window.largeBytes, writes:window.largeWrites, aborted:window.largeAborted})`);
    throw new Error(`Chrome did not reach expected state: ${expression}; ${status}`);
  };
  await command('Page.enable');
  await openFixture(command, evaluate, setup);
  await waitFor(
    "!location.hash && document.querySelector('#run-status')?.textContent === '入力待ち' && !!document.querySelector('#rail-export')"
  );
  await evaluate(`{
    window.confirm = () => true;
    window.largeBytes = 0; window.largeWrites = 0; window.largeCounts = [0, 0, 0, 0];
    window.largePrefix = ''; window.largeClosed = false; window.largeAborted = false;
    window.showSaveFilePicker = async () => ({createWritable: async () => ({
      write: async chunk => {
        if (!(chunk instanceof Uint8Array)) throw new Error('expected streamed bytes');
        window.largeBytes += chunk.length; window.largeWrites++;
        for (const byte of chunk) if (byte >= 81 && byte <= 84) window.largeCounts[byte - 81]++;
        if (window.largePrefix.length < 512) window.largePrefix += new TextDecoder().decode(chunk.subarray(0, 512 - window.largePrefix.length));
      },
      close: async () => { window.largeClosed = true; },
      abort: async () => { window.largeAborted = true; }
    })});
    document.querySelector('#rail-export').click(); document.querySelector('#export-format').value = 'jsonl';
    document.querySelector('#export-form').requestSubmit();
  }`);
  await waitFor("window.largeClosed === true && !document.querySelector('#export-dialog').open");
  const result = await evaluate(
    '({bytes:window.largeBytes,writes:window.largeWrites,counts:window.largeCounts,prefix:window.largePrefix,aborted:window.largeAborted})'
  );
  assert.ok(result.bytes > 36 * 1024 * 1024);
  assert.ok(result.writes > 1);
  assert.ok(result.counts.every((count) => count >= 9 * 1024 * 1024));
  assert.match(result.prefix, /"format":"acp-local-ide-rust-history"/);
  assert.equal(result.aborted, false);
  fixture.stdin.end('\n');
  const code = await new Promise((resolve) => fixture.once('exit', resolve));
  assert.equal(code, 0, `fixture failed: ${stderr}`);
  console.log(
    `PASS: real Rust and isolated Chrome streamed ${result.bytes} synthetic bytes in ${result.writes} writes to a simulated save target`
  );
} finally {
  if (fixture.exitCode === null) fixture.kill('SIGTERM');
  socket?.close();
  if (chrome && chrome.exitCode === null) {
    chrome.kill('SIGTERM');
    await new Promise((resolve) => chrome.once('exit', resolve));
  }
  await fs.rm(temp, { recursive: true, force: true });
}
