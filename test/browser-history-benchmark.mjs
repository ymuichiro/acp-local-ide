// Opt-in measurement: temporary synthetic data and an isolated headless Chrome profile.
import assert from 'node:assert/strict';
import { runHistoryCommand } from './browser-history-actions.mjs';
import { fixtureTrust, openFixture } from './browser-https.mjs';
import { createHash } from 'node:crypto';
import { spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout as sleep } from 'node:timers/promises';

const root = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const args = process.argv.slice(2);
assert.equal(
  args.length,
  4,
  'usage: node test/browser-history-benchmark.mjs --supervisor <candidate-binary> --output <new-file>'
);
assert.equal(args[0], '--supervisor');
assert.equal(args[2], '--output');
const supervisor = await fs.realpath(args[1]);
const target = await fs.realpath(path.join(root, 'target'));
const relativeSupervisor = path.relative(target, supervisor);
assert.ok(
  relativeSupervisor && !relativeSupervisor.startsWith('..') && !path.isAbsolute(relativeSupervisor),
  'supervisor must be a locally built candidate'
);
assert.equal(path.basename(supervisor), 'acp-local-ide-app');
await fs.access(supervisor, fs.constants.X_OK);
const outputPath = path.resolve(args[3]);
try {
  await fs.lstat(outputPath);
  throw new Error('output already exists');
} catch (error) {
  if (error.code !== 'ENOENT') throw error;
}
const chromePath = process.env.ACP_TEST_CHROME || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
const profile = await fs.mkdtemp(path.join(os.tmpdir(), 'acp-history-bench-'));
const fixtureEnv = {
  HOME: profile,
  TMPDIR: profile,
  PATH: process.env.PATH,
  ACP_TEST_NODE: process.execPath,
  ACP_TEST_BUNDLED_SUPERVISOR: supervisor
};
for (const name of ['RUSTUP_HOME', 'CARGO_HOME', 'CARGO_TARGET_DIR', 'DYLD_LIBRARY_PATH']) {
  if (process.env[name]) fixtureEnv[name] = process.env[name];
}
const fixture = spawn(
  'cargo',
  [
    'test',
    '--release',
    '--test',
    'chrome_media_preview',
    'history_benchmark_fixture',
    '--',
    '--ignored',
    '--exact',
    '--nocapture'
  ],
  {
    cwd: root,
    env: fixtureEnv,
    stdio: ['pipe', 'pipe', 'pipe']
  }
);
let output = '',
  errors = '',
  chrome,
  ws;
let measurement;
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
  const deadline = Date.now() + 180000;
  while (Date.now() < deadline) {
    const match = /ACPBROWSER_FIXTURE=([^\r\n]+)/.exec(output);
    if (match) {
      setup = JSON.parse(match[1]);
      break;
    }
    if (fixture.exitCode !== null || fixture.signalCode !== null)
      throw new Error(`Fixture exited before readiness: ${errors}`);
    await sleep(50);
  }
  if (!setup) throw new Error(`Fixture did not start: ${errors}`);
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
    { env: { HOME: os.homedir(), PATH: '/usr/bin:/bin' }, stdio: 'ignore' }
  );
  let port;
  const chromeDeadline = Date.now() + 15000;
  while (Date.now() < chromeDeadline) {
    if (chrome.exitCode !== null || chrome.signalCode !== null)
      throw new Error('Chrome exited before DevTools started');
    try {
      port = Number((await fs.readFile(path.join(profile, 'DevToolsActivePort'), 'utf8')).split('\n')[0]);
      break;
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
      await sleep(50);
    }
  }
  if (!port) throw new Error('Chrome DevTools did not start');
  const pages = await (await fetch(`http://127.0.0.1:${port}/json`)).json();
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
      clearTimeout(callback.timer);
      message.error
        ? callback.reject(new Error(`${callback.method}: ${message.error.message}`))
        : callback.resolve(message.result);
    }
  });
  ws.addEventListener('close', () => {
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
      }, 15000);
      pending.set(request, { resolve, reject, method, timer });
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
      throw new Error(
        `Chrome evaluation failed: ${result.exceptionDetails.exception?.description || result.exceptionDetails.text}`
      );
    return result.result.value;
  };
  const waitFor = async (expression) => {
    const until = Date.now() + 30000;
    while (Date.now() < until) {
      try {
        if (await evaluate(expression)) return;
      } catch (error) {
        if (!error.message.includes('Inspected target navigated or closed')) throw error;
      }
      await sleep(50);
    }
    throw new Error(
      `Chrome did not reach expected state: ${expression}; ${await evaluate("document.querySelector('#error-message')?.textContent")}`
    );
  };
  await command('Page.enable');
  const browserVersion = await command('Browser.getVersion');
  await openFixture(command, evaluate, setup);
  await waitFor(
    "!location.hash && !!window.fixtureToken && document.querySelectorAll('#history .session-row').length === 1001 && !document.querySelector('#prompt').disabled"
  );
  await evaluate("document.querySelector('#sidebar-toggle').click()");
  await waitFor(
    "!document.querySelector('#sidebar').hidden && document.querySelectorAll('#history .session-row').length === 1001"
  );
  await evaluate(`(() => {
    const original = window.fetch;
    window.benchmarkPages = [];
    window.benchmarkHistory = [];
    window.fetch = async function(input, options) {
      const response = await original.apply(this, arguments);
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/history/search') {
        const request = JSON.parse(options.body);
        const result = await response.clone().json();
        window.benchmarkPages.push({query:request.query, ok:response.ok, hits:result.hits?.length,
          partial:result.partial, truncated:result.truncatedSession, next:result.nextBefore});
      } else if (url.pathname === '/api/history' && url.searchParams.get('rowId') === '1000') {
        const result = await response.clone().json();
        window.benchmarkHistory.push({ok:response.ok, records:result.records?.length, next:result.nextBefore});
      }
      return response;
    };
  })()`);
  let bodyMode = false;
  const measure = async (query, body, count, partial) => {
    if (bodyMode !== body) {
      await runHistoryCommand(evaluate, waitFor, body ? '会話の本文を検索' : '会話履歴');
      bodyMode = body;
    }
    const result = await evaluate(`(async () => {
      const query = ${JSON.stringify(query)}, expected = ${count}, partial = ${partial};
      const input = document.querySelector('#search');
      const pagesStart = window.benchmarkPages.length;
      return await new Promise((resolve, reject) => {
        const history = document.querySelector('#history');
        const timeout = setTimeout(() => { observer.disconnect(); reject(new Error('search render timed out: ' + query)); }, 30000);
        const observer = new MutationObserver(() => {
          const pages = window.benchmarkPages.slice(pagesStart);
          if (!pages.length || pages.some(p => p.query !== query || !p.ok) ||
              input.value !== query || history.querySelectorAll('.session-row').length !== expected ||
              Boolean(history.querySelector('.search-note')) !== partial) return;
          observer.disconnect(); clearTimeout(timeout);
          requestAnimationFrame(() => requestAnimationFrame(() => resolve({
            ms: performance.now() - started, pages, count: history.querySelectorAll('.session-row').length,
            partial: Boolean(history.querySelector('.search-note'))
          })));
        });
        observer.observe(history, {childList:true});
        const started = performance.now();
        input.value = query; input.dispatchEvent(new Event('input', {bubbles:true}));
      });
    })()`);
    assert.equal(result.count, count);
    assert.equal(result.partial, partial);
    assert.ok(result.pages.length > 0 && result.pages.every((page) => page.ok && page.query === query));
    if (partial)
      assert.ok(result.pages.some((page) => page.partial || page.truncated) || result.pages.at(-1).next !== null);
    else assert.equal(result.pages.at(-1).next, null);
    return result;
  };
  const cases = [
    ['metadata single', 'fixture conversation 1000', false, 1, false],
    ['metadata 500 capped', 'fixture conversation', false, 500, true],
    ['body 500 capped', 'body-fixture', true, 500, true],
    ['body absent with scan cap', 'no-such-synthetic-term', true, 0, true]
  ];
  const results = {};
  for (const [name, query, body, count, partial] of cases) {
    const samples = [];
    let pages, warmup;
    for (let run = 0; run <= 20; run++) {
      await measure('fixture conversation 1000', false, 1, false);
      const result = await measure(query, body, count, partial);
      if (run) samples.push(result.ms);
      else warmup = result.ms;
      pages = result.pages.length;
    }
    const sorted = [...samples].sort((a, b) => a - b);
    results[name] = {
      warmup_ms: warmup,
      samples_ms: samples,
      p50_ms: (sorted[9] + sorted[10]) / 2,
      p95_ms: sorted[18],
      max_ms: sorted[19],
      pages,
      rows: count,
      partial
    };
    console.log(
      `${name}: warm p50=${results[name].p50_ms.toFixed(2)}ms p95=${results[name].p95_ms.toFixed(2)}ms n=${samples.length} pages=${pages} rows=${count} partial=${partial}`
    );
  }
  await measure('fixture conversation 1000', false, 1, false);
  await evaluate(`document.querySelector('#prompt').value = 'synthetic benchmark approval';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#send').click()`);
  await waitFor(
    "!document.querySelector('#permission-tray').hidden && document.querySelector('#permission-tray').textContent.includes('Inspect workspace')"
  );
  const historySamples = [];
  let historyWarmup;
  for (let run = 0; run <= 20; run++) {
    if (run) {
      await evaluate(
        "document.querySelector('#return-live').click(); document.querySelector('#sidebar-toggle').click()"
      );
      await waitFor(
        "!document.querySelector('#sidebar').hidden && document.querySelectorAll('#history .session-row').length === 1"
      );
    }
    const result = await evaluate(`(async () => {
      const messages = document.querySelector('#messages');
      const row = [...document.querySelectorAll('#history .session-row')].find(node =>
        node.querySelector('.session-name')?.textContent === 'fixture conversation 1000');
      if (!row) throw new Error('synthetic history row not found');
      const startPages = window.benchmarkHistory.length;
      return await new Promise((resolve, reject) => {
        const timeout = setTimeout(() => { observer.disconnect(); reject(new Error('history render timed out')); }, 30000);
        const observer = new MutationObserver(() => {
          const page = window.benchmarkHistory.slice(startPages).at(-1);
          if (!page || !page.ok || page.records !== 100 || !page.next ||
              messages.children.length !== 100 || !messages.textContent.includes('body-fixture 1000 event 1008') ||
              document.querySelector('#load-older').hidden) return;
          observer.disconnect(); clearTimeout(timeout);
          requestAnimationFrame(() => requestAnimationFrame(() => resolve({
            ms:performance.now() - started, records:page.records, nodes:messages.children.length
          })));
        });
        observer.observe(messages, {childList:true});
        const started = performance.now();
        row.click();
      });
    })()`);
    assert.equal(result.records, 100);
    assert.equal(result.nodes, 100);
    if (run) historySamples.push(result.ms);
    else historyWarmup = result.ms;
  }
  const historySorted = [...historySamples].sort((a, b) => a - b);
  results['history preview 100'] = {
    warmup_ms: historyWarmup,
    samples_ms: historySamples,
    p50_ms: (historySorted[9] + historySorted[10]) / 2,
    p95_ms: historySorted[18],
    max_ms: historySorted[19],
    records: 100,
    nodes: 100
  };
  console.log(
    `history preview 100: warm p50=${results['history preview 100'].p50_ms.toFixed(2)}ms p95=${results['history preview 100'].p95_ms.toFixed(2)}ms n=${historySamples.length} records=100 nodes=100`
  );
  console.log(
    'Search input includes 170ms debounce; history starts at row click. Both end after DOM render and two animation frames and include HTTP and instrumentation; headless Chrome, warm cache, synthetic data, test-only Rust UI connection.'
  );
  measurement = {
    measured_at_utc: new Date().toISOString(),
    scope:
      'release Rust test fixture serving the embedded candidate UI, managed by the bundled candidate supervisor; isolated headless Chrome; not the native app launcher',
    conditions:
      'one warm-up and 20 measured runs per case; 1000 synthetic sessions and 10000 events plus one live synthetic session; warm cache; search includes debounce; no external model requests',
    os: `${os.type()} ${os.release()}`,
    architecture: os.arch(),
    cpu: os.cpus()[0]?.model,
    memory_bytes: os.totalmem(),
    chrome: browserVersion.product,
    node: process.version,
    supervisor_sha256: createHash('sha256')
      .update(await fs.readFile(supervisor))
      .digest('hex'),
    results
  };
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
if (fixture.exitCode !== 0) throw new Error(`Fixture did not shut down cleanly: ${errors}`);
assert.ok(measurement, 'measurement did not complete');
await fs.writeFile(outputPath, `${JSON.stringify(measurement, null, 2)}\n`, { flag: 'wx', mode: 0o600 });
