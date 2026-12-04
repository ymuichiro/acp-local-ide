// Opt-in measurement using a temporary synthetic fixture and isolated Chrome.
// The fixture is a release-mode Rust integration-test binary, not the .app.
import assert from 'node:assert/strict';
import { createFixtureTrust, openFixture } from './browser-https.mjs';
import { createHash } from 'node:crypto';
import { spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { performance } from 'node:perf_hooks';
import { fileURLToPath } from 'node:url';
import { setTimeout as sleep } from 'node:timers/promises';

const root = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const args = process.argv.slice(2);
assert.equal(
  args.length,
  4,
  'usage: node test/browser-start-benchmark.mjs --fixture <release-test-binary> --output <new-file>'
);
assert.equal(args[0], '--fixture');
assert.equal(args[2], '--output');
const binary = await fs.realpath(args[1]);
const expectedDir = await fs.realpath(path.join(root, 'target/release/deps'));
assert.equal(path.dirname(binary), expectedDir, 'fixture must be a release integration-test binary');
assert.match(path.basename(binary), /^chrome_media_preview-[0-9a-f]+$/);
const chromePath = process.env.ACP_TEST_CHROME || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
const profile = await fs.mkdtemp(path.join(os.tmpdir(), 'acp-start-bench-'));
const fixtureTrustConfig = await createFixtureTrust(root, path.join(profile, 'fixture-ca'));
let chrome, socket, fixture;
try {
  chrome = spawn(
    chromePath,
    [
      '--headless=new',
      fixtureTrustConfig.flag,
      '--remote-debugging-port=0',
      `--user-data-dir=${profile}`,
      '--disable-background-networking',
      '--disable-component-update',
      '--disable-sync',
      '--no-first-run',
      'about:blank'
    ],
    {
      env: { HOME: os.homedir(), PATH: '/usr/bin:/bin' },
      stdio: 'ignore'
    }
  );
  let port;
  for (let i = 0; i < 300 && !port; i++) {
    if (chrome.exitCode !== null || chrome.signalCode !== null) throw new Error('isolated Chrome exited');
    try {
      port = Number((await fs.readFile(path.join(profile, 'DevToolsActivePort'), 'utf8')).split('\n')[0]);
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
      await sleep(50);
    }
  }
  assert.ok(port, 'isolated Chrome did not start');
  const pages = await (await fetch(`http://127.0.0.1:${port}/json`)).json();
  const page = pages.find((entry) => entry.type === 'page');
  assert.ok(page?.webSocketDebuggerUrl);
  socket = new WebSocket(page.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    socket.addEventListener('open', resolve, { once: true });
    socket.addEventListener('error', reject, { once: true });
  });
  let id = 0;
  const pending = new Map();
  socket.addEventListener('message', ({ data }) => {
    const message = JSON.parse(data),
      callback = pending.get(message.id);
    if (!callback) return;
    pending.delete(message.id);
    clearTimeout(callback.timer);
    if (message.error) {
      const transient = /context|navigat|target/i.test(message.error.message || '');
      callback.reject(
        new Error(transient ? 'Chrome execution context changed' : `DevTools command failed: ${callback.method}`)
      );
    } else callback.resolve(message.result);
  });
  socket.addEventListener('close', () => {
    for (const callback of pending.values()) {
      clearTimeout(callback.timer);
      callback.reject(new Error('Chrome debugger disconnected'));
    }
    pending.clear();
  });
  const command = (method, params = {}) =>
    new Promise((resolve, reject) => {
      const request = ++id;
      const timer = setTimeout(() => {
        pending.delete(request);
        reject(new Error(`Chrome command timed out: ${method}`));
      }, 8000);
      pending.set(request, { resolve, reject, method, timer });
      socket.send(JSON.stringify({ id: request, method, params }));
    });
  const evaluate = async (expression) => {
    const result = await command('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true });
    if (result.exceptionDetails) throw new Error('Chrome evaluation failed');
    return result.result.value;
  };
  await command('Page.enable');
  const version = await command('Browser.getVersion');
  const results = {};
  for (const mode of ['existing', 'development']) {
    const samples = [];
    let warmup;
    for (let run = 0; run <= 20; run++) {
      const start = performance.now();
      fixture = spawn(binary, ['--ignored', '--exact', 'elicitation_browser_fixture', '--nocapture'], {
        cwd: root,
        env: {
          HOME: profile,
          PATH: '/usr/bin:/bin',
          ACP_TEST_NODE: process.execPath,
          ACP_TEST_IDENTITY_FILE: fixtureTrustConfig.file,
          ...(mode === 'existing' ? { ACP_TEST_BROWSER_EXISTING: '1' } : {})
        },
        stdio: ['pipe', 'pipe', 'pipe']
      });
      let stdout = '';
      fixture.stdout.setEncoding('utf8');
      fixture.stdout.on('data', (chunk) => {
        stdout += chunk;
      });
      fixture.stderr.resume();
      let setup;
      const fixtureDeadline = performance.now() + 30000;
      while (performance.now() < fixtureDeadline) {
        const match = /ACPBROWSER_FIXTURE=([^\r\n]+)/.exec(stdout);
        if (match) {
          setup = JSON.parse(match[1]);
          break;
        }
        if (fixture.exitCode !== null || fixture.signalCode !== null)
          throw new Error('synthetic fixture exited before readiness');
        await sleep(5);
      }
      assert.ok(
        setup && /^127\.0\.0\.1:\d+$/.test(setup.address) && typeof setup.password === 'string',
        'synthetic fixture did not start'
      );
      const origin = new URL(setup.url).origin;
      const navigation = await openFixture(command, evaluate, setup);
      assert.ok(navigation.loaderId && !navigation.errorText, 'Chrome navigation did not start');
      const selector =
        mode === 'existing'
          ? `window.fixtureToken && document.querySelector('#run-status')?.textContent === '入力待ち'`
          : `window.fixtureToken && document.querySelector('#phase')?.textContent === '待機中'`;
      const expression = `location.origin === ${JSON.stringify(origin)} && !location.hash && ${selector} && !!document.querySelector('#prompt') && !document.querySelector('#prompt').disabled`;
      let ready = false;
      const readyDeadline = performance.now() + 30000;
      while (performance.now() < readyDeadline) {
        try {
          const frame = await command('Page.getFrameTree');
          if (frame.frameTree.frame.loaderId === navigation.loaderId && (await evaluate(expression))) {
            ready = true;
            break;
          }
        } catch (error) {
          if (error.message !== 'Chrome execution context changed') throw error;
        }
        await sleep(5);
      }
      assert.ok(ready, 'Chrome did not reach the authenticated synthetic idle state');
      await evaluate('new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve(true))))');
      const elapsed = Math.round((performance.now() - start) * 1000) / 1000;
      if (run === 0) warmup = elapsed;
      else samples.push(elapsed);
      fixture.stdin.end('\n');
      const status = await new Promise((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error('synthetic fixture did not stop')), 10000);
        fixture.once('exit', (code, signal) => {
          clearTimeout(timer);
          resolve({ code, signal });
        });
      });
      assert.deepEqual(status, { code: 0, signal: null }, 'synthetic fixture shutdown failed');
      fixture = null;
    }
    const sorted = [...samples].sort((a, b) => a - b);
    results[mode] = {
      warmup_ms: warmup,
      samples_ms: samples,
      p50_ms: Math.round((sorted[9] + sorted[10]) * 500) / 1000,
      p95_ms: sorted[18],
      max_ms: sorted.at(-1)
    };
  }
  const result = {
    measured_at_utc: new Date().toISOString(),
    scope:
      'release Rust integration-test fixture through authenticated UI idle and two animation frames; not app launcher or release acceptance',
    conditions:
      'already running isolated headless Chrome; one warm-up and 20 samples per interface; fresh temporary SQLite and workspace each run; synthetic Node ACP; direct DevTools navigation, not native browser launch; no inference',
    os: `${os.type()} ${os.release()}`,
    architecture: os.arch(),
    cpu: os.cpus()[0]?.model,
    memory_bytes: os.totalmem(),
    chrome: version.product,
    node: process.version,
    fixture_sha256: createHash('sha256')
      .update(await fs.readFile(binary))
      .digest('hex'),
    results
  };
  const encoded = `${JSON.stringify(result, null, 2)}\n`;
  await fs.writeFile(args[3], encoded, { flag: 'wx' });
  process.stdout.write(encoded);
} finally {
  if (fixture && fixture.exitCode === null && fixture.signalCode === null) {
    fixture.kill('SIGTERM');
    await new Promise((resolve) => {
      fixture.once('exit', resolve);
      setTimeout(resolve, 5000).unref();
    });
    if (fixture.exitCode === null && fixture.signalCode === null) {
      fixture.kill('SIGKILL');
      await new Promise((resolve) => fixture.once('exit', resolve));
    }
  }
  socket?.close();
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
  await fs.rm(profile, { recursive: true, force: true });
}
