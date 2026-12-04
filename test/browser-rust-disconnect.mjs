// Isolated Chrome aborts its own live SSE request to the HTTPS fixture.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import { fixtureTrust, openFixture } from './browser-https.mjs';
import os from 'node:os';
import path from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';

const chromePath = process.env.ACP_TEST_CHROME || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
const profile = await fs.mkdtemp(path.join(os.tmpdir(), 'acp-rust-disconnect-'));
const fixture = spawn(
  'cargo',
  ['test', '--test', 'chrome_media_preview', 'automated_browser_fixture', '--', '--ignored', '--exact', '--nocapture'],
  {
    env: { ...process.env, ACP_TEST_NODE: process.execPath },
    stdio: ['pipe', 'pipe', 'pipe']
  }
);
let output = '',
  errors = '',
  chrome,
  ws;
fixture.stdout.setEncoding('utf8');
fixture.stderr.setEncoding('utf8');
fixture.stdout.on('data', (chunk) => {
  output += chunk;
});
fixture.stderr.on('data', (chunk) => {
  errors += chunk;
});

try {
  let setup;
  const setupDeadline = Date.now() + 120000;
  while (Date.now() < setupDeadline) {
    const match = /ACPBROWSER_FIXTURE=([^\r\n]+)/.exec(output);
    if (match) {
      setup = JSON.parse(match[1]);
      break;
    }
    if (fixture.exitCode !== null || fixture.signalCode !== null) throw new Error(`Rust fixture exited: ${errors}`);
    await sleep(50);
  }
  assert.ok(setup, `Rust fixture did not start: ${errors}`);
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
  let debugPort;
  const chromeDeadline = Date.now() + 15000;
  while (Date.now() < chromeDeadline) {
    if (chrome.exitCode !== null || chrome.signalCode !== null)
      throw new Error('Chrome exited before DevTools started');
    try {
      debugPort = Number((await fs.readFile(path.join(profile, 'DevToolsActivePort'), 'utf8')).split('\n')[0]);
      break;
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
      await sleep(50);
    }
  }
  assert.ok(debugPort, 'Chrome DevTools did not start');
  const pages = await (await fetch(`http://127.0.0.1:${debugPort}/json`)).json();
  const page = pages.find((entry) => entry.type === 'page');
  assert.ok(page?.webSocketDebuggerUrl);
  ws = new WebSocket(page.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    ws.addEventListener('open', resolve, { once: true });
    ws.addEventListener('error', reject, { once: true });
  });
  let id = 0;
  const pending = new Map();
  ws.addEventListener('message', ({ data }) => {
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
      ws.send(JSON.stringify({ id: request, method, params }));
    });
  const evaluate = async (expression) => {
    const result = await command('Runtime.evaluate', {
      expression,
      returnByValue: true,
      awaitPromise: true,
      userGesture: true
    });
    if (result.exceptionDetails)
      throw new Error(result.exceptionDetails.exception?.description ?? result.exceptionDetails.text);
    return result.result.value;
  };
  const waitFor = async (predicate, description, timeout = 15000) => {
    const until = Date.now() + timeout;
    while (Date.now() < until) {
      if (await predicate()) return;
      await sleep(50);
    }
    const status = await evaluate(`({
      phase: document.getElementById('phase')?.textContent,
      error: document.getElementById('error')?.textContent,
      agent: document.getElementById('agent-error')?.textContent,
      connection: document.getElementById('connection')?.textContent,
      login: document.getElementById('login-dialog')?.open
    })`);
    throw new Error(`Timed out: ${description}; ${JSON.stringify(status)}`);
  };
  await command('Page.enable');
  await command('Page.addScriptToEvaluateOnNewDocument', {
    source: `
      window.interruptEvents = false;
      window.blockedEvents = 0;
      window.eventControllers = [];
      const original = window.fetch;
      window.fetch = function (input, options) {
        if (new URL(input, location.href).pathname !== '/api/events')
          return original.apply(this, arguments);
        if (window.interruptEvents) {
          window.blockedEvents++;
          return Promise.reject(new TypeError('synthetic disconnect'));
        }
        const controller = new AbortController();
        window.eventControllers.push(controller);
        return original(input, { ...options, signal: AbortSignal.any([options.signal, controller.signal]) });
      };
    `
  });
  await openFixture(command, evaluate, setup);
  await waitFor(
    () =>
      evaluate(
        "!location.hash && document.querySelector('#connection')?.textContent === '接続中' && !!document.querySelector('#workspaces')?.value && document.querySelector('#new-session')?.disabled === false"
      ),
    'initial connection'
  );
  await evaluate("document.querySelector('#new-session').click()");
  await waitFor(() => evaluate("!document.querySelector('#send')?.disabled"), 'new session');
  const state = () =>
    evaluate(`(async () => {
    const response = await fetch('/api/state', {
      headers: { 'X-Copilot-Local-Token': window.fixtureToken }
    });
    if (!response.ok) throw new Error('fixture state unavailable');
    return response.json();
  })()`);
  const interrupt = () =>
    evaluate(`(() => {
    if (!window.eventControllers.length) throw new Error('Chrome did not open an event stream');
    window.interruptEvents = true;
    for (const controller of window.eventControllers.splice(0)) controller.abort();
  })()`);
  await evaluate(`document.querySelector('#prompt').value = 'synthetic disconnected approval';
    document.querySelector('#prompt-form').requestSubmit()`);
  await waitFor(
    () =>
      evaluate(
        "[...document.querySelectorAll('#permissions button')].some(button => button.textContent.startsWith('今回のみ許可'))"
      ),
    'pending approval'
  );
  await interrupt();
  await waitFor(
    () => evaluate("document.querySelector('#connection')?.textContent === '切断中'"),
    'approval connection lost'
  );
  await waitFor(async () => {
    const snapshot = await state();
    return snapshot.phase === 'idle' && snapshot.permissions.length === 0;
  }, 'approval cancelled after connection loss');
  await evaluate('window.interruptEvents = false');
  await waitFor(
    () =>
      evaluate(
        "document.querySelector('#connection')?.textContent === '接続中' && !document.querySelector('#send')?.disabled && document.querySelector('#messages')?.textContent.includes('Permission was denied. No tool was executed.')"
      ),
    'approval result after reconnection',
    30000
  );
  await evaluate(`document.querySelector('#prompt').value = 'slow browser disconnect';
    document.querySelector('#prompt-form').requestSubmit()`);
  await waitFor(() => evaluate("document.querySelector('#phase')?.textContent === '実行中'"), 'running turn');
  const blockedBefore = await evaluate('window.blockedEvents');
  await interrupt();
  await waitFor(
    () => evaluate("document.querySelector('#connection')?.textContent === '切断中'"),
    'browser reports disconnection'
  );
  let finalState;
  await waitFor(async () => {
    finalState = await state();
    return finalState.phase === 'idle' && finalState.active?.lastOutcome === 'stopped';
  }, 'server stops unattended turn');
  assert.equal(finalState.active.lastOutcome, 'stopped');
  assert.ok((await evaluate('window.blockedEvents')) > blockedBefore, 'no reconnection attempt was interrupted');
  await evaluate('window.interruptEvents = false');
  await waitFor(
    () =>
      evaluate(
        "document.querySelector('#connection')?.textContent === '接続中' && !document.querySelector('#send')?.disabled && document.querySelector('#turn-outcome')?.textContent.includes('停止応答を確認')"
      ),
    'reconnection and stop result',
    30000
  );
  const previousToken = await evaluate('window.fixtureToken');
  await evaluate("document.getElementById('logout').click()");
  await waitFor(() => evaluate("document.getElementById('login-dialog')?.open === true"), 'logged out');
  assert.equal(
    await evaluate(
      `fetch('/api/state', { headers: { 'X-Copilot-Local-Token': ${JSON.stringify(previousToken)} } }).then(response => response.status)`
    ),
    401
  );
  console.log('Isolated Chrome login, interrupted SSE recovery, and server-side logout succeeded.');
} finally {
  ws?.close();
  if (chrome && chrome.exitCode === null && chrome.signalCode === null) {
    chrome.kill('SIGTERM');
    await new Promise((resolve) => {
      chrome.once('exit', resolve);
      setTimeout(resolve, 5000).unref();
    });
    if (chrome.exitCode === null && chrome.signalCode === null) {
      chrome.kill('SIGKILL');
      await new Promise((resolve) => chrome.once('exit', resolve));
    }
  }
  fixture.stdin.end();
  if (fixture.exitCode === null && fixture.signalCode === null) {
    await new Promise((resolve) => {
      fixture.once('exit', resolve);
      setTimeout(resolve, 10000).unref();
    });
    if (fixture.exitCode === null && fixture.signalCode === null) {
      fixture.kill('SIGTERM');
      await new Promise((resolve) => fixture.once('exit', resolve));
    }
  }
  await fs.rm(profile, { recursive: true, force: true });
}
if (fixture.exitCode !== 0) throw new Error(`Rust fixture did not shut down cleanly: ${errors}`);
