// Optional macOS smoke test: isolated Chrome, temporary SQLite and a synthetic ACP peer.
import assert from 'node:assert/strict';
import { fixtureTrust, openFixture, submitFixtureLogin } from './browser-https.mjs';
import { execFileSync, spawn } from 'node:child_process';
import { X509Certificate, createHash } from 'node:crypto';
import fs from 'node:fs/promises';
import { get as httpsGet } from 'node:https';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout as sleep } from 'node:timers/promises';
import { verifyPromptQueue } from './browser-prompt-queue.mjs';

const root = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const chromePath = process.env.ACP_TEST_CHROME || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
const profile = await fs.mkdtemp(path.join(os.tmpdir(), 'acp-rust-browser-'));
const syntheticImage = path.join(profile, 'synthetic-upload.png');
const truncatedImage = path.join(profile, 'synthetic-truncated.png');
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
  ws,
  secondWs;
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
  const fixtureDeadline = Date.now() + 120000;
  while (Date.now() < fixtureDeadline) {
    const match = /ACPBROWSER_FIXTURE=([^\r\n]+)/.exec(output);
    if (match) {
      setup = JSON.parse(match[1]);
      break;
    }
    if (fixture.exitCode !== null || fixture.signalCode !== null) throw new Error(`Rust fixture exited: ${errors}`);
    await sleep(50);
  }
  if (!setup) throw new Error(`Rust fixture did not start: ${errors}`);
  const git = (...args) =>
    execFileSync('git', ['-c', 'core.hooksPath=/dev/null', ...args], {
      cwd: setup.workspace,
      env: {
        PATH: process.env.PATH,
        HOME: setup.workspace,
        GIT_CONFIG_NOSYSTEM: '1',
        GIT_CONFIG_GLOBAL: '/dev/null',
        GIT_TERMINAL_PROMPT: '0'
      },
      stdio: 'pipe'
    }).toString();
  git('init', '-q');
  git('config', 'user.name', 'Synthetic Test');
  git('config', 'user.email', 'synthetic@example.invalid');
  await fs.writeFile(path.join(setup.workspace, 'tracked.txt'), 'initial synthetic content\n');
  git('add', 'tracked.txt');
  git('commit', '-q', '-m', 'Initial synthetic content');
  await fs.writeFile(path.join(setup.workspace, 'tracked.txt'), 'committed synthetic content\n');
  git('add', 'tracked.txt');
  git('commit', '-q', '-m', 'Synthetic branch change');
  await fs.writeFile(path.join(setup.workspace, 'tracked.txt'), 'staged synthetic content\n');
  git('add', 'tracked.txt');
  await fs.writeFile(path.join(setup.workspace, 'tracked.txt'), 'working synthetic content\n');
  await fs.writeFile(path.join(setup.workspace, 'untracked.txt'), 'untracked synthetic content\n');
  await fs.writeFile(path.join(setup.workspace, 'reference-synthetic.txt'), 'saved reference content\n');
  const multilineSearchPath = path.join(setup.workspace, 'multi-hit.txt');
  const multilineSearchText = Array.from({ length: 52 }, (_, index) => `shared-needle ${index + 1}\n`).join('');
  await fs.writeFile(multilineSearchPath, multilineSearchText);
  const directionalSearchName = 'bidi-\u202e-test.txt';
  await fs.writeFile(path.join(setup.workspace, directionalSearchName), 'directional synthetic content\n');
  await fs.mkdir(path.join(setup.workspace, 'synthetic-files'));
  await Promise.all(
    Array.from({ length: 105 }, (_, index) =>
      fs.writeFile(
        path.join(setup.workspace, 'synthetic-files', `file-${String(index).padStart(3, '0')}.txt`),
        `synthetic ${index}\n`
      )
    )
  );
  await fs.writeFile(path.join(setup.workspace, 'synthetic-files', 'file-002.txt'), '\uFEFFfirst\r\nsecond\r\n');
  await fs.writeFile(path.join(setup.workspace, 'synthetic-files', 'file-003.txt'), 'first\r\nsecond\n');
  await fs.symlink('file-000.txt', path.join(setup.workspace, 'synthetic-files', 'link.txt'));
  const gitStatus = git('status', '--porcelain=v1');
  const origin = new URL(setup.url).origin;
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
  const deadline = Date.now() + 15000;
  let debugPort;
  while (Date.now() < deadline) {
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
  if (!debugPort) throw new Error('Chrome DevTools did not start');
  const pages = await (await fetch(`http://127.0.0.1:${debugPort}/json`)).json();
  const page = pages.find((entry) => entry.type === 'page');
  assert.ok(page?.webSocketDebuggerUrl);
  ws = new WebSocket(page.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    ws.addEventListener('open', resolve, { once: true });
    ws.addEventListener('error', reject, { once: true });
  });
  const commands = (socket) => {
    let id = 0;
    const pending = new Map();
    socket.addEventListener('message', ({ data }) => {
      const message = JSON.parse(data),
        callback = pending.get(message.id);
      if (callback) {
        pending.delete(message.id);
        message.error
          ? callback.reject(Object.assign(callback.error, { message: `${callback.method}: ${message.error.message}` }))
          : callback.resolve(message.result);
      }
    });
    return (method, params = {}) =>
      new Promise((resolve, reject) => {
        const request = ++id;
        pending.set(request, { resolve, reject, method, error: new Error() });
        socket.send(JSON.stringify({ id: request, method, params }));
      });
  };
  const command = commands(ws);
  await fs.writeFile(
    syntheticImage,
    Buffer.from(
      'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScL1GQAAAABJRU5ErkJggg==',
      'base64'
    )
  );
  await fs.writeFile(truncatedImage, Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]));
  const selectSyntheticImage = async (selector = '#attachment-input', files = [syntheticImage]) => {
    const { root } = await command('DOM.getDocument');
    const { nodeId } = await command('DOM.querySelector', { nodeId: root.nodeId, selector });
    assert.ok(nodeId, 'image input is missing');
    await command('DOM.setFileInputFiles', { nodeId, files });
  };
  const evaluator = (send) => async (expression) => {
    const result = await send('Runtime.evaluate', {
      expression,
      returnByValue: true,
      awaitPromise: true,
      userGesture: true
    });
    if (result.exceptionDetails)
      throw new Error(
        `Chrome evaluation failed: ${result.exceptionDetails.exception?.description ?? result.exceptionDetails.text}`
      );
    return result.result.value;
  };
  const evaluate = evaluator(command);
  const waitFor = async (expression, evalPage = evaluate) => {
    const until = Date.now() + 15000;
    while (Date.now() < until) {
      try {
        if (await evalPage(expression)) return;
      } catch (error) {
        if (!error.message.includes('Inspected target navigated or closed')) throw error;
      }
      await sleep(50);
    }
    const status =
      await evalPage(`JSON.stringify({error:document.querySelector('#error')?.textContent, errorMessage:document.querySelector('#error-message')?.textContent,
      agentError:document.querySelector('#agent-error')?.textContent, connection:document.querySelector('#connection')?.textContent,
      phase:document.querySelector('#phase')?.textContent, dialog:document.querySelector('#confirmation-dialog')?.open,
      fileTitle:document.querySelector('#rust-file-title')?.textContent, fileContent:document.querySelector('#rust-file-content')?.textContent,
      fileStatus:document.querySelector('#rust-file-status')?.textContent, fileSelection:document.querySelector('#rust-file-text')?.selectionStart,
      goal:document.querySelector('#rust-goal-notice')?.textContent,
      discovery:document.querySelector('#rust-discovery-status')?.textContent,
      discoveryResults:document.querySelector('#rust-discovery-results')?.textContent,
      discoveryRequests:window.syntheticRequests?.filter(request => request.path?.startsWith('/api/agent/sessions/')).map(request => request.path),
      goalRequests:window.syntheticRequests?.filter(request => request.path?.startsWith('/api/goals/')).map(request => request.path),
      exports:window.syntheticRequests?.filter(request => request.path === '/api/history/export').length})`);
    throw new Error(`Chrome did not reach expected state: ${expression}; ${status}`);
  };
  const observeRenewalTimer = `{
    const schedule = window.setTimeout;
    window.renewalClockInstalled = true;
    window.setTimeout = function (callback, delay, ...args) {
      if (delay === 11 * 60 * 60 * 1000) window.forceSyntheticRenewal = () => callback(...args);
      return schedule.apply(this, arguments);
    };
  }`;
  await command('Page.enable');
  await command('Page.addScriptToEvaluateOnNewDocument', {
    source: `
    ${observeRenewalTimer}
    window.syntheticRequests = [];
    window.syntheticEventSignals = [];
    const originalFetch = window.fetch;
    window.fetch = function (input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/events' && options?.signal) window.syntheticEventSignals.push(options.signal);
      if (['/api/open', '/api/config', '/api/agent/sessions/list', '/api/agent/sessions/import', '/api/agent/sessions/delete', '/api/sessions/delete/preview', '/api/sessions/delete', '/api/workspaces', '/api/workspaces/preview', '/api/sessions/labels', '/api/history', '/api/history/saved-replays', '/api/media', '/api/history/export', '/api/history/export-all', '/api/permission', '/api/cancel', '/api/prompt', '/api/git/review', '/api/files/search', '/api/goals/list', '/api/goals/create', '/api/goals/update', '/api/goals/delete', '/api/notifications/list', '/api/notifications/read', '/api/notifications/delete'].includes(url.pathname)) {
        window.syntheticRequests.push({path:url.pathname, query:url.search, body:options?.body || null});
      }
      return originalFetch.apply(this, arguments);
    };`
  });
  await openFixture(command, evaluate, setup);
  await waitFor(
    "!location.hash && !!window.fixtureToken && document.querySelector('#connection')?.textContent === '接続中' && document.querySelector('#workspaces')?.options.length > 0 && !document.querySelector('#new-session')?.disabled"
  );
  await evaluate(
    "document.querySelector('#open-context').value = 'long_context'; document.querySelector('#open-model').value = 'demo-sonnet'; document.querySelector('#new-session').click()"
  );
  await waitFor("document.querySelector('#prompt') && !document.querySelector('#prompt').disabled");
  await waitFor("document.querySelector('#config-options select[aria-label=Model]')?.value === 'demo-sonnet'");
  assert.equal(await evaluate("document.querySelector('#config-options select[aria-label=Model]').title"), '');
  assert.equal(await evaluate("document.querySelector('#open-model').value"), '');
  await waitFor(
    "document.querySelector('#requested-context')?.textContent.includes('long_context') && document.querySelector('#usage')?.textContent.includes('872,000')"
  );
  await evaluate("document.querySelector('#open-context').value = 'inherit'");
  assert.equal(await evaluate(`window.open(${JSON.stringify(origin)}, '_blank') !== null`), true);
  let disconnectPage;
  const disconnectDeadline = Date.now() + 15000;
  while (Date.now() < disconnectDeadline) {
    const entries = await (await fetch(`http://127.0.0.1:${debugPort}/json`)).json();
    disconnectPage = entries.find(
      (entry) => entry.type === 'page' && entry.id !== page.id && entry.url.startsWith(origin)
    );
    if (disconnectPage?.webSocketDebuggerUrl) break;
    await sleep(50);
  }
  assert.ok(disconnectPage?.webSocketDebuggerUrl, 'disconnect test tab did not open');
  const disconnectWs = new WebSocket(disconnectPage.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    disconnectWs.addEventListener('open', resolve, { once: true });
    disconnectWs.addEventListener('error', reject, { once: true });
  });
  const disconnectCommand = commands(disconnectWs);
  const disconnectEvaluate = evaluator(disconnectCommand);
  await submitFixtureLogin(disconnectEvaluate, setup);
  await waitFor(
    "!!window.fixtureToken && document.querySelector('#connection')?.textContent === '接続中' && document.querySelector('#send')?.disabled === false",
    disconnectEvaluate
  );
  const disconnectToken = await disconnectEvaluate('window.fixtureToken');
  await disconnectEvaluate(`document.querySelector('#prompt').value = 'synthetic disconnected approval';
    document.querySelector('#prompt-form').requestSubmit()`);
  await waitFor(
    "[...document.querySelectorAll('#permissions button')].some(b => b.textContent.startsWith('今回のみ許可'))",
    disconnectEvaluate
  );
  await command('Page.navigate', { url: 'about:blank' });
  await sleep(5500);
  assert.equal(
    await disconnectEvaluate(
      "[...document.querySelectorAll('#permissions button')].some(b => b.textContent.startsWith('今回のみ許可'))"
    ),
    true
  );
  await disconnectCommand('Page.navigate', { url: 'about:blank' });
  const ca = new X509Certificate(Buffer.from(setup.ca, 'base64')).toString();
  const stateAfterDisconnect = () =>
    new Promise((resolve, reject) => {
      const request = httpsGet(
        `${origin}/api/state`,
        {
          ca,
          headers: { Origin: origin, 'X-Copilot-Local-Token': disconnectToken }
        },
        async (response) => {
          try {
            assert.equal(response.statusCode, 200);
            const chunks = [];
            for await (const chunk of response) chunks.push(chunk);
            resolve(JSON.parse(Buffer.concat(chunks).toString('utf8')));
          } catch (error) {
            reject(error);
          }
        }
      );
      request.on('error', reject);
      request.setTimeout(15000, () => request.destroy(new Error('fixture HTTPS state read timed out')));
    });
  const disconnectedUntil = Date.now() + 15000;
  let disconnectedState;
  while (Date.now() < disconnectedUntil) {
    disconnectedState = await stateAfterDisconnect();
    if (disconnectedState.phase === 'idle' && disconnectedState.permissions.length === 0) break;
    await sleep(50);
  }
  assert.equal(disconnectedState?.phase, 'idle');
  assert.equal(disconnectedState?.permissions.length, 0);
  await openFixture(command, evaluate, setup);
  await waitFor(
    "document.querySelector('#connection')?.textContent === '接続中' && !document.querySelector('#send')?.disabled"
  );
  await waitFor(
    "document.querySelector('#messages')?.textContent.includes('Permission was denied. No tool was executed.')"
  );
  assert.equal(await evaluate("document.querySelectorAll('#permissions button').length"), 0);
  assert.equal((await fetch(`http://127.0.0.1:${debugPort}/json/close/${disconnectPage.id}`)).ok, true);
  disconnectWs.close();
  await evaluate(`document.querySelector('#prompt').value = 'slow browser disconnect';
    document.querySelector('#prompt-form').requestSubmit()`);
  await waitFor("document.querySelector('#phase')?.textContent === '実行中'");
  await command('Page.navigate', { url: 'about:blank' });
  await sleep(1000);
  assert.equal((await stateAfterDisconnect()).phase, 'running');
  await openFixture(command, evaluate, setup);
  await waitFor(
    "document.querySelector('#connection')?.textContent === '接続中' && document.querySelector('#phase')?.textContent === '実行中'"
  );
  await sleep(5500);
  assert.equal((await stateAfterDisconnect()).phase, 'running');
  await command('Page.navigate', { url: 'about:blank' });
  const stoppedUntil = Date.now() + 15000;
  let stoppedState;
  while (Date.now() < stoppedUntil) {
    stoppedState = await stateAfterDisconnect();
    if (stoppedState.phase === 'idle' && stoppedState.active?.lastOutcome === 'stopped') break;
    await sleep(50);
  }
  assert.equal(stoppedState?.phase, 'idle');
  assert.equal(stoppedState?.active?.lastOutcome, 'stopped');
  await openFixture(command, evaluate, setup);
  await waitFor(
    "document.querySelector('#connection')?.textContent === '接続中' && !document.querySelector('#send')?.disabled && document.querySelector('#turn-outcome')?.textContent.includes('停止応答を確認')"
  );
  const review = async (scope, file, expected, base) => {
    await evaluate(`(() => {
      const select = document.querySelector('#git-scope');
      select.value = ${JSON.stringify(scope)}; select.dispatchEvent(new Event('change', {bubbles:true}));
      ${base ? `document.querySelector('#git-base').value = ${JSON.stringify(base)};` : ''}
      document.querySelector('#git-form').requestSubmit();
    })()`);
    await waitFor(
      `[...document.querySelectorAll('#git-files button')].some(button => button.textContent.includes(${JSON.stringify(file)}) && document.querySelector('#git-status').textContent.includes('件'))`
    );
    await evaluate(
      `[...document.querySelectorAll('#git-files button')].find(button => button.textContent.includes(${JSON.stringify(file)})).click()`
    );
    await waitFor(`document.querySelector('#git-diff')?.textContent.includes(${JSON.stringify(expected)})`);
  };
  await review('staged', 'tracked.txt', '+staged synthetic content');
  await review('working', 'tracked.txt', '+working synthetic content');
  await review('branch', 'tracked.txt', '+committed synthetic content', 'HEAD~1');
  await review('untracked', 'untracked.txt', 'untracked synthetic content');
  assert.equal(git('status', '--porcelain=v1'), gitStatus);
  assert.equal(await fs.readFile(path.join(setup.workspace, 'tracked.txt'), 'utf8'), 'working synthetic content\n');
  assert.equal(await fs.readFile(path.join(setup.workspace, 'untracked.txt'), 'utf8'), 'untracked synthetic content\n');
  await evaluate(`document.querySelector('#search-mode').value = 'content';
    document.querySelector('#search-mode').dispatchEvent(new Event('change', {bubbles:true}));
    document.querySelector('#search-query').value = 'shared-needle';
    document.querySelector('#search-query').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#search-form').requestSubmit()`);
  await waitFor(
    "document.querySelectorAll('#search-results button').length === 50 && !document.querySelector('#search-more').hidden"
  );
  await evaluate("document.querySelector('#search-more').click()");
  await waitFor(
    "document.querySelectorAll('#search-results button').length === 52 && document.querySelector('#search-more').hidden"
  );
  assert.match(
    await evaluate("document.querySelector('#search-results button:last-child').textContent"),
    /multi-hit\.txt:52/
  );
  assert.match(await evaluate("document.querySelector('#search-status').textContent"), /52 件を表示/);
  await evaluate("document.querySelector('#search-results button:last-child').click()");
  await waitFor(
    "document.querySelector('#editor-text').selectionStart === document.querySelector('#editor-text').value.indexOf('shared-needle 52') && document.querySelector('#draft-status').textContent.includes('52 行目')"
  );
  await evaluate(`document.querySelector('#editor-text').value = 'local draft\\n' + document.querySelector('#editor-text').value;
    document.querySelector('#editor-text').dispatchEvent(new Event('input', {bubbles:true}))`);
  await waitFor("document.querySelector('#draft-status').textContent.includes('下書きを保存しました')");
  await evaluate("document.querySelector('#search-results button:last-child').click()");
  await waitFor(
    "document.querySelector('#draft-status').textContent.includes('下書きの確認が必要なため行へ移動していません')"
  );
  await evaluate(`document.querySelector('#editor-text').value = document.querySelector('#editor-text').value.replace('local draft\\n', '');
    document.querySelector('#editor-text').dispatchEvent(new Event('input', {bubbles:true}))`);
  await waitFor("document.querySelector('#draft-status').textContent.includes('下書きを保存しました')");
  await evaluate(`window.originalNavigationFetch = window.fetch;
    window.fetch = async function(input, options) {
      const response = await window.originalNavigationFetch.apply(this, arguments);
      if (new URL(typeof input === 'string' ? input : input.url, location.href).pathname === '/api/files/read') {
        window.fetch = window.originalNavigationFetch;
        await new Promise(resolve => { window.releaseNavigationRead = resolve; });
      }
      return response;
    };
    const button = document.querySelector('#search-results button:last-child'); button.focus(); button.click()`);
  await waitFor("typeof window.releaseNavigationRead === 'function'");
  await evaluate("document.querySelector('#search-query').focus(); window.releaseNavigationRead()");
  await waitFor("document.querySelector('#draft-status').textContent.includes('52 行目')");
  assert.equal(await evaluate('document.activeElement.id'), 'search-query');
  await evaluate("document.querySelector('#search-form').requestSubmit()");
  await waitFor(
    "document.querySelectorAll('#search-results button').length === 50 && !document.querySelector('#search-more').hidden"
  );
  await fs.writeFile(multilineSearchPath, `changed\n${multilineSearchText}`);
  await evaluate("document.querySelector('#search-results button').click()");
  await waitFor("document.querySelector('#draft-status').textContent.includes('検索後にファイルが変わったため')");
  await evaluate("document.querySelector('#search-more').click()");
  await waitFor(
    "document.querySelector('#search-status').textContent.includes('検索対象のファイルが変わりました') && document.querySelector('#search-more').hidden"
  );
  assert.equal(await evaluate("document.querySelectorAll('#search-results button').length"), 50);
  await evaluate("document.querySelector('#delete-draft').click()");
  await waitFor("document.querySelector('#confirmation-dialog').open");
  await evaluate("document.querySelector('#confirmation-accept').click()");
  await waitFor("document.querySelector('#editor').hidden");
  await fs.writeFile(multilineSearchPath, multilineSearchText);
  await evaluate("document.querySelector('#error').hidden = true; document.querySelector('#error').textContent = ''");
  await evaluate(`document.querySelector('#search-mode').value = 'name';
    document.querySelector('#search-mode').dispatchEvent(new Event('change', {bubbles:true}));
    document.querySelector('#search-query').value = 'bidi-';
    document.querySelector('#search-query').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#search-form').requestSubmit()`);
  await waitFor("document.querySelectorAll('#search-results button').length === 1");
  const devDirectionalLabel = await evaluate("document.querySelector('#search-results button').textContent");
  assert.ok(devDirectionalLabel.includes('\\u202e') && !devDirectionalLabel.includes('\u202e'));
  await evaluate("document.querySelector('#search-results button').click()");
  await waitFor("document.querySelector('#editor-text').value === 'directional synthetic content\\n'");
  await evaluate("document.querySelector('#reference-file').click()");
  await waitFor("document.querySelector('#prompt-references button')?.textContent.includes('bidi-')");
  await selectSyntheticImage();
  await waitFor("document.querySelector('#attachment-status')?.textContent === '1 枚を選択中'");
  await evaluate(`document.querySelector('#prompt').value = 'no-permission synthetic image';
    document.querySelector('#prompt-form').requestSubmit()`);
  await waitFor(
    "document.querySelector('#messages')?.textContent.includes('Received 1 image(s).') && !document.querySelector('#send')?.disabled"
  );
  await evaluate(`document.querySelector('#prompt').value = 'synthetic approval';
    document.querySelector('#prompt-form').requestSubmit()`);
  await waitFor(
    "[...document.querySelectorAll('#permissions button')].some(b => b.textContent.startsWith('今回のみ許可'))"
  );
  await waitFor(
    "[...document.querySelectorAll('#notifications article')].some(card => card.textContent.includes('未読 / 承認待ち'))"
  );
  await evaluate(
    "[...document.querySelectorAll('#notifications article')].find(card => card.textContent.includes('未読 / 承認待ち')).querySelector('button').click()"
  );
  await waitFor(
    "[...document.querySelectorAll('#notifications article')].some(card => card.textContent.includes('既読 / 承認待ち'))"
  );
  const approvalState = await evaluate(`(async () => {
    const token = window.fixtureToken;
    return (await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':token}})).json());
  })()`);
  assert.equal(approvalState.connected, true);
  assert.equal(approvalState.permissions.length, 1);
  for (const key of ['rowId', 'agentProfileId', 'sessionId', 'epoch']) {
    assert.equal(approvalState.permissions[0][key], approvalState.active[key]);
  }
  await evaluate(
    "[...document.querySelectorAll('#permissions button')].find(b => b.textContent.startsWith('今回のみ許可')).click()"
  );
  await waitFor(
    "!document.querySelector('#send')?.disabled && document.querySelector('#messages')?.textContent.includes('承認が今回のみ適用されました')"
  );
  await waitFor(
    "[...document.querySelectorAll('#notifications article')].some(card => card.textContent.includes('既読 / 承認待ち終了'))"
  );
  await command('Page.reload');
  await submitFixtureLogin(evaluate, setup);
  await waitFor(
    "document.querySelector('#messages')?.textContent.includes('Received 1 image(s).') && document.querySelector('#connection')?.textContent === '接続中'"
  );
  assert.equal(
    await evaluate("document.querySelector('#messages').textContent.includes('no-permission synthetic image')"),
    true
  );
  await evaluate(`document.querySelector('#history-query').value = 'no-permission synthetic image';
    document.querySelector('#history-include-body').checked = true;
    document.querySelector('#history-search-form').requestSubmit()`);
  await waitFor(
    "document.querySelector('#history-search-results button')?.textContent.includes('no-permission synthetic image')"
  );
  assert.equal(await evaluate("document.querySelector('#history-search-results button').disabled"), false);
  await waitFor("[...document.querySelectorAll('#messages button')].some(b => b.textContent === '画像 1 を表示')");
  await evaluate(
    "[...document.querySelectorAll('#messages button')].find(b => b.textContent === '画像 1 を表示').click()"
  );
  await waitFor("document.querySelector('#messages img.history-image')?.complete");
  await evaluate("document.querySelector('#media-inspect').click()");
  await waitFor("document.querySelector('#media-inspect-status')?.textContent.includes('参照画像の確認 1 件')");
  const inspection = await evaluate("document.querySelector('#media-inspect-status').textContent");
  assert.match(inspection, /正常 1、欠落 0、不正または取得不能 0、記録との不一致 0/);
  assert.match(inspection, /削除対象の判定ではありません/);
  assert.equal(await evaluate("document.querySelector('#media-inspect').disabled"), false);
  const recoveryBytes = Buffer.concat([await fs.readFile(syntheticImage), Buffer.from('synthetic-recovery')]);
  const recoveryId = `${createHash('sha256').update(recoveryBytes).digest('hex')}.png`;
  await fs.writeFile(path.join(setup.data, 'media', recoveryId), recoveryBytes, { mode: 0o600, flag: 'wx' });
  await evaluate("document.querySelector('#media-recovery button').click()");
  await waitFor(`document.querySelector('#media-recovery code')?.textContent === ${JSON.stringify(recoveryId)}`);
  assert.equal(
    await evaluate(
      "document.querySelector('#media-recovery').scrollWidth <= document.querySelector('#media-recovery').clientWidth + 1"
    ),
    true
  );
  assert.match(
    await evaluate("document.querySelector('#media-recovery [role=status]').textContent"),
    /旧記録.*削除対象の判定ではありません/
  );
  await evaluate(`window.recoveryFetch = window.fetch; window.recoveryRequests = 0;
    window.fetch = function(route, options) {
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/media/unconfirmed/export') window.recoveryRequests++;
      return window.recoveryFetch.apply(this, arguments);
    };
    document.querySelector('#media-recovery p button').click()`);
  await waitFor("document.querySelector('#confirmation-dialog').open");
  assert.match(
    await evaluate("document.querySelector('#confirmation-message').textContent"),
    /旧履歴.*元の画像は変更・削除しません/
  );
  await evaluate("document.querySelector('#confirmation-cancel').click()");
  await waitFor(
    "!document.querySelector('#confirmation-dialog').open && !document.querySelector('#media-recovery p button').disabled"
  );
  assert.equal(await evaluate('window.recoveryRequests'), 0);
  await evaluate(`window.recoveryUrl = URL.createObjectURL; window.recoveryClick = HTMLAnchorElement.prototype.click;
    URL.createObjectURL = function(blob) { window.recoveryBytes = blob.arrayBuffer().then(data => [...new Uint8Array(data)]); return window.recoveryUrl.call(this, blob); };
    HTMLAnchorElement.prototype.click = function() { window.recoveryFilename = this.download; };
    document.querySelector('#media-recovery p button').click()`);
  await waitFor("document.querySelector('#confirmation-dialog').open");
  await evaluate("document.querySelector('#confirmation-accept').click()");
  await waitFor("window.recoveryFilename === 'acp-local-ide-recovered.png'");
  assert.deepEqual(await evaluate('window.recoveryBytes'), [...recoveryBytes]);
  assert.equal(await evaluate('window.recoveryRequests'), 1);
  assert.deepEqual(await fs.readFile(path.join(setup.data, 'media', recoveryId)), recoveryBytes);
  await evaluate(
    'window.fetch = window.recoveryFetch; URL.createObjectURL = window.recoveryUrl; HTMLAnchorElement.prototype.click = window.recoveryClick'
  );
  const indexedBytes = await fs.readFile(syntheticImage);
  const indexedId = `${createHash('sha256').update(indexedBytes).digest('hex')}.png`;
  const indexedPath = path.join(setup.data, 'media', indexedId);
  assert.deepEqual(await fs.readFile(indexedPath), indexedBytes);
  await fs.unlink(indexedPath);
  await evaluate("document.querySelector('#media-recovery .missing-list').click()");
  await waitFor(
    `document.querySelector('#media-recovery .missing-rows code')?.textContent === ${JSON.stringify(indexedId)}`
  );
  await selectSyntheticImage('#media-recovery .missing-rows input');
  await waitFor("!document.querySelector('#media-recovery .missing-rows button').disabled");
  await evaluate(`window.restoreFetch = window.fetch; window.restoreRequests = 0;
    window.fetch = function(route, options) {
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/media/missing/restore') window.restoreRequests++;
      return window.restoreFetch.apply(this, arguments);
    };
    document.querySelector('#media-recovery .missing-rows button').click()`);
  await waitFor("document.querySelector('#confirmation-dialog').open");
  assert.match(
    await evaluate("document.querySelector('#confirmation-message').textContent"),
    /ハッシュと先頭の形式識別が一致.*上書きしません/
  );
  await evaluate("document.querySelector('#confirmation-cancel').click()");
  await waitFor(
    "!document.querySelector('#confirmation-dialog').open && !document.querySelector('#media-recovery .missing-rows button').disabled"
  );
  assert.equal(await evaluate('window.restoreRequests'), 0);
  await assert.rejects(fs.stat(indexedPath), { code: 'ENOENT' });
  await evaluate("document.querySelector('#media-recovery .missing-rows button').click()");
  await waitFor("document.querySelector('#confirmation-dialog').open");
  await evaluate("document.querySelector('#confirmation-accept').click()");
  await waitFor(
    "document.querySelector('#media-recovery .missing-media [role=status]').textContent === '画像を復旧しました。'"
  );
  assert.equal(await evaluate('window.restoreRequests'), 1);
  assert.deepEqual(await fs.readFile(indexedPath), indexedBytes);
  await evaluate('window.fetch = window.restoreFetch');
  await evaluate(`(() => {
    const original = window.fetch;
    window.fetch = function (input, options) {
      if (new URL(typeof input === 'string' ? input : input.url, location.href).pathname === '/api/media/inspect') {
        window.fetch = original;
        return Promise.reject(new Error('synthetic inspection failure'));
      }
      return original.apply(this, arguments);
    };
    document.querySelector('#media-inspect').click();
  })()`);
  await waitFor(
    "document.querySelector('#media-inspect-status')?.textContent === '検査に失敗しました。結果はありません。'"
  );
  assert.equal(await evaluate("document.querySelector('#media-inspect').disabled"), false);
  await evaluate("document.querySelector('#media-inspect').click()");
  await waitFor("document.querySelector('#media-inspect-status')?.textContent.includes('参照画像の確認 1 件')");
  await evaluate(`(() => {
    const original = URL.createObjectURL;
    URL.createObjectURL = function (blob) { window.syntheticExport = blob.text(); return original.call(this, blob); };
    HTMLAnchorElement.prototype.click = function () { window.syntheticFilename = this.download; };
    document.querySelector('#export-history').click();
  })()`);
  await waitFor("document.querySelector('#confirmation-dialog')?.open");
  await evaluate("document.querySelector('#confirmation-accept').click()");
  await waitFor("window.syntheticFilename === 'acp-local-ide-history.jsonl'");
  const exported = await evaluate('window.syntheticExport');
  assert.ok(exported.includes('no-permission synthetic image'));
  assert.ok(
    exported
      .trim()
      .split('\n')
      .some((line) => JSON.parse(line).source === 'media')
  );
  const result = await evaluate(`(async () => {
    const token = window.fixtureToken;
    const state = await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':token}})).json();
    return {active:state.active, requests:window.syntheticRequests};
  })()`);
  const { active, requests } = result;
  const history = requests.find((request) => request.path === '/api/history');
  const media = requests.find((request) => request.path === '/api/media');
  const exportedRequest = requests.find((request) => request.path === '/api/history/export');
  for (const request of [history, media]) {
    assert.ok(request);
    const query = new URLSearchParams(request.query);
    assert.equal(query.get('rowId'), String(active.rowId));
    assert.equal(query.get('agentProfileId'), active.agentProfileId);
    assert.equal(query.get('agentSessionId'), active.sessionId);
  }
  assert.deepEqual(JSON.parse(exportedRequest.body), {
    rowId: active.rowId,
    agentProfileId: active.agentProfileId,
    agentSessionId: active.sessionId
  });

  await command('Page.reload');
  await submitFixtureLogin(evaluate, setup);
  await waitFor("document.querySelector('#messages')?.textContent.includes('Received 1 image(s).')");
  await evaluate(`(() => {
    const original = window.fetch;
    window.syntheticMediaHeld = false;
    window.syntheticMediaGate = new Promise(resolve => { window.releaseSyntheticMedia = resolve; });
    window.fetch = async function (input, options) {
      const response = await original.apply(this, arguments);
      if (new URL(typeof input === 'string' ? input : input.url, location.href).pathname === '/api/media') {
        window.syntheticMediaHeld = true;
        await window.syntheticMediaGate;
        window.syntheticMediaReleased = true;
      }
      return response;
    };
  })()`);
  await evaluate(
    "[...document.querySelectorAll('#messages button')].find(b => b.textContent === '画像 1 を表示').click()"
  );
  await waitFor('window.syntheticMediaHeld === true');
  assert.equal(await evaluate(`window.open(${JSON.stringify(origin)}, '_blank') !== null`), true);
  let secondPage;
  const secondDeadline = Date.now() + 15000;
  while (Date.now() < secondDeadline) {
    const entries = await (await fetch(`http://127.0.0.1:${debugPort}/json`)).json();
    secondPage = entries.find((entry) => entry.type === 'page' && entry.id !== page.id && entry.url.startsWith(origin));
    if (secondPage?.webSocketDebuggerUrl) break;
    await sleep(50);
  }
  assert.ok(secondPage?.webSocketDebuggerUrl, 'second Chrome tab did not open');
  secondWs = new WebSocket(secondPage.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    secondWs.addEventListener('open', resolve, { once: true });
    secondWs.addEventListener('error', reject, { once: true });
  });
  const secondCommand = commands(secondWs);
  const secondEvaluate = evaluator(secondCommand);
  await secondCommand('Page.enable');
  await secondCommand('Page.addScriptToEvaluateOnNewDocument', { source: observeRenewalTimer });
  await secondCommand('Page.reload');
  await waitFor('window.renewalClockInstalled === true', secondEvaluate);
  await submitFixtureLogin(secondEvaluate, setup);
  await waitFor(
    "!!window.fixtureToken && typeof window.forceSyntheticRenewal === 'function' && document.querySelector('#connection')?.textContent === '接続中'",
    secondEvaluate
  );
  const initialFirstToken = await evaluate('window.fixtureToken');
  const initialSecondToken = await secondEvaluate('window.fixtureToken');
  assert.ok(initialFirstToken && initialSecondToken, 'tabs did not obtain credentials');
  assert.notEqual(initialFirstToken, initialSecondToken, 'each tab should own its own login session');
  await secondEvaluate('window.originalRenewalToken = window.fixtureToken');
  await evaluate(`(() => {
    window.originalRenewalToken = window.fixtureToken;
    window.oldEventSignals = window.syntheticEventSignals.filter(signal => !signal.aborted);
    window.replacementGate = new Promise(resolve => { window.releaseReplacement = resolve; });
    const original = window.fetch;
    window.fetch = async function (input, options) {
      const response = await original.apply(this, arguments);
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/events' && options?.headers?.['X-Copilot-Local-Token'] !== window.originalRenewalToken) {
        window.replacementHeld = true;
        await window.replacementGate;
      }
      return response;
    };
  })()`);
  assert.equal(await evaluate('window.oldEventSignals.length > 0'), true);
  await evaluate('window.forceSyntheticRenewal()');
  await secondEvaluate('window.forceSyntheticRenewal()');
  await waitFor('window.replacementHeld === true');
  await waitFor(
    "window.fixtureToken !== window.originalRenewalToken && document.querySelector('#connection')?.textContent === '接続中'",
    secondEvaluate
  );
  const openAnother = async () => {
    await waitFor(
      "document.querySelector('#connection')?.textContent === '接続中' && !document.querySelector('#new-session')?.disabled",
      secondEvaluate
    );
    await secondEvaluate("document.querySelector('#new-session').click()");
  };
  await openAnother();
  await waitFor(
    "!document.querySelector('#prompt')?.disabled && !document.querySelector('#messages')?.textContent.includes('Received 1 image(s).')"
  );
  assert.equal(await evaluate("document.querySelector('#connection')?.textContent"), '接続中');
  assert.equal(await evaluate('window.oldEventSignals.some(signal => !signal.aborted)'), true);
  await evaluate('window.releaseReplacement()');
  await waitFor('window.oldEventSignals.every(signal => signal.aborted)');
  await waitFor(
    "window.fixtureToken !== window.originalRenewalToken && document.querySelector('#connection')?.textContent === '接続中'"
  );
  await evaluate('window.releaseSyntheticMedia()');
  await waitFor('window.syntheticMediaReleased === true');
  await sleep(100);
  assert.equal(await evaluate("document.querySelector('#messages img.history-image')"), null);

  const rowIndex = await evaluate(`(async () => {
    const token = window.fixtureToken;
    const state = await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':token}})).json();
    return state.sessions.findIndex(row => row.id === ${active.rowId} && row.agentProfileId === ${JSON.stringify(active.agentProfileId)} && row.agentSessionId === ${JSON.stringify(active.sessionId)});
  })()`);
  assert.ok(rowIndex >= 0);
  await waitFor(`document.querySelectorAll('#sessions .session-row').length > ${rowIndex}`);
  const activeBeforeBrowsing = await evaluate(`(async () => {
    const token = window.fixtureToken;
    return (await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':token}})).json()).active;
  })()`);
  assert.notEqual(activeBeforeBrowsing.rowId, active.rowId);
  const opensBeforeBrowsing = await evaluate(
    "window.syntheticRequests.filter(request => request.path === '/api/open').length"
  );
  await evaluate(
    `document.querySelectorAll('#sessions .session-row')[${rowIndex}].querySelector('[aria-label$="の保存履歴を閲覧"]').click()`
  );
  await waitFor("document.querySelector('#saved-history-messages')?.textContent.includes('Received 1 image(s).')");
  assert.equal(
    await evaluate("document.querySelector('#messages').textContent.includes('Received 1 image(s).')"),
    false
  );
  assert.equal(await evaluate("document.querySelector('#send').disabled"), false);
  await evaluate(
    "[...document.querySelectorAll('#saved-history-messages button')].find(button => button.textContent === '画像 1 を表示').click()"
  );
  await waitFor("document.querySelector('#saved-history-messages img.history-image')?.complete");
  const browseResult = await evaluate(`(async () => {
    const token = window.fixtureToken;
    return { active: (await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':token}})).json()).active,
      requests: window.syntheticRequests };
  })()`);
  assert.equal(browseResult.active.rowId, activeBeforeBrowsing.rowId);
  assert.equal(browseResult.active.epoch, activeBeforeBrowsing.epoch);
  assert.equal(browseResult.requests.filter((request) => request.path === '/api/open').length, opensBeforeBrowsing);
  for (const request of browseResult.requests
    .filter((request) => ['/api/history', '/api/media'].includes(request.path))
    .slice(-2)) {
    const query = new URLSearchParams(request.query);
    assert.equal(query.get('rowId'), String(active.rowId));
    assert.equal(query.get('agentProfileId'), active.agentProfileId);
    assert.equal(query.get('agentSessionId'), active.sessionId);
  }
  await evaluate("document.querySelector('#saved-history-close').click()");
  await evaluate(`document.querySelectorAll('#sessions .session-row')[${rowIndex}].querySelector('button').click()`);
  await waitFor(
    "document.querySelector('#messages')?.textContent.includes('Received 1 image(s).') && !document.querySelector('#prompt')?.disabled"
  );
  await waitFor(
    "document.querySelector('#compare-agent-replay')?.hidden === false && !document.querySelector('#compare-agent-replay').disabled"
  );
  await evaluate("document.querySelector('#compare-agent-replay').click()");
  await waitFor(
    "document.querySelector('#replay-comparison-status').textContent.includes('画像 ID と再生データのハッシュは一致')"
  );
  assert.match(
    await evaluate("document.querySelector('#replay-comparison-status').textContent"),
    /本文と画像 ID の比較対象の相対位置・内容は一致/
  );
  assert.match(
    await evaluate("document.querySelector('#replay-comparison-status').textContent"),
    /URI と名前のハッシュおよび役割順は一致/
  );
  assert.match(
    await evaluate("document.querySelector('#replay-comparison-status').textContent"),
    /参照リンクと本文・画像の比較対象の相対位置・内容は一致/
  );
  assert.match(
    await evaluate("document.querySelector('#replay-comparison-status').textContent"),
    /画像の実ファイル.*照合していません/
  );
  assert.match(
    await evaluate("document.querySelector('#replay-comparison-status').textContent"),
    /次の要求に画像が含まれるかは確認できません/
  );
  const exportsBefore = await evaluate(
    "window.syntheticRequests.filter(request => request.path === '/api/history/export').length"
  );
  await evaluate("document.querySelector('#export-history').click()");
  await waitFor("document.querySelector('#confirmation-dialog')?.open");
  await openAnother();
  await waitFor(
    "!document.querySelector('#prompt')?.disabled && !document.querySelector('#messages')?.textContent.includes('Received 1 image(s).')"
  );
  await command('Page.bringToFront');
  await evaluate("document.querySelector('#confirmation-accept').click()");
  await waitFor("document.querySelector('#error')?.textContent.includes('会話が切り替わったため、書き出しを中止')");
  assert.equal(
    await evaluate("window.syntheticRequests.filter(request => request.path === '/api/history/export').length"),
    exportsBefore
  );

  const latestRowIndex = await evaluate(`(async () => {
    const token = window.fixtureToken;
    const state = await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':token}})).json();
    return state.sessions.findIndex(row => row.id === ${active.rowId} && row.agentProfileId === ${JSON.stringify(active.agentProfileId)} && row.agentSessionId === ${JSON.stringify(active.sessionId)});
  })()`);
  assert.ok(latestRowIndex >= 0);
  await waitFor(`document.querySelectorAll('#sessions .session-row').length > ${latestRowIndex}`);
  await evaluate(
    `document.querySelectorAll('#sessions .session-row')[${latestRowIndex}].querySelector('button').click()`
  );
  await waitFor(
    "document.querySelector('#messages')?.textContent.includes('Received 1 image(s).') && !document.querySelector('#prompt')?.disabled"
  );
  await evaluate("localStorage.setItem('copilot-local-diff-open', 'false')");
  const existingAssets = new Map();
  for (const name of await fs.readdir(path.join(root, 'public'))) {
    if (!name.endsWith('.mjs') && name !== 'style.css' && name !== 'index.html') continue;
    const bytes = await fs.readFile(path.join(root, 'public', name));
    existingAssets.set(name === 'index.html' ? '/' : `/${name}`, {
      body: bytes.toString('base64'),
      contentType: name.endsWith('.mjs') ? 'application/javascript' : name.endsWith('.css') ? 'text/css' : 'text/html'
    });
  }
  ws.addEventListener('message', ({ data }) => {
    const message = JSON.parse(data);
    if (message.method !== 'Fetch.requestPaused') return;
    const { requestId, request } = message.params;
    const asset = existingAssets.get(new URL(request.url).pathname);
    if (asset) {
      void command('Fetch.fulfillRequest', {
        requestId,
        responseCode: 200,
        responseHeaders: [
          { name: 'Content-Type', value: `${asset.contentType}; charset=utf-8` },
          { name: 'Cache-Control', value: 'no-store' }
        ],
        body: asset.body
      });
    } else void command('Fetch.continueRequest', { requestId });
  });
  await command('Fetch.enable', { patterns: [{ urlPattern: `${origin}/*`, requestStage: 'Request' }] });
  await openFixture(command, evaluate, setup, '/?existing-ui');
  await waitFor(
    "!!document.querySelector('#connection-text') && !location.hash && document.querySelector('#messages')?.textContent.includes('Received 1 image(s).') && document.querySelectorAll('.session-row').length >= 2"
  );
  assert.equal(await evaluate("document.querySelector('.app-brand strong').textContent"), 'acp-local-ide');
  const iconGeometry = await evaluate(`(() => {
    const symbols = [...document.querySelectorAll('.icon-sprite symbol')];
    const probe = document.createElement('div');
    probe.style.cssText = 'position:fixed;left:-1000px;top:0';
    document.body.append(probe);
    const invalid = [];
    for (const symbol of symbols) {
      const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
      svg.setAttribute('class', 'i'); svg.setAttribute('viewBox', '0 0 24 24');
      const use = document.createElementNS('http://www.w3.org/2000/svg', 'use');
      use.setAttribute('href', '#' + symbol.id); svg.append(use); probe.append(svg);
      const box = svg.getBBox();
      if (box.width <= 0 || box.height <= 0 || getComputedStyle(svg).stroke === 'none') invalid.push(symbol.id);
    }
    probe.remove();
    return {count:symbols.length, invalid};
  })()`);
  assert.deepEqual(iconGeometry, { count: 32, invalid: [] });
  assert.equal(
    await evaluate(`(() => {
      const button = document.querySelector('#logout');
      return !button.hidden && button.classList.contains('icon') && button.title === 'ログアウト' &&
        button.getAttribute('aria-label') === button.title && button.textContent.trim() === '' &&
        button.querySelector('svg').getBBox().width > 0;
    })()`),
    true
  );
  assert.equal(await evaluate("!!document.querySelector('.composer #manage-saved-replays')"), false);
  const replayRow = await evaluate(`(async () => {
    const state = await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':window.fixtureToken}})).json();
    return state.sessions.find(row => row.id !== state.active.rowId);
  })()`);
  const replayRowKey = JSON.stringify(['profile', replayRow.agentProfileId, replayRow.agentSessionId, replayRow.id]);
  await evaluate(
    "document.querySelector('#sidebar-toggle').focus(); document.querySelector('#sidebar-toggle').click()"
  );
  await waitFor("!document.querySelector('#sidebar').hidden");
  const manageReplayAction = `[...document.querySelectorAll('#history .session-row')]
    .find(row => row.dataset.sessionKey === ${JSON.stringify(replayRowKey)})?.parentElement.querySelector('[data-session-action=manage]')`;
  await waitFor(`!!(${manageReplayAction})`);
  await evaluate(`(${manageReplayAction}).focus()`);
  const pressKey = async (key, code, windowsVirtualKeyCode) => {
    const text = key === 'Enter' ? '\r' : '';
    await command('Input.dispatchKeyEvent', {
      type: text ? 'keyDown' : 'rawKeyDown',
      key,
      code,
      windowsVirtualKeyCode,
      text,
      unmodifiedText: text
    });
    await command('Input.dispatchKeyEvent', { type: 'keyUp', key, code, windowsVirtualKeyCode });
  };
  await pressKey('Enter', 'Enter', 13);
  await waitFor(
    "document.querySelector('#manage-dialog').open && !document.querySelector('#manage-saved-replays').disabled"
  );
  await evaluate(
    "document.querySelector('#session-alias').value = 'Unsaved review name'; document.querySelector('#manage-saved-replays').focus()"
  );
  await pressKey('Enter', 'Enter', 13);
  await waitFor(
    `[...document.querySelectorAll('dialog[open]')].some(dialog => dialog.textContent.includes('保存した再生はありません'))`
  );
  assert.equal(await evaluate("document.querySelectorAll('dialog[open]').length"), 1);
  assert.equal(await evaluate("document.querySelector('#manage-dialog').open"), false);
  assert.deepEqual(
    await evaluate(
      "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/history/saved-replays').body)"
    ),
    { rowId: replayRow.id, agentProfileId: replayRow.agentProfileId, agentSessionId: replayRow.agentSessionId }
  );
  await pressKey('Escape', 'Escape', 27);
  await waitFor("document.activeElement.id === 'manage-saved-replays'");
  assert.equal(await evaluate("document.querySelector('#session-alias').value"), 'Unsaved review name');
  await pressKey('Escape', 'Escape', 27);
  await waitFor("!document.querySelector('#manage-dialog').open && document.activeElement.id === 'sidebar-toggle'");

  if (process.env.ACP_TEST_NO_LIVE_CONTEXT) {
    await waitFor(
      "!document.querySelector('#context-select').disabled && document.querySelector('#context-select').dataset.configId === '$context-restart'"
    );
    const before = await evaluate(`(async () => (await (await fetch('/api/state', {headers:{
      'X-Copilot-Local-Token':window.fixtureToken}})).json()).active)()`);
    const count = await evaluate("window.syntheticRequests.filter(request => request.path === '/api/open').length");
    await evaluate(`window.contextPrompts = []; window.confirm = message => { window.contextPrompts.push(message); return false; };
      document.querySelector('#context-select').value = 'default';
      document.querySelector('#context-select').dispatchEvent(new Event('change', {bubbles:true}))`);
    await waitFor('window.contextPrompts.length === 1');
    assert.match(await evaluate('window.contextPrompts[0]'), /適用されるかは確認できません/);
    assert.equal(
      await evaluate("window.syntheticRequests.filter(request => request.path === '/api/open').length"),
      count
    );
    assert.equal(await evaluate("document.querySelector('#context-select').value"), 'long_context');
    await evaluate(`document.querySelector('#prompt').value = 'context restart draft';
      document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}));
      window.confirm = () => true; document.querySelector('#context-select').value = 'default';
      document.querySelector('#context-select').dispatchEvent(new Event('change', {bubbles:true}))`);
    await waitFor(`(async () => {
      const state = await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':window.fixtureToken}})).json();
      return state.active?.epoch !== ${JSON.stringify(before.epoch)} && state.active?.requestedContext === 'default' &&
        !document.querySelector('#context-select').disabled;
    })()`);
    const after = await evaluate(`(async () => (await (await fetch('/api/state', {headers:{
      'X-Copilot-Local-Token':window.fixtureToken}})).json()).active)()`);
    assert.equal(after.rowId, before.rowId);
    assert.equal(after.agentProfileId, before.agentProfileId);
    assert.equal(after.sessionId, before.sessionId);
    assert.equal(await evaluate("document.querySelector('#prompt').value"), 'context restart draft');
    assert.match(
      await evaluate("document.querySelector('#context-note').textContent"),
      /要求設定: default \/ ACP確認値: 未取得/
    );
    const body = await evaluate(
      "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/open').body)"
    );
    assert.deepEqual(body.target, { sessionId: before.sessionId, epoch: before.epoch });
    assert.deepEqual(body.session, {
      rowId: before.rowId,
      agentProfileId: before.agentProfileId,
      agentSessionId: before.sessionId,
      workspace: before.cwd
    });
    assert.equal(body.context, 'default');
    assert.equal(body.contextRestartRevision, before.configRevision);
    console.log(
      'Isolated existing UI resumed the same Rust session with an unconfirmed context request and retained its draft.'
    );
  } else {
    assert.equal(await evaluate('/^[a-f0-9]{64}$/.test(window.fixtureToken)'), true);
    await evaluate('window.beforeComposerReload = true');
    await command('Page.reload');
    await submitFixtureLogin(evaluate, setup);
    await waitFor(
      "window.beforeComposerReload !== true && document.querySelector('#rust-privacy') && document.querySelector('#messages')?.textContent.includes('Received 1 image(s).') && document.querySelector('.session-row.active') && document.querySelector('.session-row:not(.active)') && document.querySelector('#run-indicator').classList.contains('online') && document.querySelector('#run-status').textContent === '入力待ち'"
    );
    await evaluate(`document.querySelector('#prompt').value = 'reload synthetic draft';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}))`);
    await evaluate('window.beforeComposerReload = true');
    await command('Page.reload');
    await submitFixtureLogin(evaluate, setup);
    await waitFor(
      "window.beforeComposerReload !== true && document.querySelector('#prompt')?.value === '' && document.querySelector('.session-row.active') && document.querySelector('#run-indicator').classList.contains('online') && document.querySelector('#run-status').textContent === '入力待ち'"
    );
    assert.equal(await evaluate("document.querySelector('#prompt').value"), '');
    assert.equal(await evaluate("document.querySelector('#rust-persistent-composer')"), null);
    await verifyPromptQueue(evaluate, waitFor);
    await evaluate("document.querySelector('#usage-toggle').click()");
    await waitFor("document.querySelector('#aic-source').textContent.includes('ACP usage_update')");
    assert.equal(await evaluate("!!document.querySelector('#refresh-usage, #refresh-quota, #quota-source')"), false);
    await evaluate("document.querySelector('#usage-close').click()");
    await evaluate(`document.querySelector('#sidebar-toggle').click();
    document.querySelector('#rust-discovery').open = true`);
    await evaluate(`window.fetchBeforeManualList = window.fetch; window.manualListRequests = [];
    window.fetch = function(route, options) {
      window.manualListRequests.push(new URL(typeof route === 'string' ? route : route.url, location.href).pathname);
      return window.fetchBeforeManualList.apply(this, arguments);
    };
    document.querySelector('#refresh-sessions').click()`);
    await waitFor("window.manualListRequests.includes('/api/state')");
    assert.equal(await evaluate("window.manualListRequests.includes('/api/sessions/refresh')"), false);
    await evaluate('window.fetch = window.fetchBeforeManualList');
    await evaluate(`window.cleanupRealFetch = window.fetch; window.cleanupRealCalls = 0; window.spoofCleanupCount = true;
    window.fetch = async function(route, options) {
      const path = new URL(typeof route === 'string' ? route : route.url, location.href).pathname;
      if (path === '/api/media/cleanup') window.cleanupRealCalls++;
      const response = await window.cleanupRealFetch.apply(this, arguments);
      if (path === '/api/state' && window.spoofCleanupCount) {
        window.spoofCleanupCount = false;
        const body = await response.json(); body.mediaCleanupPending = 1;
        return new Response(JSON.stringify(body), {headers:{'Content-Type':'application/json'}});
      }
      return response;
    };
    document.querySelector('#refresh-sessions').click()`);
    await waitFor("document.querySelector('#rust-media-cleanup-status').textContent.includes('1 件')");
    await evaluate("window.confirm = () => true; document.querySelector('#rust-media-cleanup-retry').click()");
    await waitFor("window.cleanupRealCalls === 1 && document.querySelector('#rust-media-cleanup').hidden");
    await evaluate('window.fetch = window.cleanupRealFetch');
    await evaluate(`document.querySelector('#rust-media-audit').open = true;
    document.querySelector('#rust-media-audit-button').click()`);
    await waitFor("document.querySelector('#rust-media-audit-status').textContent.includes('参照画像の確認')");
    assert.match(
      await evaluate("document.querySelector('#rust-media-audit-status').textContent"),
      /削除対象の判定ではありません/
    );
    await waitFor("!document.querySelector('#rust-media-recovery button').disabled");
    await evaluate("document.querySelector('#rust-media-recovery button').click()");
    await waitFor(`document.querySelector('#rust-media-recovery code')?.textContent === ${JSON.stringify(recoveryId)}`);
    assert.equal(
      await evaluate(
        "document.querySelector('#rust-media-recovery').scrollWidth <= document.querySelector('#rust-media-recovery').clientWidth + 1"
      ),
      true
    );
    assert.match(
      await evaluate("document.querySelector('#rust-media-recovery [role=status]').textContent"),
      /旧記録.*削除対象の判定ではありません/
    );
    await evaluate(`window.recoveryConfirm = window.confirm; window.recoveryFetch = window.fetch; window.recoveryRequests = 0;
    window.fetch = function(route, options) {
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/media/unconfirmed/export') window.recoveryRequests++;
      return window.recoveryFetch.apply(this, arguments);
    };
    window.confirm = text => { window.recoveryPrompt = text; return false; };
    document.querySelector('#rust-media-recovery p button').click()`);
    await waitFor("window.recoveryPrompt?.includes('元の画像は変更・削除しません')");
    assert.equal(await evaluate('window.recoveryRequests'), 0);
    await evaluate(`window.recoveryUrl = URL.createObjectURL; window.recoveryClick = HTMLAnchorElement.prototype.click;
    URL.createObjectURL = function(blob) { window.recoveryBytes = blob.arrayBuffer().then(data => [...new Uint8Array(data)]); return window.recoveryUrl.call(this, blob); };
    HTMLAnchorElement.prototype.click = function() { window.recoveryFilename = this.download; };
    window.confirm = () => true; document.querySelector('#rust-media-recovery p button').click()`);
    await waitFor("window.recoveryFilename === 'acp-local-ide-recovered.png'");
    assert.deepEqual(await evaluate('window.recoveryBytes'), [...recoveryBytes]);
    assert.equal(await evaluate('window.recoveryRequests'), 1);
    assert.deepEqual(await fs.readFile(path.join(setup.data, 'media', recoveryId)), recoveryBytes);
    await evaluate(
      'window.confirm = window.recoveryConfirm; window.fetch = window.recoveryFetch; URL.createObjectURL = window.recoveryUrl; HTMLAnchorElement.prototype.click = window.recoveryClick'
    );
    assert.deepEqual(await fs.readFile(indexedPath), indexedBytes);
    await fs.unlink(indexedPath);
    await evaluate("document.querySelector('#rust-media-recovery .missing-list').click()");
    await waitFor(
      `document.querySelector('#rust-media-recovery .missing-rows code')?.textContent === ${JSON.stringify(indexedId)}`
    );
    await selectSyntheticImage('#rust-media-recovery .missing-rows input');
    await waitFor("!document.querySelector('#rust-media-recovery .missing-rows button').disabled");
    await evaluate(`window.restoreConfirm = window.confirm; window.restoreFetch = window.fetch; window.restoreRequests = 0;
    window.fetch = function(route, options) {
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/media/missing/restore') window.restoreRequests++;
      return window.restoreFetch.apply(this, arguments);
    };
    window.confirm = text => { window.restorePrompt = text; return false; };
    document.querySelector('#rust-media-recovery .missing-rows button').click()`);
    await waitFor("window.restorePrompt?.includes('既存ファイルは上書きしません')");
    assert.equal(await evaluate('window.restoreRequests'), 0);
    await assert.rejects(fs.stat(indexedPath), { code: 'ENOENT' });
    await evaluate(
      "window.confirm = () => true; document.querySelector('#rust-media-recovery .missing-rows button').click()"
    );
    await waitFor(
      "document.querySelector('#rust-media-recovery .missing-media [role=status]').textContent === '画像を復旧しました。'"
    );
    assert.equal(await evaluate('window.restoreRequests'), 1);
    assert.deepEqual(await fs.readFile(indexedPath), indexedBytes);
    await evaluate('window.confirm = window.restoreConfirm; window.fetch = window.restoreFetch');
    await evaluate("document.querySelector('#rust-media-audit').open = false");
    assert.equal(await evaluate("document.querySelector('#rust-privacy').open"), false);
    await evaluate("document.querySelector('#rust-privacy').open = true");
    assert.equal(await evaluate("document.querySelector('#rust-storage-status').textContent"), '');
    assert.equal(await evaluate("document.querySelector('#rust-privacy').querySelectorAll('p').length"), 1);
    await evaluate(`window.storageRealFetch = window.fetch; window.storageCalls = 0; window.storageMode = 'real';
    window.fetch = async function(route, options) {
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname !== '/api/storage/info')
        return window.storageRealFetch.apply(this, arguments);
      window.storageCalls++;
      if (window.storageMode === 'held') {
        await new Promise(resolve => { window.releaseStorage = resolve; });
        return new Response(JSON.stringify({startupPath:'STALE-PATH'}), {headers:{'Content-Type':'application/json'}});
      }
      if (window.storageMode === 'bad') return new Response(JSON.stringify({startupPath:{}}), {headers:{'Content-Type':'application/json'}});
      if (window.storageMode === 'null') return new Response(JSON.stringify({startupPath:null}), {headers:{'Content-Type':'application/json'}});
      if (window.storageMode === 'failure') return new Response(JSON.stringify({error:'failure'}), {status:500, headers:{'Content-Type':'application/json'}});
      return window.storageRealFetch.apply(this, arguments);
    }`);
    assert.equal(await evaluate('window.storageCalls'), 0);
    await evaluate("document.querySelector('#rust-storage-button').click()");
    await waitFor(`document.querySelector('#rust-storage-status').textContent.includes(${JSON.stringify(setup.data)})`);
    assert.equal(await evaluate("document.querySelector('#rust-storage-status').textContent"), setup.data);
    await evaluate("window.storageMode = 'null'; document.querySelector('#rust-storage-button').click()");
    await waitFor("document.querySelector('#rust-storage-status').textContent.includes('UTF-8')");
    await evaluate("window.storageMode = 'bad'; document.querySelector('#rust-storage-button').click()");
    await waitFor("document.querySelector('#rust-storage-status').textContent.includes('取得できませんでした')");
    await evaluate("window.storageMode = 'failure'; document.querySelector('#rust-storage-button').click()");
    await waitFor(
      "document.querySelector('#rust-storage-status').textContent.includes('取得できませんでした') && !document.querySelector('#rust-storage-button').disabled"
    );
    await evaluate("window.storageMode = 'held'; document.querySelector('#rust-storage-button').click()");
    await waitFor("typeof window.releaseStorage === 'function'");
    await evaluate("document.querySelector('#rust-privacy').open = false");
    await waitFor("document.querySelector('#rust-storage-status').textContent === ''");
    await evaluate("window.releaseStorage(); document.querySelector('#rust-privacy').open = true");
    await sleep(100);
    assert.equal(
      await evaluate("document.querySelector('#rust-storage-status').textContent.includes('STALE-PATH')"),
      false
    );
    await evaluate("window.storageMode = 'real'; document.querySelector('#rust-storage-button').click()");
    await waitFor(`document.querySelector('#rust-storage-status').textContent.includes(${JSON.stringify(setup.data)})`);
    await evaluate('window.fetch = window.storageRealFetch');
    await evaluate("document.querySelector('#rust-privacy').open = false");
    await waitFor("!document.querySelector('#rust-discovery-search').disabled");
    await evaluate("document.querySelector('#rust-discovery-search').click()");
    await waitFor(
      "document.querySelector('#rust-discovery-results').textContent.includes('External synthetic B') && !document.querySelector('#rust-discovery-more').hidden && !document.querySelector('#rust-discovery-more').disabled"
    );
    await evaluate("document.querySelector('#rust-discovery-more').click()");
    await waitFor(
      "document.querySelector('#rust-discovery-results').textContent.includes('External synthetic C') && !document.querySelector('#rust-discovery-search').disabled"
    );
    await evaluate(`window.discoveryConfirmations = [];
    window.confirm = message => { window.discoveryConfirmations.push(message); return false; };
    [...document.querySelectorAll('.rust-discovery-card')].find(card => card.textContent.includes('External synthetic A')).querySelector('button').click()`);
    assert.equal(
      await evaluate(
        "window.syntheticRequests.filter(request => request.path === '/api/agent/sessions/import').length"
      ),
      0
    );
    assert.match(await evaluate('window.discoveryConfirmations[0]'), /登録だけでは会話を再開しません/);
    await evaluate(`window.confirm = () => true;
    [...document.querySelectorAll('.rust-discovery-card')].find(card => card.textContent.includes('External synthetic A')).querySelector('button').click()`);
    await waitFor(
      "[...document.querySelectorAll('.rust-discovery-card')].find(card => card.textContent.includes('External synthetic A'))?.textContent.includes('登録済み')"
    );
    await waitFor(
      "[...document.querySelectorAll('.session-row')].some(row => row.title.includes('external-synthetic-a'))"
    );
    await evaluate(`window.fetchBeforeDiscoveryLoss = window.fetch;
    window.fetch = async function(route, options) {
      const response = await window.fetchBeforeDiscoveryLoss.apply(this, arguments);
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/agent/sessions/import') {
        window.discoveryImportHeld = true;
        await new Promise(resolve => { window.releaseDiscoveryImport = resolve; });
        throw new Error('synthetic lost response');
      }
      return response;
    };
    [...document.querySelectorAll('.rust-discovery-card')].find(card => card.textContent.includes('External synthetic B')).querySelector('button').click()`);
    await waitFor('window.discoveryImportHeld === true');
    await evaluate(
      "[...document.querySelectorAll('.rust-discovery-card')].find(card => card.textContent.includes('External synthetic B')).querySelector('button').click(); window.releaseDiscoveryImport()"
    );
    await waitFor("document.querySelector('#rust-discovery-status').textContent.includes('登録結果は不明')");
    assert.equal(
      await evaluate(
        "window.syntheticRequests.filter(request => request.path === '/api/agent/sessions/import').length"
      ),
      2
    );
    assert.equal(await evaluate("document.querySelectorAll('#rust-discovery-results button').length"), 0);
    await evaluate(
      "window.fetch = window.fetchBeforeDiscoveryLoss; document.querySelector('#rust-discovery-search').click()"
    );
    await waitFor(
      "[...document.querySelectorAll('.rust-discovery-card')].find(card => card.textContent.includes('External synthetic B'))?.textContent.includes('登録済み')"
    );
    await evaluate(`window.fetchBeforeBadDiscovery = window.fetch;
    window.fetch = async function(route, options) {
      const response = await window.fetchBeforeBadDiscovery.apply(this, arguments);
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/agent/sessions/list' && response.ok) {
        const body = await response.json(); body.sessions[0].cwd = '/unexpected';
        return new Response(JSON.stringify(body), {headers:{'Content-Type':'application/json'}});
      }
      return response;
    };
    document.querySelector('#rust-discovery-search').click()`);
    await waitFor("document.querySelector('#error-message').textContent.includes('会話候補の識別情報')");
    assert.equal(await evaluate("document.querySelectorAll('#rust-discovery-results button').length"), 0);
    await evaluate(`window.fetch = async function(route) {
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/agent/sessions/list') return new Response(JSON.stringify({error:'一覧に未対応'}), {status:501, headers:{'Content-Type':'application/json'}});
      return window.fetchBeforeBadDiscovery.apply(this, arguments);
    };
    document.querySelector('#rust-discovery-search').click()`);
    await waitFor("document.querySelector('#error-message').textContent.includes('一覧に未対応')");
    assert.equal(await evaluate("document.querySelectorAll('#rust-discovery-results button').length"), 0);
    await evaluate(`window.fetch = window.fetchBeforeBadDiscovery;
    window.fetchBeforeHeldDiscovery = window.fetch;
    window.fetch = async function(route, options) {
      const response = await window.fetchBeforeHeldDiscovery.apply(this, arguments);
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/agent/sessions/list' && response.ok) {
        window.discoveryHeld = true;
        await new Promise(resolve => { window.releaseDiscovery = resolve; });
      }
      return response;
    };
    document.querySelector('#rust-discovery-search').click()`);
    await waitFor('window.discoveryHeld === true');
    await evaluate(
      "document.querySelector('#sidebar-close').click(); window.releaseDiscovery(); window.fetch = window.fetchBeforeHeldDiscovery"
    );
    await sleep(200);
    assert.equal(await evaluate("document.querySelector('#rust-discovery-results').children.length"), 0);
    await evaluate("document.querySelector('#sidebar-toggle').click()");
    await waitFor(
      "!document.querySelector('#model-select').disabled && !document.querySelector('#context-select').disabled && document.querySelector('#context-note').textContent.includes('ACP確認値: long_context')"
    );
    const configActive = await evaluate(`(async () => (await (await fetch('/api/state', {headers:{
    'X-Copilot-Local-Token':window.fixtureToken}})).json()).active)()`);
    assert.match(
      await evaluate("document.querySelector('#context-note').textContent"),
      /要求設定: long_context \/ ACP確認値: long_context/
    );
    await evaluate("document.querySelector('#model-select').dispatchEvent(new Event('change', {bubbles:true}))");
    assert.equal(await evaluate("document.querySelector('#model-select').disabled"), false);
    assert.equal(
      await evaluate("window.syntheticRequests.filter(request => request.path === '/api/config').length"),
      0
    );
    await evaluate(`document.querySelector('#context-select').value = 'default';
    document.querySelector('#context-select').dispatchEvent(new Event('change', {bubbles:true}))`);
    await waitFor(
      "document.querySelector('#context-select').value === 'default' && !document.querySelector('#context-select').disabled && document.querySelector('#context-note').textContent.includes('ACP確認値: default')"
    );
    assert.match(await evaluate("document.querySelector('#context-note').textContent"), /要求設定: long_context/);
    assert.match(await evaluate("document.querySelector('#context-note').textContent"), /容量はCLIからの通知待ち/);
    await evaluate(`document.querySelector('#model-select').value = 'demo-gpt';
    document.querySelector('#model-select').dispatchEvent(new Event('change', {bubbles:true}))`);
    await waitFor(
      "document.querySelector('#model-select').value === 'demo-gpt' && !document.querySelector('#model-select').disabled"
    );
    assert.match(await evaluate("document.querySelector('#context-note').textContent"), /容量はCLIからの通知待ち/);
    await evaluate(`document.querySelector('#effort-select').value = 'low';
    document.querySelector('#effort-select').dispatchEvent(new Event('change', {bubbles:true}))`);
    await waitFor(
      "document.querySelector('#effort-select').value === 'low' && !document.querySelector('#effort-select').disabled"
    );
    const configCalls = await evaluate(
      "window.syntheticRequests.filter(request => request.path === '/api/config').map(request => JSON.parse(request.body))"
    );
    assert.deepEqual(
      configCalls.map(({ configId, value }) => [configId, value]),
      [
        ['context_tier', 'default'],
        [process.env.ACP_TEST_ALTERNATE_CONFIG_IDS ? 'model_choice' : 'model', 'demo-gpt'],
        [process.env.ACP_TEST_ALTERNATE_CONFIG_IDS ? 'effort' : 'reasoning_effort', 'low']
      ]
    );
    for (const call of configCalls) {
      assert.deepEqual(call.target, { sessionId: configActive.sessionId, epoch: configActive.epoch });
      assert.ok(Number.isSafeInteger(call.revision));
    }
    await evaluate(`document.querySelector('#prompt').value = '/us';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}))`);
    await waitFor("[...document.querySelectorAll('#commands button')].some(button => button.textContent === '/usage')");
    await evaluate(
      "[...document.querySelectorAll('#commands button')].find(button => button.textContent === '/usage').click(); document.querySelector('#send').click()"
    );
    await waitFor(
      "document.querySelector('#messages').textContent.includes('Total usage:') && document.querySelector('#run-status').textContent === '入力待ち'"
    );
    await evaluate(`document.querySelector('#prompt').value = '/context';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true})); document.querySelector('#send').click()`);
    await waitFor(
      "document.querySelector('#messages').textContent.includes('Context:') && document.querySelector('#run-status').textContent === '入力待ち'"
    );
    await evaluate(`document.querySelector('#prompt').value = '/unknown';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true})); document.querySelector('#send').click()`);
    await waitFor(
      "document.querySelector('#error-message').textContent.includes('このコマンドはプレビューでは利用できません')"
    );
    assert.equal(await evaluate("document.querySelector('#prompt').value"), '/unknown');
    assert.equal(await evaluate("sessionStorage.getItem('acp-local-ide-existing-pending-submission')"), null);
    await evaluate(`window.confirm = () => true; document.querySelector('#prompt').value = '/rename Synthetic command title';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true})); document.querySelector('#send').click()`);
    await waitFor(
      "document.querySelector('#run-status').textContent === '入力待ち' && !document.querySelector('#prompt').value && document.querySelector('#messages').textContent.includes('/rename Synthetic command title')"
    );
    const commandCalls = await evaluate(
      "window.syntheticRequests.filter(request => request.path === '/api/prompt').map(request => JSON.parse(request.body)).filter(body => body.text?.startsWith('/'))"
    );
    assert.deepEqual(
      commandCalls.slice(-4).map((body) => body.text),
      ['/usage', '/context', '/unknown', '/rename Synthetic command title']
    );
    assert.ok(
      commandCalls
        .slice(-4)
        .every((body) => body.target.sessionId === configActive.sessionId && body.target.epoch === configActive.epoch)
    );
    if (process.env.ACP_TEST_FUSION) {
      await waitFor(
        "[...document.querySelector('#model-select').options].some(option => ['$fusion', '$fusion-retry'].includes(option.value)) && !document.querySelector('#model-select').disabled"
      );
      if (
        await evaluate(
          "[...document.querySelector('#model-select').options].some(option => option.value === '$fusion-retry')"
        )
      ) {
        await evaluate(`document.querySelector('#model-select').value = '$fusion-retry';
        document.querySelector('#model-select').dispatchEvent(new Event('change', {bubbles:true}))`);
        await waitFor(
          "[...document.querySelector('#model-select').options].some(option => option.value === '$fusion')"
        );
      }
      await evaluate(`window.fetchBeforeFusionProbe = window.fetch; window.failFusionProbe = true;
      window.fetch = function(route, options) {
        if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/cli-features' && window.failFusionProbe) {
          window.failFusionProbe = false;
          return Promise.resolve(new Response(JSON.stringify({error:'synthetic probe failure'}), {status:503}));
        }
        return window.fetchBeforeFusionProbe.apply(this, arguments);
      };
      document.querySelector('#model-select').value = 'demo-sonnet';
      document.querySelector('#model-select').dispatchEvent(new Event('change', {bubbles:true}))`);
      await waitFor(
        "document.querySelector('#context-note').textContent.includes('CLI の Fusion 対応を確認できません') && [...document.querySelector('#model-select').options].some(option => option.value === '$fusion-retry')"
      );
      await evaluate(`document.querySelector('#model-select').value = '$fusion-retry';
      document.querySelector('#model-select').dispatchEvent(new Event('change', {bubbles:true}))`);
      await waitFor(
        "[...document.querySelector('#model-select').options].some(option => option.value === '$fusion') && !document.querySelector('#context-note').textContent.includes('CLI の Fusion 対応を確認できません')"
      );
      await evaluate(`window.delayFusionProbe = true;
      window.fetch = function(route, options) {
        if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/cli-features' && window.delayFusionProbe) {
          window.delayFusionProbe = false;
          return new Promise(resolve => { window.releaseFusionProbe = () => resolve(new Response(JSON.stringify({fusionModel:false, fusionTierFlag:false}), {status:200})); });
        }
        return window.fetchBeforeFusionProbe.apply(this, arguments);
      };
      document.querySelector('#model-select').value = 'demo-gpt';
      document.querySelector('#model-select').dispatchEvent(new Event('change', {bubbles:true}))`);
      await waitFor(
        "!!window.releaseFusionProbe && document.querySelector('#model-select').value === 'demo-gpt' && !document.querySelector('#effort-select').disabled"
      );
      await evaluate(`document.querySelector('#effort-select').value = 'high';
      document.querySelector('#effort-select').dispatchEvent(new Event('change', {bubbles:true}))`);
      await waitFor(
        "document.querySelector('#effort-select').value === 'high' && !document.querySelector('#effort-select').disabled"
      );
      await evaluate('window.releaseFusionProbe(); window.fetch = window.fetchBeforeFusionProbe');
      await waitFor(
        "[...document.querySelector('#model-select').options].some(option => option.value === '$fusion') && !document.querySelector('#model-select').disabled"
      );
      const before = await evaluate(`(async () => (await (await fetch('/api/state', {headers:{
      'X-Copilot-Local-Token':window.fixtureToken}})).json()).active)()`);
      const count = await evaluate("window.syntheticRequests.filter(request => request.path === '/api/open').length");
      await evaluate(`window.fusionPrompts = []; window.confirm = message => { window.fusionPrompts.push(message); return false; };
      document.querySelector('#model-select').value = '$fusion';
      document.querySelector('#model-select').dispatchEvent(new Event('change', {bubbles:true}))`);
      await waitFor('window.fusionPrompts.length === 1');
      assert.match(await evaluate('window.fusionPrompts[0]'), /実際に適用されるかは確認できません/);
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/open').length"),
        count
      );
      await evaluate(`window.confirm = () => true; document.querySelector('#model-select').value = '$fusion';
      document.querySelector('#model-select').dispatchEvent(new Event('change', {bubbles:true}))`);
      await waitFor(
        "document.querySelector('#model-select').value === '$fusion-pending' && !document.querySelector('#model-select').disabled && document.querySelector('#effort-select').dataset.configId === '$fusion-tier-restart' && !document.querySelector('#effort-select').disabled"
      );
      assert.match(await evaluate("document.querySelector('#model-select').title"), /ACP確認値: auto.*適用未確認/);
      await evaluate(`document.querySelector('#effort-select').value = 'high';
      document.querySelector('#effort-select').dispatchEvent(new Event('change', {bubbles:true}))`);
      await waitFor(
        "document.querySelector('#effort-select').value === 'high' && !document.querySelector('#effort-select').disabled && document.querySelector('#context-note').textContent.includes('Fusion CLI要求: high')"
      );
      const during = await evaluate(`(async () => (await (await fetch('/api/state', {headers:{
      'X-Copilot-Local-Token':window.fixtureToken}})).json()).active)()`);
      assert.equal(during.rowId, before.rowId);
      assert.equal(during.sessionId, before.sessionId);
      assert.notEqual(during.epoch, before.epoch);
      assert.deepEqual(during.requestedFusion, { tier: 'high' });
      await evaluate(`document.querySelector('#model-select').value = 'demo-gpt';
      document.querySelector('#model-select').dispatchEvent(new Event('change', {bubbles:true}))`);
      await waitFor(
        "document.querySelector('#model-select').value === 'demo-gpt' && !document.querySelector('#model-select').disabled"
      );
      const after = await evaluate(`(async () => (await (await fetch('/api/state', {headers:{
      'X-Copilot-Local-Token':window.fixtureToken}})).json()).active)()`);
      assert.equal(after.rowId, before.rowId);
      assert.equal(after.requestedFusion, null);
      const changes = await evaluate(
        "window.syntheticRequests.filter(request => request.path === '/api/open').map(request => JSON.parse(request.body)).filter(body => body.fusionChange).map(body => body.fusionChange)"
      );
      assert.deepEqual(
        changes.map(({ mode, tier, model }) => ({ mode, ...(mode === 'fusion' ? { tier } : { model }) })),
        [
          { mode: 'fusion', tier: null },
          { mode: 'fusion', tier: 'high' },
          { mode: 'model', model: 'demo-gpt' }
        ]
      );
      console.log('Isolated Fusion probe failure, retry, stale revision and same-session restarts succeeded.');
    }
    if (!process.env.ACP_TEST_FUSION_ONLY) {
      await evaluate("document.querySelector('#diff-toggle').click()");
      await waitFor(
        "document.querySelector('#diff-output').textContent.includes('+working synthetic content') && document.querySelector('#untracked-list').textContent.includes('untracked.txt')"
      );
      assert.equal(await evaluate("document.querySelector('#diff-note').textContent"), '');
      assert.equal(await evaluate("document.querySelector('#rust-diff-boundary')"), null);
      await evaluate(
        "[...document.querySelectorAll('#untracked-list button')].find(button => button.textContent === 'untracked.txt').click()"
      );
      await waitFor("document.querySelector('#untracked-preview').textContent.includes('untracked synthetic content')");
      await evaluate(`document.querySelector('#diff-scope').value = 'staged';
    document.querySelector('#diff-scope').dispatchEvent(new Event('change', {bubbles:true}))`);
      await waitFor("document.querySelector('#diff-output').textContent.includes('+staged synthetic content')");
      await evaluate(`document.querySelector('#diff-base').value = 'HEAD~1';
    document.querySelector('#diff-scope').value = 'branch';
    document.querySelector('#diff-scope').dispatchEvent(new Event('change', {bubbles:true}))`);
      await waitFor("document.querySelector('#diff-output').textContent.includes('+committed synthetic content')");
      const branchReviews =
        await evaluate(`window.syntheticRequests.filter(request => request.path === '/api/git/review')
    .map(request => JSON.parse(request.body)).filter(body => body.scope === 'branch')`);
      assert.ok(
        branchReviews.some(
          (body) =>
            body.path === 'tracked.txt' &&
            /^[a-f0-9]{40,64}$/.test(body.base) &&
            /^[a-f0-9]{40,64}$/.test(body.expectedHead)
        )
      );
      await evaluate(`(() => {
    const original = window.fetch;
    window.fetch = async function (input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/git/review' && JSON.parse(options.body).scope === 'working' && !window.heldReview) {
        window.heldReview = true;
        const response = await original.apply(this, arguments);
        await new Promise(resolve => { window.releaseReview = resolve; });
        return response;
      }
      return original.apply(this, arguments);
    };
    document.querySelector('#diff-scope').value = 'working';
    document.querySelector('#diff-scope').dispatchEvent(new Event('change', {bubbles:true}));
  })()`);
      await waitFor("typeof window.releaseReview === 'function'");
      await evaluate(`document.querySelector('#diff-scope').value = 'staged';
    document.querySelector('#diff-scope').dispatchEvent(new Event('change', {bubbles:true}))`);
      await waitFor("document.querySelector('#diff-output').textContent.includes('+staged synthetic content')");
      await evaluate('window.releaseReview()');
      await sleep(200);
      assert.equal(
        await evaluate("document.querySelector('#diff-output').textContent.includes('+working synthetic content')"),
        false
      );
      await evaluate(`(() => {
    const original = window.fetch;
    window.fetch = function (input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/git/review' && JSON.parse(options.body).path === 'tracked.txt') {
        window.fetch = original;
        return Promise.resolve(new Response(JSON.stringify({error:'synthetic review failure'}), {
          status: 400, headers:{'Content-Type':'application/json'} }));
      }
      return original.apply(this, arguments);
    };
    document.querySelector('#refresh-diff').click();
  })()`);
      await waitFor("document.querySelector('#diff-note').textContent.includes('synthetic review failure')");
      assert.match(await evaluate("document.querySelector('#diff-note').textContent"), /1 件の差分を表示できません/);
      assert.equal(await evaluate("document.querySelector('#copy-diff').disabled"), true);
      assert.equal(git('status', '--porcelain=v1'), gitStatus);
      assert.equal(await fs.readFile(path.join(setup.workspace, 'tracked.txt'), 'utf8'), 'working synthetic content\n');
      await evaluate("document.querySelector('#inspector-close').click()");
      const enterReferenceDraft = (draft) =>
        evaluate(`(() => {
          const input = document.querySelector('#prompt');
          input.value = ${JSON.stringify(draft)};
          input.focus();
          input.setSelectionRange(input.value.length, input.value.length);
          input.dispatchEvent(new Event('input', {bubbles:true}));
        })()`);
      const mentionSearchCount = () =>
        evaluate("window.syntheticRequests.filter(request => request.path === '/api/files/search').length");
      const selectReference = async (index, expectedCount) => {
        const name = `synthetic-files/file-00${index}.txt`;
        await enterReferenceDraft(`@${name}`);
        const candidate = `[...document.querySelectorAll('#rust-mention-results button')].find(button => button.textContent === ${JSON.stringify(name)})`;
        await waitFor(`Boolean(${candidate})`);
        await evaluate(`${candidate}.click()`);
        await waitFor(`document.querySelector('#rust-reference-list').children.length === ${expectedCount}`);
      };
      for (let index = 0; index < 8; index++) await selectReference(index, index + 1);
      const searchesAtLimit = await mentionSearchCount();
      await enterReferenceDraft('@synthetic-files/file-008.txt');
      await waitFor(
        "!document.querySelector('#rust-mentions').hidden && document.querySelector('#rust-mention-status').textContent === 'ファイル参照は8件までです。'"
      );
      assert.equal(await evaluate("document.querySelector('#rust-mention-results').childElementCount"), 0);
      assert.equal(
        await evaluate(`(() => {
          const notice = document.querySelector('#rust-mention-status').getBoundingClientRect();
          const removeButtons = [...document.querySelectorAll('#rust-reference-list button')];
          return removeButtons.every(button => button.getBoundingClientRect().bottom <= notice.top);
        })()`),
        true
      );
      await sleep(300);
      assert.equal(await mentionSearchCount(), searchesAtLimit);
      for (const draft of ['mail@example.test', '@', 'plain text']) {
        await enterReferenceDraft(draft);
        assert.equal(await evaluate("document.querySelector('#rust-mentions').hidden"), true);
      }
      await sleep(300);
      assert.equal(await mentionSearchCount(), searchesAtLimit);
      await enterReferenceDraft('@synthetic-files/file-008.txt');
      await evaluate("document.querySelector('.rust-reference:last-child button').click()");
      assert.equal(await evaluate("document.querySelector('#rust-mentions').hidden"), true);
      await selectReference(8, 8);
      assert.equal(await mentionSearchCount(), searchesAtLimit + 1);
      await evaluate(
        "while (document.querySelector('#rust-reference-list button')) document.querySelector('#rust-reference-list button').click()"
      );
      const referenceLimit = 1024 * 1024;
      const atLimitPath = path.join(setup.workspace, 'reference-at-limit.txt');
      const overLimitPath = path.join(setup.workspace, 'reference-over-limit.txt');
      await fs.writeFile(atLimitPath, Buffer.alloc(referenceLimit, 0x61));
      await fs.writeFile(overLimitPath, Buffer.alloc(referenceLimit + 1, 0x61));
      await enterReferenceDraft('@reference-at-limit');
      await waitFor("document.querySelector('#rust-mention-results button')?.textContent === 'reference-at-limit.txt'");
      await evaluate("document.querySelector('#rust-mention-results button').click()");
      await waitFor(
        "document.querySelector('#rust-reference-list .rust-reference > span')?.textContent === 'reference-at-limit.txt'"
      );
      const overLimitDraft = '入力済みの本文 @reference-over-limit';
      await enterReferenceDraft(overLimitDraft);
      await waitFor(
        "document.querySelector('#rust-mention-results button')?.textContent === 'reference-over-limit.txt'"
      );
      await evaluate("document.querySelector('#rust-mention-results button').click()");
      await waitFor(
        "document.querySelector('#error-dialog').open && document.querySelector('#error-message').textContent.includes('読み取り上限（1 MiB）')"
      );
      assert.equal(await evaluate("document.querySelector('#prompt').value"), overLimitDraft);
      assert.deepEqual(
        await evaluate(
          "[...document.querySelectorAll('#rust-reference-list .rust-reference > span')].map(node => node.textContent)"
        ),
        ['reference-at-limit.txt']
      );
      await evaluate(
        "document.querySelector('#dismiss-error').click(); document.querySelector('#rust-reference-list button').click()"
      );
      await Promise.all([fs.unlink(atLimitPath), fs.unlink(overLimitPath)]);
      await enterReferenceDraft('');
      const searchReference = async () => {
        await evaluate(`(() => { const input = document.querySelector('#prompt'); input.value = '@reference-synthetic';
      input.focus(); input.setSelectionRange(input.value.length, input.value.length);
      input.dispatchEvent(new Event('input', {bubbles:true})); })()`);
        await waitFor(
          "[...document.querySelectorAll('#rust-mention-results button')].some(b => b.textContent === 'reference-synthetic.txt')"
        );
      };
      await searchReference();
      const promptCountBeforeComposition = await evaluate(
        "window.syntheticRequests.filter(request => request.path === '/api/prompt').length"
      );
      assert.equal(
        await evaluate(`(() => {
    const input = document.querySelector('#prompt');
    input.dispatchEvent(new CompositionEvent('compositionstart', {bubbles:true}));
    const key = new KeyboardEvent('keydown', {key:'Enter', ctrlKey:true, bubbles:true, cancelable:true});
    input.dispatchEvent(key);
    return key.defaultPrevented;
  })()`),
        false
      );
      await sleep(250);
      assert.equal(await evaluate("document.querySelector('#prompt').value"), '@reference-synthetic');
      assert.equal(await evaluate("document.querySelector('#rust-mentions').hidden"), true);
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/prompt').length"),
        promptCountBeforeComposition
      );
      await evaluate(
        "document.querySelector('#prompt').dispatchEvent(new CompositionEvent('compositionend', {bubbles:true}))"
      );
      await waitFor(
        "[...document.querySelectorAll('#rust-mention-results button')].some(b => b.textContent === 'reference-synthetic.txt')"
      );
      await evaluate(`(() => {
    const original = window.fetch;
    window.fetch = async function(input, options) {
      if (new URL(typeof input === 'string' ? input : input.url, location.href).pathname === '/api/files/read' &&
          JSON.parse(options.body).path === 'reference-synthetic.txt') {
        window.fetch = original; const response = await original.apply(this, arguments);
        await new Promise(resolve => { window.releaseMentionRead = resolve; }); return response;
      }
      return original.apply(this, arguments);
    };
    document.querySelector('#rust-mention-results button').click();
  })()`);
      await waitFor("typeof window.releaseMentionRead === 'function'");
      await evaluate(
        "document.querySelector('#prompt').value = 'changed'; document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true})); window.releaseMentionRead()"
      );
      await sleep(200);
      assert.equal(await evaluate("document.querySelector('#rust-reference-list').textContent"), '');
      await searchReference();
      await evaluate("document.querySelector('#rust-mention-results button').click()");
      await waitFor("document.querySelector('#rust-reference-list').textContent.includes('reference-synthetic.txt')");
      assert.equal(await evaluate("document.querySelector('#rust-reference-status').textContent"), '');
      assert.equal(await evaluate("document.querySelector('#prompt').value"), '');
      await evaluate('window.beforeReferenceReload = true');
      await command('Page.reload');
      await submitFixtureLogin(evaluate, setup);
      await waitFor(
        "!window.beforeReferenceReload && document.querySelector('#rust-reference-list')?.textContent === '' && document.querySelector('#run-status')?.textContent === '入力待ち'"
      );
      assert.equal(await evaluate("document.querySelector('#prompt').value"), '');
      await searchReference();
      await evaluate("document.querySelector('#rust-mention-results button').click()");
      await waitFor("document.querySelector('#rust-reference-list').textContent.includes('reference-synthetic.txt')");
      await evaluate(`document.querySelector('#prompt').value = '/diff'; document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}));
    window.promptCountBeforeReferenceCommand = window.syntheticRequests.filter(r => r.path === '/api/prompt').length; document.querySelector('#send').click()`);
      await waitFor("document.querySelector('#error-message').textContent.includes('ファイル参照を付けたコマンド')");
      assert.equal(
        await evaluate("window.syntheticRequests.filter(r => r.path === '/api/prompt').length"),
        await evaluate('window.promptCountBeforeReferenceCommand')
      );
      await fs.writeFile(path.join(setup.workspace, 'reference-synthetic.txt'), 'changed reference content\n');
      await evaluate(
        `document.querySelector('#prompt').value = 'reference-check'; document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true})); document.querySelector('#send').click()`
      );
      await waitFor(
        "document.querySelector('#error-message').textContent.includes('選択したファイルが変更されたため送信しませんでした')"
      );
      assert.equal(await evaluate("sessionStorage.getItem('acp-local-ide-existing-pending-submission')"), null);
      assert.match(
        await evaluate("document.querySelector('#rust-reference-list').textContent"),
        /reference-synthetic.txt/
      );
      await evaluate("document.querySelector('#rust-reference-list button').click()");
      await searchReference();
      await evaluate("document.querySelector('#rust-mention-results button').click()");
      await waitFor("document.querySelector('#rust-reference-list').textContent.includes('reference-synthetic.txt')");
      await evaluate(`window.confirm = () => true; document.querySelector('#prompt').value = 'reference-check';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true})); document.querySelector('#send').click()`);
      await waitFor(
        "document.querySelector('#messages').textContent.includes('resource_link') && document.querySelector('#rust-references').hidden && document.querySelector('#run-status').textContent === '入力待ち'"
      );
      const refPrompt = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(r => r.path === '/api/prompt').body)"
      );
      assert.equal(refPrompt.references.length, 1);
      assert.equal(refPrompt.references[0].path, 'reference-synthetic.txt');
      assert.match(refPrompt.references[0].version, /^[a-f0-9]{64}$/);
      assert.equal(JSON.stringify(refPrompt).includes('changed reference content'), false);
      assert.equal(
        await evaluate("document.querySelector('#messages').textContent.includes('changed reference content')"),
        false
      );
      await searchReference();
      await evaluate("document.querySelector('#rust-mention-results button').click()");
      await waitFor("document.querySelector('#rust-reference-list').textContent.includes('reference-synthetic.txt')");
      await evaluate(`window.beforeLostReferenceFetch = window.fetch;
    window.fetch = async function(route, options) {
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/prompt') { await window.beforeLostReferenceFetch.apply(this, arguments); throw new Error('lost reference response'); }
      return window.beforeLostReferenceFetch.apply(this, arguments);
    };
    document.querySelector('#prompt').value = 'reference-check'; document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#send').click()`);
      await waitFor(
        "document.querySelector('#error-message').textContent.includes('lost reference response') && document.querySelector('#run-status').textContent === '入力待ち'"
      );
      const lostReferenceId = await evaluate(
        "JSON.parse(sessionStorage.getItem('acp-local-ide-existing-pending-submission')).operationId"
      );
      await evaluate('window.beforeReferenceReload = true');
      await command('Page.reload');
      await submitFixtureLogin(evaluate, setup);
      await waitFor(
        "!window.beforeReferenceReload && document.querySelector('#rust-reference-list')?.textContent === '' && document.querySelector('#run-status')?.textContent === '入力待ち'"
      );
      await searchReference();
      await evaluate("document.querySelector('#rust-mention-results button').click()");
      await waitFor("document.querySelector('#rust-reference-list').textContent.includes('reference-synthetic.txt')");
      await evaluate(
        `document.querySelector('#prompt').value = 'reference-check'; document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}))`
      );
      await waitFor("!document.querySelector('#send').disabled");
      await evaluate("document.querySelector('#send').click()");
      await waitFor(
        "document.querySelector('#error-message').textContent.includes('実行・完了を意味しません') && document.querySelector('#rust-references').hidden"
      );
      assert.equal(
        await evaluate("JSON.parse(window.syntheticRequests.findLast(r => r.path === '/api/prompt').body).operationId"),
        lostReferenceId
      );
      await evaluate(
        "document.querySelector('#prompt').value = ''; document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}))"
      );
      await fs.writeFile(path.join(setup.workspace, 'reference-synthetic.txt'), 'saved reference content\n');
      await evaluate("document.querySelector('#rust-files-toggle').click()");
      await waitFor(
        "[...document.querySelectorAll('#rust-files-list button')].some(b => b.textContent === '▸ synthetic-files')"
      );
      assert.equal(await evaluate("document.querySelector('#rust-files-boundary')"), null);
      await evaluate(
        "[...document.querySelectorAll('#rust-files-list button')].find(b => b.textContent === '▸ synthetic-files').click()"
      );
      await waitFor(
        "document.querySelector('#rust-files-path').textContent === 'synthetic-files' && document.querySelector('#rust-files-list [data-more]')"
      );
      await evaluate("document.querySelector('#rust-files-list [data-more]').click()");
      await waitFor(
        "[...document.querySelectorAll('#rust-files-list button')].some(b => b.textContent === 'file-104.txt')"
      );
      assert.equal(
        await evaluate(
          "[...document.querySelectorAll('#rust-files-list button')].find(b => b.textContent.includes('link.txt')).disabled"
        ),
        true
      );
      await evaluate(
        "[...document.querySelectorAll('#rust-files-list button')].find(b => b.textContent === 'file-000.txt').click()"
      );
      await waitFor(
        "!document.querySelector('#rust-file-editor').hidden && document.querySelector('#rust-file-text').value === 'synthetic 0\\n'"
      );
      await evaluate(`document.querySelector('#rust-file-text').value = 'edited synthetic text\\n';
    document.querySelector('#rust-file-text').dispatchEvent(new Event('input', {bubbles:true}))`);
      await waitFor("document.querySelector('#rust-file-status').textContent.includes('下書きを保存しました')");
      assert.equal(
        await fs.readFile(path.join(setup.workspace, 'synthetic-files', 'file-000.txt'), 'utf8'),
        'synthetic 0\n'
      );
      await evaluate("document.querySelector('#rust-file-save').click()");
      await waitFor("document.querySelector('#rust-file-status').textContent.includes('ファイルを保存しました')");
      assert.equal(
        await fs.readFile(path.join(setup.workspace, 'synthetic-files', 'file-000.txt'), 'utf8'),
        'edited synthetic text\n'
      );
      await evaluate(`(() => {
    const original = window.fetch;
    window.fetch = async function(input, options) {
      if (new URL(typeof input === 'string' ? input : input.url, location.href).pathname === '/api/files/read' &&
          JSON.parse(options.body).path === 'synthetic-files/file-001.txt') {
        window.fetch = original;
        const response = await original.apply(this, arguments);
        await new Promise(resolve => { window.releaseFileRead = resolve; });
        return response;
      }
      return original.apply(this, arguments);
    };
    [...document.querySelectorAll('#rust-files-list button')].find(b => b.textContent === 'file-001.txt').click();
  })()`);
      await waitFor("typeof window.releaseFileRead === 'function'");
      await evaluate(
        "[...document.querySelectorAll('#rust-files-list button')].find(b => b.textContent === 'file-104.txt').click()"
      );
      await waitFor(
        "!document.querySelector('#rust-file-editor').hidden && document.querySelector('#rust-file-text').value === 'synthetic 104\\n'"
      );
      await evaluate('window.releaseFileRead()');
      await sleep(200);
      assert.equal(await evaluate("document.querySelector('#rust-file-text').value"), 'synthetic 104\n');
      await evaluate(`document.querySelector('#rust-file-text').value = 'conflicting draft\\n';
    document.querySelector('#rust-file-text').dispatchEvent(new Event('input', {bubbles:true}))`);
      await waitFor("document.querySelector('#rust-file-status').textContent.includes('下書きを保存しました')");
      await fs.writeFile(path.join(setup.workspace, 'synthetic-files', 'file-104.txt'), 'external change\n');
      await evaluate("window.confirm = () => true; document.querySelector('#rust-file-save').click()");
      await waitFor(
        "document.querySelector('#rust-file-text').readOnly && document.querySelector('#rust-file-status').textContent.includes('保存結果は未確認')"
      );
      assert.equal(
        await fs.readFile(path.join(setup.workspace, 'synthetic-files', 'file-104.txt'), 'utf8'),
        'external change\n'
      );
      await evaluate("document.querySelector('#rust-file-recover').click()");
      await waitFor("document.querySelector('#rust-file-recover').textContent.includes('確認して')");
      await evaluate("document.querySelector('#rust-file-recover').click()");
      await waitFor(
        "!document.querySelector('#rust-file-text').readOnly && document.querySelector('#rust-file-disk').textContent === 'external change\\n'"
      );
      assert.equal(await evaluate("document.querySelector('#rust-file-save').disabled"), true);
      await evaluate("document.querySelector('#rust-file-rebase').click()");
      await waitFor("document.querySelector('#rust-file-status').textContent.includes('準備ができました')");
      assert.equal(
        await fs.readFile(path.join(setup.workspace, 'synthetic-files', 'file-104.txt'), 'utf8'),
        'external change\n'
      );
      await evaluate("document.querySelector('#rust-file-save').click()");
      await waitFor("document.querySelector('#rust-file-status').textContent.includes('ファイルを保存しました')");
      assert.equal(
        await fs.readFile(path.join(setup.workspace, 'synthetic-files', 'file-104.txt'), 'utf8'),
        'conflicting draft\n'
      );
      await evaluate("document.querySelector('#rust-file-delete').click()");
      await waitFor("document.querySelector('#rust-file-title').textContent.includes('下書きを削除しました')");
      assert.equal(
        await fs.readFile(path.join(setup.workspace, 'synthetic-files', 'file-104.txt'), 'utf8'),
        'conflicting draft\n'
      );
      await evaluate(
        "[...document.querySelectorAll('#rust-files-list button')].find(b => b.textContent === 'file-002.txt').click()"
      );
      await waitFor(
        "!document.querySelector('#rust-file-editor').hidden && document.querySelector('#rust-file-text').value === '\\uFEFFfirst\\nsecond\\n'"
      );
      await evaluate(`document.querySelector('#rust-file-text').value = '\\uFEFFchanged\\nsecond\\n';
    document.querySelector('#rust-file-text').dispatchEvent(new Event('input', {bubbles:true}))`);
      await waitFor("document.querySelector('#rust-file-status').textContent.includes('下書きを保存しました')");
      await evaluate("document.querySelector('#rust-file-save').click()");
      await waitFor("document.querySelector('#rust-file-status').textContent.includes('ファイルを保存しました')");
      assert.equal(
        await fs.readFile(path.join(setup.workspace, 'synthetic-files', 'file-002.txt'), 'utf8'),
        '\uFEFFchanged\r\nsecond\r\n'
      );
      await evaluate(
        "[...document.querySelectorAll('#rust-files-list button')].find(b => b.textContent === 'file-003.txt').click()"
      );
      await waitFor(
        "document.querySelector('#rust-file-title').textContent.includes('混在した改行') && !document.querySelector('#rust-file-content').hidden"
      );
      assert.equal(await evaluate("document.querySelector('#rust-file-editor').hidden"), true);
      assert.equal(
        await fs.readFile(path.join(setup.workspace, 'synthetic-files', 'file-003.txt'), 'utf8'),
        'first\r\nsecond\n'
      );
      await evaluate(
        "[...document.querySelectorAll('#rust-files-list button')].find(b => b.textContent === 'file-004.txt').click()"
      );
      await waitFor(
        "!document.querySelector('#rust-file-editor').hidden && document.querySelector('#rust-file-text').value === 'synthetic 4\\n'"
      );
      await evaluate(`window.originalFileFetch = window.fetch;
    window.fetch = async function (input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/drafts/write' && JSON.parse(options.body).path === 'synthetic-files/file-004.txt') {
        window.fetch = window.originalFileFetch;
        await window.originalFileFetch.apply(this, arguments);
        throw new Error('synthetic lost draft response');
      }
      return window.originalFileFetch.apply(this, arguments);
    };
    document.querySelector('#rust-file-text').value = 'lost response draft\\n';
    document.querySelector('#rust-file-text').dispatchEvent(new Event('input', {bubbles:true}))`);
      await waitFor(
        "document.querySelector('#rust-file-text').readOnly && document.querySelector('#rust-file-status').textContent.includes('保存結果が未確認')"
      );
      assert.equal(
        await fs.readFile(path.join(setup.workspace, 'synthetic-files', 'file-004.txt'), 'utf8'),
        'synthetic 4\n'
      );
      await evaluate("document.querySelector('#rust-file-recover').click()");
      await waitFor("document.querySelector('#rust-file-disk').textContent.includes('lost response draft')");
      await evaluate("document.querySelector('#rust-file-recover').click()");
      await waitFor(
        "!document.querySelector('#rust-file-text').readOnly && document.querySelector('#rust-file-status').textContent.includes('復元しました')"
      );
      assert.equal(await evaluate("document.querySelector('#rust-file-text').value"), 'lost response draft\n');
      await evaluate(
        "[...document.querySelectorAll('#rust-files-list button')].find(b => b.textContent === 'file-005.txt').click()"
      );
      await waitFor(
        "!document.querySelector('#rust-file-editor').hidden && document.querySelector('#rust-file-text').value === 'synthetic 5\\n'"
      );
      await evaluate(`window.originalFileSetItem = Storage.prototype.setItem;
    Storage.prototype.setItem = function (key, value) {
      if (key.startsWith('acp-local-ide-existing-file:')) throw new Error('synthetic file storage failure');
      return window.originalFileSetItem.call(this, key, value);
    };
    document.querySelector('#rust-file-text').value = 'storage failure draft\\n';
    document.querySelector('#rust-file-text').dispatchEvent(new Event('input', {bubbles:true}))`);
      await waitFor(
        "document.querySelector('#rust-file-text').readOnly && document.querySelector('#rust-file-status').textContent.includes('一時保存に失敗')"
      );
      assert.equal(await evaluate("document.querySelector('#rust-file-text').value"), 'storage failure draft\n');
      assert.equal(
        await fs.readFile(path.join(setup.workspace, 'synthetic-files', 'file-005.txt'), 'utf8'),
        'synthetic 5\n'
      );
      await evaluate(`Storage.prototype.setItem = window.originalFileSetItem;
    [...document.querySelectorAll('#rust-files-list button')].find(b => b.textContent === 'file-006.txt').click()`);
      await waitFor("document.querySelector('#rust-file-text').value === 'synthetic 6\\n'");
      await evaluate(
        "[...document.querySelectorAll('#rust-files-list button')].find(b => b.textContent === 'file-005.txt').click()"
      );
      await waitFor(
        "document.querySelector('#rust-file-text').value === 'storage failure draft\\n' && document.querySelector('#rust-file-text').readOnly"
      );
      await evaluate("document.querySelector('#rust-file-recover').click()");
      await waitFor("document.querySelector('#rust-file-recover').textContent.includes('確認して')");
      await evaluate("document.querySelector('#rust-file-recover').click()");
      await waitFor(
        "!document.querySelector('#rust-file-text').readOnly && document.querySelector('#rust-file-status').textContent.includes('復元しました')"
      );
      assert.equal(
        await fs.readFile(path.join(setup.workspace, 'synthetic-files', 'file-005.txt'), 'utf8'),
        'synthetic 5\n'
      );
      await evaluate(`(async () => {
    const token = window.fixtureToken;
    const headers = {'X-Copilot-Local-Token':token, 'Content-Type':'application/json'};
    const state = await (await fetch('/api/state', {headers})).json();
    const workspace = state.workspaces.find(row => row.path === state.active.cwd);
    window.fileTestBody = path => ({target:{sessionId:state.active.sessionId, epoch:state.active.epoch}, workspaceId:workspace.id, path:'synthetic-files/' + path});
    window.fileTestApi = async (route, body) => {
      const response = await fetch(route, {method:'POST', headers, body:JSON.stringify(body)});
      if (!response.ok) throw new Error('test API ' + response.status + ': ' + await response.text());
      return response.json();
    };
    window.fileTestKey = path => 'acp-local-ide-existing-file:' + JSON.stringify([state.active.agentProfileId, state.active.rowId, state.active.sessionId, workspace.id, 'synthetic-files/' + path]);
  })()`);
      await evaluate(
        "[...document.querySelectorAll('#rust-files-list button')].find(b => b.textContent === 'file-006.txt').click()"
      );
      await waitFor(
        "document.querySelector('#rust-file-text').value === 'synthetic 6\\n' && !document.querySelector('#rust-file-text').readOnly"
      );
      await evaluate(`(async () => {
    const body = window.fileTestBody('file-006.txt');
    const file = await window.fileTestApi('/api/files/read', body);
    await window.fileTestApi('/api/drafts/write', {...body, text:'other tab draft\\n', baseVersion:file.version, expectedRevision:null});
    document.querySelector('#rust-file-text').value = 'this tab draft\\n';
    document.querySelector('#rust-file-text').dispatchEvent(new Event('input', {bubbles:true}));
  })()`);
      await waitFor(
        "document.querySelector('#rust-file-text').readOnly && document.querySelector('#rust-file-status').textContent.includes('競合')"
      );
      await evaluate("document.querySelector('#rust-file-recover').click()");
      await waitFor("document.querySelector('#rust-file-disk').textContent.includes('other tab draft')");
      assert.equal(await evaluate("document.querySelector('#rust-file-text').value"), 'this tab draft\n');
      await evaluate("document.querySelector('#rust-file-recover').click()");
      await waitFor(
        "!document.querySelector('#rust-file-text').readOnly && document.querySelector('#rust-file-status').textContent.includes('復元しました')"
      );
      assert.equal(
        (await evaluate("window.fileTestApi('/api/drafts/read', window.fileTestBody('file-006.txt'))")).draft.text,
        'this tab draft\n'
      );
      assert.equal(
        await fs.readFile(path.join(setup.workspace, 'synthetic-files', 'file-006.txt'), 'utf8'),
        'synthetic 6\n'
      );
      await evaluate(
        "[...document.querySelectorAll('#rust-files-list button')].find(b => b.textContent === 'file-007.txt').click()"
      );
      await waitFor("document.querySelector('#rust-file-text').value === 'synthetic 7\\n'");
      await evaluate(`window.originalFileFetch = window.fetch;
    window.fetch = async function (input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/drafts/write' && JSON.parse(options.body).path === 'synthetic-files/file-007.txt') {
        window.fetch = window.originalFileFetch;
        const response = await window.originalFileFetch.apply(this, arguments);
        await new Promise(resolve => { window.releaseFileDraft = resolve; });
        return response;
      }
      return window.originalFileFetch.apply(this, arguments);
    };
    document.querySelector('#rust-file-text').value = 'delayed draft\\n';
    document.querySelector('#rust-file-text').dispatchEvent(new Event('input', {bubbles:true}))`);
      await waitFor("typeof window.releaseFileDraft === 'function'");
      await evaluate(
        "[...document.querySelectorAll('#rust-files-list button')].find(b => b.textContent === 'file-008.txt').click()"
      );
      await waitFor("document.querySelector('#rust-file-text').value === 'synthetic 8\\n'");
      await evaluate(
        "[...document.querySelectorAll('#rust-files-list button')].find(b => b.textContent === 'file-007.txt').click()"
      );
      await waitFor(
        "document.querySelector('#rust-file-editor').hidden && document.querySelector('#rust-file-title').textContent.includes('読み込み中')"
      );
      await evaluate('window.releaseFileDraft()');
      await waitFor(
        "!document.querySelector('#rust-file-editor').hidden && document.querySelector('#rust-file-text').value === 'delayed draft\\n'"
      );
      assert.equal(
        await fs.readFile(path.join(setup.workspace, 'synthetic-files', 'file-007.txt'), 'utf8'),
        'synthetic 7\n'
      );
      await evaluate(`sessionStorage.setItem(window.fileTestKey('file-009.txt'), '{');
    [...document.querySelectorAll('#rust-files-list button')].find(b => b.textContent === 'file-009.txt').click()`);
      await waitFor(
        "document.querySelector('#rust-file-text').readOnly && document.querySelector('#rust-file-recover').textContent.includes('破棄')"
      );
      await evaluate("window.confirm = () => false; document.querySelector('#rust-file-recover').click()");
      assert.equal(await evaluate("sessionStorage.getItem(window.fileTestKey('file-009.txt'))"), '{');
      await evaluate("window.confirm = () => true; document.querySelector('#rust-file-recover').click()");
      await waitFor("!document.querySelector('#rust-file-text').readOnly");
      assert.equal(await evaluate("sessionStorage.getItem(window.fileTestKey('file-009.txt'))"), null);
      await evaluate(
        "[...document.querySelectorAll('#rust-files-list button')].find(b => b.textContent === 'file-010.txt').click()"
      );
      await waitFor("document.querySelector('#rust-file-text').value === 'synthetic 10\\n'");
      await evaluate(`document.querySelector('#rust-file-text').value = 'saved before disappearance\\n';
    document.querySelector('#rust-file-text').dispatchEvent(new Event('input', {bubbles:true}))`);
      await waitFor("document.querySelector('#rust-file-status').textContent.includes('下書きを保存しました')");
      await evaluate(`sessionStorage.setItem(window.fileTestKey('file-010.txt'), JSON.stringify({
    text:'unsaved tab copy\\n', baseVersion:null, revision:null
  }))`);
      await fs.unlink(path.join(setup.workspace, 'synthetic-files', 'file-010.txt'));
      await evaluate(
        "[...document.querySelectorAll('#rust-files-list button')].find(b => b.textContent === 'file-010.txt').click()"
      );
      await waitFor(
        "document.querySelector('#rust-file-title').textContent.includes('読み取れません') && document.querySelector('#rust-file-content').textContent.includes('saved before disappearance') && document.querySelector('#rust-file-content').textContent.includes('unsaved tab copy')"
      );
      assert.equal(await evaluate("document.querySelector('#rust-file-editor').hidden"), true);
      assert.notEqual(await evaluate("sessionStorage.getItem(window.fileTestKey('file-010.txt'))"), null);
      await evaluate("document.querySelector('#rust-files-refresh').click()");
      await waitFor(
        "[...document.querySelectorAll('#rust-files-list button')].some(b => b.textContent === 'file-009.txt') && ![...document.querySelectorAll('#rust-files-list button')].some(b => b.textContent === 'file-010.txt')"
      );
      await evaluate(`(async () => {
    for (let i = 0; i < 101; i++) {
      const body = window.fileTestBody('listing-' + String(i).padStart(3, '0'));
      await window.fileTestApi('/api/drafts/write', {...body, text:'listing test', baseVersion:null, expectedRevision:null});
    }
    window.originalDraftListFetch = window.fetch;
    window.fetch = async function(input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/drafts/list') {
        window.fetch = window.originalDraftListFetch;
        const response = await window.originalDraftListFetch.apply(this, arguments);
        await new Promise(resolve => { window.releaseDraftList = resolve; });
        return response;
      }
      return window.originalDraftListFetch.apply(this, arguments);
    };
    document.querySelector('#rust-drafts-refresh').click();
  })()`);
      await waitFor("typeof window.releaseDraftList === 'function'");
      await evaluate("document.querySelector('#rust-drafts-refresh').click()");
      await waitFor(
        "document.querySelectorAll('#rust-drafts-list button').length === 100 && !document.querySelector('#rust-drafts-more').hidden"
      );
      await evaluate('window.releaseDraftList()');
      await sleep(100);
      assert.equal(await evaluate("document.querySelectorAll('#rust-drafts-list button').length"), 100);
      await evaluate("document.querySelector('#rust-drafts-more').click()");
      await waitFor(
        "document.querySelector('#rust-drafts-more').hidden && [...document.querySelectorAll('#rust-drafts-list button')].some(b => b.textContent === 'synthetic-files/listing-100')"
      );
      await evaluate(
        "[...document.querySelectorAll('#rust-drafts-list button')].find(b => b.textContent === 'synthetic-files/file-010.txt').click()"
      );
      await waitFor(
        "document.querySelector('#rust-file-title').textContent.includes('読み取れません') && document.querySelector('#rust-file-content').textContent.includes('saved before disappearance')"
      );
      await evaluate(`window.originalInvalidDraftListFetch = window.fetch;
    window.fetch = function(input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/drafts/list') {
        window.fetch = window.originalInvalidDraftListFetch;
        return Promise.resolve(new Response(JSON.stringify({entries:[{path:'../outside', revision:1}], nextAfter:null}),
          {status:200, headers:{'Content-Type':'application/json'}}));
      }
      return window.originalInvalidDraftListFetch.apply(this, arguments);
    };
    document.querySelector('#rust-drafts-refresh').click()`);
      await waitFor("document.querySelector('#rust-drafts-status').textContent.includes('確認できません')");
      assert.equal(await evaluate("document.querySelectorAll('#rust-drafts-list button').length"), 0);
      await evaluate(`window.originalClosingDraftListFetch = window.fetch;
    window.fetch = async function(input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/drafts/list') {
        window.fetch = window.originalClosingDraftListFetch;
        const response = await window.originalClosingDraftListFetch.apply(this, arguments);
        await new Promise(resolve => { window.releaseClosingDraftList = resolve; });
        return response;
      }
      return window.originalClosingDraftListFetch.apply(this, arguments);
    };
    document.querySelector('#rust-drafts-refresh').click()`);
      await waitFor("typeof window.releaseClosingDraftList === 'function'");
      await evaluate("document.querySelector('#rust-files-toggle').click(); window.releaseClosingDraftList()");
      await sleep(100);
      await evaluate("document.querySelector('#rust-files-toggle').click()");
      await waitFor(
        "[...document.querySelectorAll('#rust-files-list button')].some(b => b.textContent === 'file-009.txt')"
      );
      assert.equal(await evaluate("document.querySelectorAll('#rust-drafts-list button').length"), 0);
      await evaluate(`(async () => {
    for (let i = 0; i < 101; i++) {
      await window.fileTestApi('/api/drafts/delete', {...window.fileTestBody('listing-' + String(i).padStart(3, '0')), revision:1});
    }
  })()`);
      await evaluate(`document.querySelector('#rust-file-lookup-path').value = '../outside';
    document.querySelector('.rust-file-lookup').requestSubmit()`);
      await waitFor("document.querySelector('#error-message').textContent.includes('作業場所からの相対パス')");
      await evaluate("document.querySelector('#dismiss-error').click()");
      await evaluate(`document.querySelector('#rust-file-lookup-path').value = 'synthetic-files/file-010.txt';
    document.querySelector('.rust-file-lookup').requestSubmit()`);
      await waitFor(
        "document.querySelector('#rust-file-title').textContent.includes('読み取れません') && document.querySelector('#rust-file-content').textContent.includes('saved before disappearance') && document.querySelector('#rust-file-content').textContent.includes('unsaved tab copy')"
      );
      await evaluate(`document.querySelector('#rust-file-search-query').value = 'file-';
    document.querySelector('#rust-file-search').requestSubmit()`);
      await waitFor(
        "document.querySelectorAll('#rust-file-search-results button').length === 50 && !document.querySelector('#rust-file-search-more').hidden"
      );
      await evaluate(`window.originalInvalidSearchFetch = window.fetch;
    window.fetch = function (input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/files/search') {
        window.fetch = window.originalInvalidSearchFetch;
        return Promise.resolve(new Response(JSON.stringify({
          results:[{path:'../outside', line:null, snippet:null}], nextAfter:null,
          examinedFiles:1, skippedFiles:0, incomplete:false
        }), {status:200, headers:{'Content-Type':'application/json'}}));
      }
      return window.originalInvalidSearchFetch.apply(this, arguments);
    };
    document.querySelector('#rust-file-search-more').click()`);
      await waitFor(
        "document.querySelector('#error-dialog').open && document.querySelector('#error-message').textContent.includes('ファイル検索の順序または内容を確認できません') && !document.querySelector('#rust-file-search-more').hidden"
      );
      assert.equal(await evaluate("document.querySelectorAll('#rust-file-search-results button').length"), 50);
      await evaluate(
        "document.querySelector('#dismiss-error').click(); document.querySelector('#rust-file-search-more').click()"
      );
      await waitFor(
        "document.querySelectorAll('#rust-file-search-results button').length === 100 && !document.querySelector('#rust-file-search-more').hidden"
      );
      await evaluate("document.querySelector('#rust-file-search-more').click()");
      await waitFor(
        "document.querySelectorAll('#rust-file-search-results button').length === 104 && document.querySelector('#rust-file-search-more').hidden"
      );
      await evaluate(
        "[...document.querySelectorAll('#rust-file-search-results button')].find(b => b.textContent === 'synthetic-files/file-099.txt').click()"
      );
      await waitFor("document.querySelector('#rust-file-text').value === 'synthetic 99\\n'");
      await evaluate(`document.querySelector('#rust-file-search-mode').value = 'content';
    document.querySelector('#rust-file-search-mode').dispatchEvent(new Event('change', {bubbles:true}));
    document.querySelector('#rust-file-search-query').value = 'synthetic 99';
    document.querySelector('#rust-file-search-query').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#rust-file-search').requestSubmit()`);
      await waitFor(
        "document.querySelector('#rust-file-search-results').textContent.includes('synthetic-files/file-099.txt:1') && document.querySelector('#rust-file-search-results').textContent.includes('synthetic 99')"
      );
      await evaluate(`document.querySelector('#rust-file-search-query').value = 'shared-needle';
    document.querySelector('#rust-file-search-query').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#rust-file-search').requestSubmit()`);
      await waitFor(
        "document.querySelectorAll('#rust-file-search-results button').length === 50 && !document.querySelector('#rust-file-search-more').hidden"
      );
      await evaluate(`window.beforeDuplicateContentSearch = window.fetch;
    window.fetch = function (input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/files/search') {
        window.fetch = window.beforeDuplicateContentSearch;
        return Promise.resolve(new Response(JSON.stringify({results:[{path:'multi-hit.txt',line:50,snippet:'duplicate',fileVersion:'a'.repeat(64)}],
          nextAfter:null,examinedFiles:1,skippedFiles:0,incomplete:false}),
          {status:200,headers:{'Content-Type':'application/json'}}));
      }
      return window.beforeDuplicateContentSearch.apply(this, arguments);
    };
    document.querySelector('#rust-file-search-more').click()`);
      await waitFor(
        "document.querySelector('#error-dialog').open && document.querySelector('#error-message').textContent.includes('ファイル検索の順序または内容を確認できません') && !document.querySelector('#rust-file-search-more').hidden"
      );
      assert.equal(await evaluate("document.querySelectorAll('#rust-file-search-results button').length"), 50);
      await evaluate(
        "document.querySelector('#dismiss-error').click(); document.querySelector('#rust-file-search-more').click()"
      );
      await waitFor(
        "document.querySelectorAll('#rust-file-search-results button').length === 52 && document.querySelector('#rust-file-search-more').hidden"
      );
      assert.match(
        await evaluate("document.querySelector('#rust-file-search-results button:last-child').textContent"),
        /multi-hit\.txt:52/
      );
      await evaluate("document.querySelector('#rust-file-search-results button:last-child').click()");
      await waitFor(
        "document.querySelector('#rust-file-text').selectionStart === document.querySelector('#rust-file-text').value.indexOf('shared-needle 52') && document.querySelector('#rust-file-status').textContent.includes('52 行目')"
      );
      await evaluate(`document.querySelector('#rust-file-text').value = 'local draft\\n' + document.querySelector('#rust-file-text').value;
    document.querySelector('#rust-file-text').dispatchEvent(new Event('input', {bubbles:true}))`);
      await waitFor("document.querySelector('#rust-file-status').textContent.includes('下書きを保存しました')");
      await evaluate("document.querySelector('#rust-file-search-results button:last-child').click()");
      await waitFor(
        "document.querySelector('#rust-file-status').textContent.includes('下書きの確認が必要なため行へ移動していません')"
      );
      await evaluate(`document.querySelector('#rust-file-text').value = document.querySelector('#rust-file-text').value.replace('local draft\\n', '');
    document.querySelector('#rust-file-text').dispatchEvent(new Event('input', {bubbles:true}))`);
      await waitFor("document.querySelector('#rust-file-status').textContent.includes('下書きを保存しました')");
      await evaluate(`window.originalNavigationFetch = window.fetch;
    window.fetch = async function(input, options) {
      const response = await window.originalNavigationFetch.apply(this, arguments);
      if (new URL(typeof input === 'string' ? input : input.url, location.href).pathname === '/api/files/read') {
        window.fetch = window.originalNavigationFetch;
        await new Promise(resolve => { window.releaseNavigationRead = resolve; });
      }
      return response;
    };
    window.releaseNavigationRead = undefined;
    const button = document.querySelector('#rust-file-search-results button:last-child'); button.focus(); button.click()`);
      await waitFor("typeof window.releaseNavigationRead === 'function'");
      await evaluate("document.querySelector('#rust-file-search-query').focus(); window.releaseNavigationRead()");
      await waitFor("document.querySelector('#rust-file-status').textContent.includes('52 行目')");
      const fileSearchFocus = await evaluate(`({
        active: document.activeElement.id,
        error: document.querySelector('#error-dialog').open ? document.querySelector('#error-message').textContent : ''
      })`);
      assert.equal(fileSearchFocus.active, 'rust-file-search-query', fileSearchFocus.error);
      await evaluate("document.querySelector('#rust-file-search').requestSubmit()");
      await waitFor(
        "document.querySelectorAll('#rust-file-search-results button').length === 50 && !document.querySelector('#rust-file-search-more').hidden"
      );
      await fs.writeFile(multilineSearchPath, `changed\n${multilineSearchText}`);
      await evaluate("document.querySelector('#rust-file-search-results button').click()");
      await waitFor(
        "document.querySelector('#rust-file-status').textContent.includes('検索後にファイルが変わったため')"
      );
      await evaluate("document.querySelector('#rust-file-search-more').click()");
      await waitFor(
        "document.querySelector('#rust-file-search-status').textContent.includes('検索対象のファイルが変わりました')"
      );
      assert.equal(await evaluate("document.querySelectorAll('#rust-file-search-results button').length"), 50);
      assert.equal(await evaluate("document.querySelector('#rust-file-search-more').hidden"), true);
      await fs.writeFile(multilineSearchPath, multilineSearchText);
      await evaluate(`document.querySelector('#rust-file-search-mode').value = 'name';
    document.querySelector('#rust-file-search-mode').dispatchEvent(new Event('change', {bubbles:true}));
    document.querySelector('#rust-file-search-query').value = 'bidi-';
    document.querySelector('#rust-file-search-query').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#rust-file-search').requestSubmit()`);
      await waitFor("document.querySelectorAll('#rust-file-search-results button').length === 1");
      const existingDirectionalLabel = await evaluate(
        "document.querySelector('#rust-file-search-results button').textContent"
      );
      assert.ok(existingDirectionalLabel.includes('\\u202e') && !existingDirectionalLabel.includes('\u202e'));
      await evaluate("document.querySelector('#rust-file-search-results button').click()");
      await waitFor("document.querySelector('#rust-file-text').value === 'directional synthetic content\\n'");
      await evaluate(`document.querySelector('#rust-file-search-mode').value = 'content';
    document.querySelector('#rust-file-search-mode').dispatchEvent(new Event('change', {bubbles:true}))`);
      await evaluate(`window.originalFileSearchFetch = window.fetch;
    window.fetch = async function (input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/files/search') {
        window.fetch = window.originalFileSearchFetch;
        const response = await window.originalFileSearchFetch.apply(this, arguments);
        await new Promise(resolve => { window.releaseFileSearch = resolve; });
        return response;
      }
      return window.originalFileSearchFetch.apply(this, arguments);
    };
    document.querySelector('#rust-file-search-query').value = 'synthetic 98';
    document.querySelector('#rust-file-search-query').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#rust-file-search').requestSubmit()`);
      await waitFor("typeof window.releaseFileSearch === 'function'");
      await evaluate(`document.querySelector('#rust-file-search-query').value = 'synthetic 97';
    document.querySelector('#rust-file-search-query').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#rust-file-search').requestSubmit()`);
      await waitFor(
        "document.querySelector('#rust-file-search-results').textContent.includes('synthetic-files/file-097.txt:1')"
      );
      await evaluate('window.releaseFileSearch()');
      await sleep(200);
      assert.equal(
        await evaluate("document.querySelector('#rust-file-search-results').textContent.includes('file-098.txt')"),
        false
      );
      await evaluate(`window.originalCancelSearchFetch = window.fetch;
    window.fetch = async function (input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/files/search/cancel') window.fileSearchCancelSent = true;
      if (url.pathname === '/api/files/search') {
        const response = await window.originalCancelSearchFetch.apply(this, arguments);
        await new Promise(resolve => { window.releaseCancelledFileSearch = resolve; });
        return response;
      }
      return window.originalCancelSearchFetch.apply(this, arguments);
    };
    document.querySelector('#rust-file-search-query').value = 'synthetic 96';
    document.querySelector('#rust-file-search-query').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#rust-file-search').requestSubmit()`);
      await waitFor("typeof window.releaseCancelledFileSearch === 'function'");
      await evaluate("document.querySelector('#rust-file-search-cancel').click()");
      await waitFor(
        "window.fileSearchCancelSent === true && document.querySelector('#rust-file-search-status').textContent.includes('中止を要求')"
      );
      await evaluate('window.releaseCancelledFileSearch(); window.fetch = window.originalCancelSearchFetch');
      await sleep(200);
      assert.equal(await evaluate("document.querySelectorAll('#rust-file-search-results button').length"), 0);
      await evaluate(`document.querySelector('#rust-file-create-name').value = 'file-010.txt';
    document.querySelector('#rust-file-create').requestSubmit()`);
      await waitFor(
        "document.querySelector('#rust-file-title').textContent.includes('既存ファイルを基準にした下書き')"
      );
      assert.notEqual(await evaluate("sessionStorage.getItem(window.fileTestKey('file-010.txt'))"), null);
      await evaluate(`window.originalNewStateFetch = window.fetch;
    window.fetch = async function(input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/files/state') {
        window.fetch = window.originalNewStateFetch;
        await new Promise(resolve => { window.releaseNewState = resolve; });
      }
      return window.originalNewStateFetch.apply(this, arguments);
    };
    document.querySelector('#rust-file-create-name').value = 'delayed-new.txt';
    document.querySelector('#rust-file-create').requestSubmit()`);
      await waitFor("typeof window.releaseNewState === 'function'");
      await evaluate(
        "[...document.querySelectorAll('#rust-files-list button')].find(b => b.textContent === 'file-009.txt').click()"
      );
      await waitFor("document.querySelector('#rust-file-title').textContent === 'synthetic-files/file-009.txt'");
      await evaluate('window.releaseNewState()');
      await sleep(200);
      assert.equal(
        await evaluate("document.querySelector('#rust-file-title').textContent"),
        'synthetic-files/file-009.txt'
      );
      await assert.rejects(fs.stat(path.join(setup.workspace, 'synthetic-files', 'delayed-new.txt')), {
        code: 'ENOENT'
      });
      await evaluate(`window.originalNewDraftFetch = window.fetch;
    window.fetch = async function(input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/drafts/write') {
        window.fetch = window.originalNewDraftFetch;
        await window.originalNewDraftFetch.apply(this, arguments);
        throw new Error('synthetic lost draft response');
      }
      return window.originalNewDraftFetch.apply(this, arguments);
    };
    document.querySelector('#rust-file-create-name').value = 'recover-new.txt';
    document.querySelector('#rust-file-create').requestSubmit()`);
      await waitFor(
        "document.querySelector('#rust-file-text').readOnly && document.querySelector('#rust-file-status').textContent.includes('保存結果が未確認')"
      );
      await evaluate("document.querySelector('#rust-file-recover').click()");
      await waitFor("document.querySelector('#rust-file-recover').textContent.includes('確認して')");
      await evaluate("document.querySelector('#rust-file-recover').click()");
      await waitFor(
        "!document.querySelector('#rust-file-text').readOnly && document.querySelector('#rust-file-status').textContent.includes('新規ファイルの下書きに復元')"
      );
      await assert.rejects(fs.stat(path.join(setup.workspace, 'synthetic-files', 'recover-new.txt')), {
        code: 'ENOENT'
      });
      await evaluate(`document.querySelector('#rust-file-create-name').value = 'empty-new.txt';
    document.querySelector('#rust-file-create').requestSubmit()`);
      await waitFor(
        "document.querySelector('#rust-file-title').textContent.includes('empty-new.txt — 新規ファイル') && document.querySelector('#rust-file-status').textContent.includes('下書きを保存しました') && !document.querySelector('#rust-file-save').disabled"
      );
      await assert.rejects(fs.stat(path.join(setup.workspace, 'synthetic-files', 'empty-new.txt')), { code: 'ENOENT' });
      await evaluate("document.querySelector('#rust-file-save').click()");
      await waitFor("document.querySelector('#rust-file-status').textContent.includes('ファイルを保存しました')");
      assert.equal(await fs.readFile(path.join(setup.workspace, 'synthetic-files', 'empty-new.txt'), 'utf8'), '');
      await evaluate(`document.querySelector('#rust-file-create-name').value = 'file-000.txt';
    document.querySelector('#rust-file-create').requestSubmit()`);
      await waitFor("document.querySelector('#rust-file-title').textContent.includes('既に存在します')");
      assert.equal(
        await fs.readFile(path.join(setup.workspace, 'synthetic-files', 'file-000.txt'), 'utf8'),
        'edited synthetic text\n'
      );
      await evaluate(`document.querySelector('#rust-file-create-name').value = 'race-new.txt';
    document.querySelector('#rust-file-create').requestSubmit()`);
      await waitFor(
        "document.querySelector('#rust-file-title').textContent.includes('race-new.txt — 新規ファイル') && document.querySelector('#rust-file-status').textContent.includes('下書きを保存しました')"
      );
      await evaluate(`document.querySelector('#rust-file-text').value = 'new draft\\n';
    document.querySelector('#rust-file-text').dispatchEvent(new Event('input', {bubbles:true}))`);
      await waitFor("document.querySelector('#rust-file-status').textContent.includes('下書きを保存しました')");
      await fs.writeFile(path.join(setup.workspace, 'synthetic-files', 'race-new.txt'), 'external winner\n');
      await evaluate("document.querySelector('#rust-file-save').click()");
      await waitFor(
        "document.querySelector('#rust-file-text').readOnly && document.querySelector('#rust-file-status').textContent.includes('保存結果は未確認')"
      );
      assert.equal(
        await fs.readFile(path.join(setup.workspace, 'synthetic-files', 'race-new.txt'), 'utf8'),
        'external winner\n'
      );
      await evaluate("document.querySelector('#rust-file-recover').click()");
      await waitFor("document.querySelector('#rust-file-recover').textContent.includes('確認して')");
      await evaluate("document.querySelector('#rust-file-recover').click()");
      await waitFor(
        "!document.querySelector('#rust-file-text').readOnly && document.querySelector('#rust-file-disk').textContent === 'external winner\\n'"
      );
      assert.equal(await evaluate("document.querySelector('#rust-file-save').disabled"), true);
      await evaluate(`document.querySelector('#rust-file-create-name').value = 'unknown-new.txt';
    document.querySelector('#rust-file-create').requestSubmit()`);
      await waitFor(
        "document.querySelector('#rust-file-title').textContent.includes('unknown-new.txt — 新規ファイル') && document.querySelector('#rust-file-status').textContent.includes('下書きを保存しました')"
      );
      await evaluate(`document.querySelector('#rust-file-text').value = 'unknown save\\n';
    document.querySelector('#rust-file-text').dispatchEvent(new Event('input', {bubbles:true}))`);
      await waitFor("document.querySelector('#rust-file-status').textContent.includes('下書きを保存しました')");
      await evaluate(`window.originalNewSaveFetch = window.fetch;
    window.fetch = async function(input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/files/save') {
        window.fetch = window.originalNewSaveFetch;
        await window.originalNewSaveFetch.apply(this, arguments);
        throw new Error('synthetic lost response');
      }
      return window.originalNewSaveFetch.apply(this, arguments);
    };
    document.querySelector('#rust-file-save').click()`);
      await waitFor(
        "document.querySelector('#rust-file-text').readOnly && document.querySelector('#rust-file-status').textContent.includes('保存結果は未確認')"
      );
      assert.equal(
        await fs.readFile(path.join(setup.workspace, 'synthetic-files', 'unknown-new.txt'), 'utf8'),
        'unknown save\n'
      );
      await evaluate("document.querySelector('#rust-file-recover').click()");
      await waitFor("document.querySelector('#rust-file-recover').textContent.includes('確認して')");
      await evaluate("document.querySelector('#rust-file-recover').click()");
      await waitFor(
        "!document.querySelector('#rust-file-text').readOnly && document.querySelector('#rust-file-disk').textContent === 'unknown save\\n'"
      );
      assert.equal(await evaluate("document.querySelector('#rust-file-save').disabled"), true);
      await evaluate("document.querySelector('#rust-files-parent').click()");
      await waitFor(
        "document.querySelector('#rust-files-path').textContent === '/' && document.querySelector('#rust-file-content').hidden"
      );
      await evaluate("document.querySelector('#inspector-close').click()");
      await evaluate("document.querySelector('#goal-toggle').click()");
      await waitFor("!document.querySelector('#goal-save').disabled");
      await evaluate(`(() => {
    const original = window.fetch;
    window.fetch = async function (input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/goals/create') {
        window.fetch = original;
        await original.apply(this, arguments);
        throw new Error('synthetic lost goal response');
      }
      return original.apply(this, arguments);
    };
    for (const [id, value] of [['goal-title','synthetic goal'], ['goal-now','original now'], ['goal-next','next step']]) {
      const input = document.getElementById(id); input.value = value; input.dispatchEvent(new Event('input', {bubbles:true}));
    }
    document.querySelector('#goal-form').requestSubmit();
  })()`);
      await waitFor(
        "document.querySelector('#rust-goal-notice').textContent.includes('未確認') && window.syntheticRequests.some(request => request.path === '/api/goals/create')"
      );
      const firstGoalCreate = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/goals/create').body)"
      );
      await evaluate(`window.goalCreatesBeforeChangedRetry = window.syntheticRequests.filter(request => request.path === '/api/goals/create').length;
    document.querySelector('#goal-now').value = 'changed after loss';
    document.querySelector('#goal-now').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#goal-form').requestSubmit()`);
      await waitFor("document.querySelector('#error-message').textContent.includes('前回の作成結果は未確認')");
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/goals/create').length"),
        await evaluate('window.goalCreatesBeforeChangedRetry')
      );
      await evaluate(`document.querySelector('#goal-now').value = 'original now';
    document.querySelector('#goal-now').dispatchEvent(new Event('input', {bubbles:true}));
    window.beforeGoalReload = true`);
      await command('Page.reload');
      await submitFixtureLogin(evaluate, setup);
      await waitFor(
        "!window.beforeGoalReload && document.querySelector('#run-indicator').classList.contains('online') && document.querySelector('#run-status').textContent === '入力待ち' && !document.querySelector('#goal-save').disabled"
      );
      await evaluate("document.querySelector('#goal-toggle').click()");
      assert.equal(await evaluate("document.querySelector('#goal-title').value"), 'synthetic goal');
      await evaluate("document.querySelector('#goal-form').requestSubmit()");
      await waitFor(
        "document.querySelector('#goal-id').value !== '' && !document.querySelector('#goal-save').disabled"
      );
      const retryGoalCreate = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/goals/create').body)"
      );
      assert.equal(retryGoalCreate.id, firstGoalCreate.id);
      assert.equal(
        await evaluate(
          "[...document.querySelectorAll('#goal-list button')].filter(button => button.textContent.includes('synthetic goal')).length"
        ),
        1
      );
      await evaluate(`document.querySelector('#goal-now').value = 'local unsaved';
    document.querySelector('#goal-now').dispatchEvent(new Event('input', {bubbles:true}))`);
      await evaluate(`(async () => {
    const token = window.fixtureToken;
    const state = await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':token}})).json();
    const workspace = state.workspaces.find(row => row.path === state.active.cwd);
    const response = await fetch('/api/goals/update', {method:'POST', headers:{
      'X-Copilot-Local-Token':token, 'Content-Type':'application/json'},
      body:JSON.stringify({target:{sessionId:state.active.sessionId,epoch:state.active.epoch},
        workspaceId:workspace.id,id:${JSON.stringify(firstGoalCreate.id)},revision:1,
        fields:{title:'remote goal',now:'remote now',blocker:'',next:'next step'}})});
    if (!response.ok) throw new Error('remote Goal update failed');
  })()`);
      await waitFor("document.querySelector('#rust-goal-notice').textContent.includes('保存先が変更')");
      assert.equal(await evaluate("document.querySelector('#goal-now').value"), 'local unsaved');
      await evaluate("document.querySelector('#goal-form').requestSubmit()");
      await waitFor(
        "document.querySelector('#error-dialog').open && document.querySelector('#error-message').textContent.includes('Goal が変更')"
      );
      await evaluate(`window.confirm = () => true;
    [...document.querySelectorAll('#goal-list button')].find(button => button.textContent.includes('remote goal')).click()`);
      assert.equal(await evaluate("document.querySelector('#goal-now').value"), 'remote now');
      await evaluate(`document.querySelector('#goal-now').value = 'saved update';
    document.querySelector('#goal-now').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#goal-form').requestSubmit()`);
      await waitFor(
        "!document.querySelector('#goal-save').disabled && document.querySelector('#goal-now').value === 'saved update' && window.syntheticRequests.some(request => request.path === '/api/goals/update' && JSON.parse(request.body).fields.now === 'saved update')"
      );
      await evaluate("document.querySelector('#goal-delete').click()");
      await waitFor(
        "!document.querySelector('#goal-save').disabled && !document.querySelector('#goal-id').value && !document.querySelector('#goal-list').textContent.includes('remote goal')"
      );
      await evaluate(`document.querySelector('#goal-title').value = 'storage blocked goal';
    document.querySelector('#goal-title').dispatchEvent(new Event('input', {bubbles:true}));
    window.goalCreatesBeforeStorage = window.syntheticRequests.filter(request => request.path === '/api/goals/create').length;
    window.originalGoalSetItem = Storage.prototype.setItem;
    Storage.prototype.setItem = function (key, value) {
      if (key.startsWith('acp-local-ide-existing-goal:')) throw new Error('synthetic storage failure');
      return window.originalGoalSetItem.call(this, key, value);
    };
    document.querySelector('#goal-form').requestSubmit()`);
      await waitFor("document.querySelector('#error-message').textContent.includes('Goal の下書きを保存')");
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/goals/create').length"),
        await evaluate('window.goalCreatesBeforeStorage')
      );
      await evaluate(
        "Storage.prototype.setItem = window.originalGoalSetItem; document.querySelector('#goal-new').click()"
      );
      await evaluate("document.querySelector('#dismiss-error').click(); document.querySelector('#goal-close').click()");
      await evaluate(`document.querySelector('#search-body').checked = true;
    document.querySelector('#search').value = 'Received 1 image(s).';
    document.querySelector('#search').dispatchEvent(new Event('input', {bubbles:true}))`);
      await waitFor("document.querySelector('.session-row .snippet')?.textContent.includes('Received 1 image(s).')");
      await evaluate(`document.querySelector('#search').value = '';
    document.querySelector('#search').dispatchEvent(new Event('input', {bubbles:true}))`);
      await secondEvaluate(`document.querySelector('#prompt').value = 'no-permission existing-ui-live';
    document.querySelector('#prompt-form').requestSubmit()`);
      await waitFor("document.querySelector('#messages')?.textContent.includes('no-permission existing-ui-live')");
      assert.equal(await evaluate("!!document.querySelector('#token-input, #unlock')"), false);
      await evaluate(`document.querySelector('#rust-privacy').open = true;
    window.renewStorageFetch = window.fetch;
    window.fetch = async function(route, options) {
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/storage/info') {
        await new Promise(resolve => { window.releaseRenewStorage = resolve; });
        return new Response(JSON.stringify({startupPath:'OLD-CREDENTIAL-PATH'}), {headers:{'Content-Type':'application/json'}});
      }
      return window.renewStorageFetch.apply(this, arguments);
    };
    document.querySelector('#rust-storage-button').click()`);
      await waitFor("typeof window.releaseRenewStorage === 'function'");
      await evaluate(`window.beforeExistingRenewal = window.fixtureToken;
    window.oldExistingSignal = window.syntheticEventSignals.at(-1);
    window.forceSyntheticRenewal()`);
      await waitFor(
        'window.fixtureToken !== window.beforeExistingRenewal && window.oldExistingSignal.aborted && window.syntheticEventSignals.some(signal => !signal.aborted)'
      );
      await evaluate('window.releaseRenewStorage(); window.fetch = window.renewStorageFetch');
      await sleep(100);
      assert.equal(
        await evaluate("document.querySelector('#rust-storage-status').textContent.includes('OLD-CREDENTIAL-PATH')"),
        false
      );
      assert.equal(await evaluate("document.querySelector('#rust-storage-status').textContent"), '');
      await evaluate("document.querySelector('#rust-privacy').open = false");
      await secondEvaluate(`document.querySelector('#prompt').value = 'no-permission after-existing-renewal';
    document.querySelector('#prompt-form').requestSubmit()`);
      await waitFor(
        "document.querySelector('#messages')?.textContent.includes('no-permission after-existing-renewal')"
      );
      await waitFor("!document.querySelector('#send')?.disabled", secondEvaluate);
      const currentActive = await secondEvaluate(`(async () => {
    const token = window.fixtureToken;
    return (await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':token}})).json()).active;
  })()`);
      await secondEvaluate(`document.querySelector('#prompt').value = 'existing-ui approval';
    document.querySelector('#prompt-form').requestSubmit()`);
      await waitFor(
        "!document.querySelector('#permission-tray').hidden && !!document.querySelector('#permission-tray .permission-allow')"
      );
      const approvalText = await evaluate("document.querySelector('#permission-tray .permission').textContent");
      assert.ok(approvalText.includes(`対象会話: ${currentActive.sessionId} / 作業場所: ${currentActive.cwd}`));
      assert.match(approvalText, /エージェントが提示した全詳細/);
      assert.ok(await evaluate("!!document.querySelector('#permission-tray .permission pre')"));
      assert.equal(await evaluate("document.querySelector('#permission-tray details').open"), false);
      assert.equal(
        await evaluate("document.querySelector('#permission-tray .permission-allow').textContent"),
        '今回のみ許可'
      );
      assert.equal(
        await evaluate("document.querySelector('#permission-tray .permission').innerText.includes('対象会話')"),
        false
      );
      await evaluate("document.querySelector('#notification-bell').click()");
      await waitFor(
        "[...document.querySelectorAll('#notification-list .notification-row.unread')].some(row => row.textContent.includes('承認待ち') && !row.disabled)"
      );
      await evaluate(
        "[...document.querySelectorAll('#notification-list .notification-row.unread')].find(row => row.textContent.includes('承認待ち') && !row.disabled).click()"
      );
      await waitFor("window.syntheticRequests.some(request => request.path === '/api/notifications/read')");
      const approvalNoticeRead = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/notifications/read').body).ids[0]"
      );
      await waitFor(
        `!![...document.querySelectorAll('#notification-list .notification-row')].find(row => row.dataset.noticeId === ${JSON.stringify(approvalNoticeRead)} && !row.classList.contains('unread'))`
      );
      await evaluate(`window.permissionFetchBeforeHold = window.fetch; window.permissionHoldCalls = 0;
    window.fetch = async function(route, options) {
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/permission') {
        window.permissionHoldCalls++;
        await new Promise(resolve => { window.releasePermissionHold = resolve; });
      }
      return window.permissionFetchBeforeHold.apply(this, arguments);
    };
    const permissionButton = document.querySelector('#permission-tray .permission-allow');
    permissionButton.focus();
    if (document.activeElement !== permissionButton) throw new Error('permission button did not take focus');
    permissionButton.click()`);
      await waitFor("typeof window.releasePermissionHold === 'function'");
      assert.equal(await evaluate('document.activeElement.id'), 'prompt');
      assert.equal(
        await evaluate("[...document.querySelectorAll('#permission-tray button')].every(button => button.disabled)"),
        true
      );
      assert.match(await evaluate("document.querySelector('#permission-tray [role=status]').textContent"), /送信中/);
      await evaluate("[...document.querySelectorAll('#permission-tray button')].forEach(button => button.click())");
      assert.equal(await evaluate('window.permissionHoldCalls'), 1);
      await evaluate('window.releasePermissionHold(); window.fetch = window.permissionFetchBeforeHold');
      await waitFor("document.querySelector('#permission-tray').hidden");
      await waitFor(
        `!![...document.querySelectorAll('#notification-list .notification-row')].find(row => row.dataset.noticeId === ${JSON.stringify(approvalNoticeRead)} && row.textContent.includes('確認済み'))`
      );
      await evaluate(`window.confirm = () => false;
    [...document.querySelectorAll('.notification-remove')].find(row => row.dataset.noticeId === ${JSON.stringify(approvalNoticeRead)}).click()`);
      assert.equal(
        await evaluate(
          "window.syntheticRequests.filter(request => request.path === '/api/notifications/delete').length"
        ),
        0
      );
      await evaluate(`window.confirm = () => true;
    [...document.querySelectorAll('.notification-remove')].find(row => row.dataset.noticeId === ${JSON.stringify(approvalNoticeRead)}).click()`);
      await waitFor(`window.syntheticRequests.some(request => request.path === '/api/notifications/delete') &&
    ![...document.querySelectorAll('.notification-row')].some(row => row.dataset.noticeId === ${JSON.stringify(approvalNoticeRead)})`);
      assert.deepEqual(
        await evaluate(
          "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/notifications/delete').body)"
        ),
        { id: approvalNoticeRead, confirmId: approvalNoticeRead }
      );
      const permissionRequest = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/permission').body)"
      );
      assert.deepEqual(permissionRequest.target, { sessionId: currentActive.sessionId, epoch: currentActive.epoch });
      assert.equal(permissionRequest.optionId, 'allow-once');
      await waitFor("!document.querySelector('#send')?.disabled", secondEvaluate);
      await secondEvaluate(`document.querySelector('#prompt').value = 'existing-ui lost approval';
    document.querySelector('#prompt-form').requestSubmit()`);
      await waitFor(
        "!document.querySelector('#permission-tray').hidden && !!document.querySelector('#permission-tray .permission-allow')"
      );
      await evaluate(`window.permissionFetchBeforeLoss = window.fetch; window.permissionLossCalls = 0;
    window.fetch = async function(route, options) {
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/permission') {
        window.permissionLossCalls++; window.permissionLostArgs = [route, options];
        throw new Error('synthetic lost approval response');
      }
      return window.permissionFetchBeforeLoss.apply(this, arguments);
    };
    document.querySelector('#permission-tray .permission-allow').click()`);
      await waitFor(
        "document.querySelector('#permission-tray [role=status]')?.textContent.includes('回答結果を確認できません')"
      );
      assert.match(await evaluate("document.querySelector('#error-message').textContent"), /自動再送せず/);
      assert.equal(
        await evaluate("[...document.querySelectorAll('#permission-tray button')].every(button => button.disabled)"),
        true
      );
      await evaluate("[...document.querySelectorAll('#permission-tray button')].forEach(button => button.click())");
      assert.equal(await evaluate('window.permissionLossCalls'), 1);
      await evaluate(`window.fetch = window.permissionFetchBeforeLoss;
    window.permissionFetchBeforeLoss(...window.permissionLostArgs)`);
      await waitFor("document.querySelector('#permission-tray').hidden");
      await waitFor("!document.querySelector('#send')?.disabled", secondEvaluate);
      const cancelsBeforeStop = await evaluate(
        "window.syntheticRequests.filter(request => request.path === '/api/cancel').length"
      );
      await secondEvaluate(`document.querySelector('#prompt').value = 'slow existing-ui cancellation';
    document.querySelector('#prompt-form').requestSubmit()`);
      await waitFor("!document.querySelector('#stop').hidden && !document.querySelector('#stop').disabled");
      await evaluate(`document.querySelector('#dismiss-error').click();
        const stop = document.querySelector('#stop'); stop.focus();
        if (document.activeElement !== stop) throw new Error('stop button did not take focus');
        stop.click()`);
      await waitFor(
        `window.syntheticRequests.filter(request => request.path === '/api/cancel').length === ${cancelsBeforeStop + 1}`
      );
      const cancellationRequest = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/cancel').body)"
      );
      assert.deepEqual(cancellationRequest.target, { sessionId: currentActive.sessionId, epoch: currentActive.epoch });
      await waitFor("!document.querySelector('#send')?.disabled", secondEvaluate);
      await waitFor(
        "document.querySelector('#run-status')?.textContent === '入力待ち' && document.querySelector('#run-indicator').classList.contains('online')"
      );
      assert.equal(await evaluate('document.activeElement.id'), 'prompt');
      await evaluate(`window.fetchBeforeLostPrompt = window.fetch;
    window.fetch = async function (route, options) {
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/prompt') { await window.fetchBeforeLostPrompt.apply(this, arguments); throw new Error('synthetic lost response'); }
      return window.fetchBeforeLostPrompt.apply(this, arguments);
    };
    document.querySelector('#prompt').value = 'no-permission existing-ui retry once';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#send').click();`);
      await waitFor(
        "document.querySelector('#error-message').textContent.includes('synthetic lost response') && document.querySelector('#error-message').textContent.includes('送信結果は未確認')"
      );
      const pending = await evaluate("JSON.parse(sessionStorage.getItem('acp-local-ide-existing-pending-submission'))");
      assert.ok(pending.operationId);
      assert.equal(JSON.stringify(pending).includes('retry once'), false);
      await waitFor(
        "document.querySelector('#messages').textContent.includes('no-permission existing-ui retry once') && document.querySelector('#run-status').textContent === '入力待ち'"
      );
      await command('Page.reload');
      await submitFixtureLogin(evaluate, setup);
      await waitFor(
        "document.querySelector('#run-status')?.textContent === '入力待ち' && document.querySelector('#run-indicator').classList.contains('online') && document.querySelector('#error-message').textContent.includes('前の送信結果は未確認')"
      );
      await evaluate(`window.confirm = () => false;
    document.querySelector('#prompt').value = 'different content';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#send').click()`);
      await sleep(150);
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/prompt').length"),
        0
      );
      assert.equal(
        await evaluate("JSON.parse(sessionStorage.getItem('acp-local-ide-existing-pending-submission')).operationId"),
        pending.operationId
      );
      await evaluate(`document.querySelector('#prompt').value = 'no-permission existing-ui retry once';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#send').click()`);
      await waitFor("document.querySelector('#error-message').textContent.includes('実行・完了を意味しません')");
      const retryRequest = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/prompt').body)"
      );
      assert.equal(retryRequest.operationId, pending.operationId);
      assert.equal(await evaluate("sessionStorage.getItem('acp-local-ide-existing-pending-submission')"), null);
      assert.equal(
        await evaluate(
          "[...document.querySelectorAll('#messages .message')].filter(node => node.textContent.includes('no-permission existing-ui retry once')).length"
        ),
        1
      );
      await waitFor("document.querySelector('#run-status')?.textContent === '入力待ち'");
      await evaluate(`window.realStorageSetItem = Storage.prototype.setItem;
    Storage.prototype.setItem = function (key, value) {
      if (key === 'acp-local-ide-existing-pending-submission') throw new Error('synthetic storage failure');
      return window.realStorageSetItem.call(this, key, value);
    };
    document.querySelector('#prompt').value = 'no-permission storage failure';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}));
    window.countBeforeStorageFailure = window.syntheticRequests.filter(request => request.path === '/api/prompt').length;
    document.querySelector('#send').click()`);
      await waitFor("document.querySelector('#error-message').textContent.includes('synthetic storage failure')");
      assert.equal(
        await evaluate(
          "window.syntheticRequests.filter(request => request.path === '/api/prompt').length === window.countBeforeStorageFailure"
        ),
        true
      );
      assert.equal(await evaluate("document.querySelector('#prompt').value"), 'no-permission storage failure');
      await evaluate('Storage.prototype.setItem = window.realStorageSetItem');
      git('checkout', '-q', '-b', 'synthetic-existing-submit');
      await evaluate(`window.confirm = () => true;
    document.querySelector('#prompt').value = 'no-permission existing-ui branch confirmation';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#send').click()`);
      await waitFor(
        "document.querySelector('#messages').textContent.includes('no-permission existing-ui branch confirmation')"
      );
      const branchRequests = await evaluate(`window.syntheticRequests.filter(request => request.path === '/api/prompt')
    .map(request => JSON.parse(request.body)).filter(body => body.text === 'no-permission existing-ui branch confirmation')`);
      assert.equal(branchRequests.length, 2);
      assert.equal(branchRequests[0].operationId, branchRequests[1].operationId);
      assert.equal(branchRequests[1].confirmedBranch, 'synthetic-existing-submit');
      await waitFor("document.querySelector('#run-status')?.textContent === '入力待ち'");
      await evaluate(`window.originalDigest = crypto.subtle.digest;
    crypto.subtle.digest = function (...args) {
      return new Promise(resolve => { window.releaseDigest = () => resolve(window.originalDigest.apply(crypto.subtle, args)); });
    };
    window.countBeforeDigest = window.syntheticRequests.filter(request => request.path === '/api/prompt').length;
    document.querySelector('#prompt').value = 'no-permission stale digest';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#send').click();
    document.querySelector('#send').click()`);
      await waitFor("typeof window.releaseDigest === 'function'");
      await evaluate(`document.querySelector('#prompt').value = 'edited while hashing';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}));
    window.releaseDigest(); crypto.subtle.digest = window.originalDigest`);
      await waitFor("document.querySelector('#error-message').textContent.includes('下書きが変わったため送信を中止')");
      assert.equal(
        await evaluate(
          "window.syntheticRequests.filter(request => request.path === '/api/prompt').length === window.countBeforeDigest"
        ),
        true
      );
      assert.equal(await evaluate("document.querySelector('#prompt').value"), 'edited while hashing');
      await evaluate(`sessionStorage.setItem('acp-local-ide-existing-pending-submission', '{');
    window.confirm = () => true;
    document.querySelector('#prompt').value = 'no-permission discard invalid pending';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#send').click()`);
      await waitFor(
        "document.querySelector('#messages').textContent.includes('no-permission discard invalid pending')"
      );
      await waitFor("sessionStorage.getItem('acp-local-ide-existing-pending-submission') === null");
      await waitFor("document.querySelector('#run-status')?.textContent === '入力待ち'");
      await evaluate(`window.fetchBeforeImageLoss = window.fetch;
    window.fetch = async function (route, options) {
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/prompt') { await window.fetchBeforeImageLoss.apply(this, arguments); throw new Error('synthetic image response loss'); }
      return window.fetchBeforeImageLoss.apply(this, arguments);
    }`);
      await selectSyntheticImage();
      await waitFor("document.querySelectorAll('#attachment-preview .attachment-tile').length === 1");
      await evaluate(`const draftBeforeBadImage = document.querySelector('#prompt');
        draftBeforeBadImage.value = 'retained draft';
        draftBeforeBadImage.dispatchEvent(new Event('input', {bubbles:true}));`);
      await selectSyntheticImage('#attachment-input', [syntheticImage, truncatedImage]);
      await waitFor("document.querySelector('#error-message').textContent.includes('画像を表示できません')");
      assert.equal(await evaluate("document.querySelectorAll('#attachment-preview .attachment-tile').length"), 1);
      assert.equal(await evaluate("document.querySelector('#prompt').value"), 'retained draft');
      await evaluate(`document.querySelector('#error-dialog').close();
        const input = document.querySelector('#prompt');
        const clipboard = new DataTransfer();
        clipboard.setData('text/plain', ' and pasted text');
        clipboard.items.add(new File([Uint8Array.of(0xff, 0xd8, 0xff)], 'wrong.png', {type:'image/png'}));
        input.setSelectionRange(input.value.length, input.value.length);
        input.dispatchEvent(new ClipboardEvent('paste', {clipboardData:clipboard, bubbles:true, cancelable:true}));`);
      await waitFor(
        "document.querySelector('#error-message').textContent.includes('画像の内容とファイル形式が一致しません')"
      );
      assert.equal(await evaluate("document.querySelectorAll('#attachment-preview .attachment-tile').length"), 1);
      assert.equal(await evaluate("document.querySelector('#prompt').value"), 'retained draft and pasted text');
      await evaluate("document.querySelector('#error-dialog').close()");
      await evaluate(`document.querySelector('#prompt').value = 'no-permission existing-ui image retry';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#send').click()`);
      await waitFor("document.querySelector('#error-message').textContent.includes('synthetic image response loss')");
      const imageRequest = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/prompt').body)"
      );
      assert.equal(imageRequest.text, 'no-permission existing-ui image retry');
      assert.equal(imageRequest.images.length, 1);
      await waitFor("document.querySelector('#messages').textContent.includes('Received 1 image(s).')");
      const imageOperation = await evaluate(
        "JSON.parse(sessionStorage.getItem('acp-local-ide-existing-pending-submission')).operationId"
      );
      await waitFor("document.querySelector('#run-status')?.textContent === '入力待ち'");
      await evaluate('window.beforeImageRetryReload = true');
      await command('Page.reload');
      await submitFixtureLogin(evaluate, setup);
      await waitFor(
        "!window.beforeImageRetryReload && document.querySelector('#run-status')?.textContent === '入力待ち' && document.querySelector('#run-indicator').classList.contains('online') && !document.querySelector('#attach-image').disabled && document.querySelector('#error-message').textContent.includes('前の送信結果は未確認')"
      );
      // Composer content lives in memory. Re-select the same image to retry the same operation.
      assert.equal(await evaluate("document.querySelectorAll('#attachment-preview .attachment-tile').length"), 0);
      assert.equal(await evaluate("document.querySelector('#prompt').value"), '');
      await selectSyntheticImage();
      await waitFor("document.querySelectorAll('#attachment-preview .attachment-tile').length === 1");
      await evaluate(`document.querySelector('#prompt').value = 'no-permission existing-ui image retry';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#send').click()`);
      await waitFor("document.querySelector('#error-message').textContent.includes('実行・完了を意味しません')");
      const imageRetry = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/prompt').body)"
      );
      assert.equal(imageRetry.operationId, imageOperation);
      assert.equal(imageRetry.images.length, 1);
      assert.equal(await evaluate("sessionStorage.getItem('acp-local-ide-existing-pending-submission')"), null);
      await waitFor("!!document.querySelector('.session-row:not(.active)')");
      await evaluate(`window.originalDigest = crypto.subtle.digest;
    crypto.subtle.digest = function (...args) {
      return new Promise(resolve => { window.releaseDigest = () => resolve(window.originalDigest.apply(crypto.subtle, args)); });
    };
    window.countBeforeTargetSwitch = window.syntheticRequests.filter(request => request.path === '/api/prompt').length;
    document.querySelector('#prompt').value = 'no-permission target switch during digest';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#send').click()`);
      await waitFor("typeof window.releaseDigest === 'function'");
      await evaluate("document.querySelector('.session-row:not(.active)').click()");
      await waitFor("!document.querySelector('#return-live').hidden");
      assert.notEqual(
        await evaluate("document.querySelector('#prompt').value"),
        'no-permission target switch during digest'
      );
      await evaluate('window.releaseDigest(); crypto.subtle.digest = window.originalDigest');
      await waitFor("document.querySelector('#error-message').textContent.includes('下書きが変わったため送信を中止')");
      assert.equal(
        await evaluate(
          "window.syntheticRequests.filter(request => request.path === '/api/prompt').length === window.countBeforeTargetSwitch"
        ),
        true
      );
      await evaluate("document.querySelector('#return-live').click()");
      assert.equal(
        await evaluate("document.querySelector('#prompt').value"),
        'no-permission target switch during digest'
      );
      const existingActive = await evaluate(`(async () => {
    const token = window.fixtureToken;
    return (await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':token}})).json()).active;
  })()`);
      const existingKey = JSON.stringify([
        'profile',
        existingActive.agentProfileId,
        existingActive.sessionId,
        existingActive.rowId
      ]);
      await evaluate("document.querySelector('#new-chat').click()");
      await waitFor(
        "document.querySelector('#new-dialog').open && document.querySelector('#new-cwd').options.length > 0"
      );
      assert.equal(
        await evaluate(
          "document.querySelector('#rust-workspace-boundary, #rust-disconnect-note, #rust-new-model-help')"
        ),
        null
      );
      const opensBeforeInvalidModel = await evaluate(
        "window.syntheticRequests.filter(request => request.path === '/api/open').length"
      );
      await evaluate(
        "document.querySelector('#rust-new-model').value = '--yolo'; document.querySelector('#new-form').requestSubmit()"
      );
      await waitFor(
        "document.querySelector('#error-dialog').open && document.querySelector('#error-message').textContent.includes('モデル ID')"
      );
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/open').length"),
        opensBeforeInvalidModel
      );
      await evaluate(`window.beforeModelConsent = window.confirm;
    window.confirm = () => { document.querySelector('#rust-new-model').value = 'changed-model'; return true; };
    document.querySelector('#rust-new-model').value = 'demo-sonnet'; document.querySelector('#rust-request-yolo').checked = true;
    document.querySelector('#new-form').requestSubmit()`);
      await waitFor(
        "document.querySelector('#error-dialog').open && document.querySelector('#error-message').textContent.includes('開始を中止')"
      );
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/open').length"),
        opensBeforeInvalidModel
      );
      await evaluate(
        "window.confirm = window.beforeModelConsent; document.querySelector('#rust-request-yolo').checked = false"
      );
      await evaluate(
        "document.querySelector('#new-context').value = 'long_context'; document.querySelector('#rust-new-model').value = 'demo-sonnet'; document.querySelector('#new-form').requestSubmit()"
      );
      await waitFor(
        `window.syntheticRequests.some(request => request.path === '/api/open' && JSON.parse(request.body).cwd === ${JSON.stringify(setup.workspace)})`
      );
      await waitFor(
        "!document.querySelector('#new-dialog').open && document.querySelector('#run-status').textContent === '入力待ち'"
      );
      const newRequest = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/open').body)"
      );
      assert.deepEqual(newRequest.target, { sessionId: existingActive.sessionId, epoch: existingActive.epoch });
      assert.equal(newRequest.context, 'long_context');
      assert.equal(newRequest.model, 'demo-sonnet');
      assert.equal(await evaluate("document.querySelector('#model-select').value"), 'demo-sonnet');
      assert.equal(await evaluate("document.querySelector('#model-select').hasAttribute('aria-describedby')"), false);
      assert.equal(await evaluate("document.querySelector('#model-note').textContent"), '');
      const newActive = await evaluate(`(async () => {
    const token = window.fixtureToken;
    return (await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':token}})).json()).active;
  })()`);
      assert.notEqual(newActive.rowId, existingActive.rowId);
      assert.equal(newActive.requestedModel, 'demo-sonnet');
      await waitFor(`[...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(existingKey)})
    ?.querySelector('.session-status')?.textContent.includes('完了')`);
      git('checkout', '-q', '-b', 'synthetic-existing-resume');
      await waitFor(
        `!![...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(existingKey)})`
      );
      await evaluate(`window.resumeConfirmations = [];
    window.confirm = message => { window.resumeConfirmations.push(message); return false; };
    window.openCountBeforeResume = window.syntheticRequests.filter(request => request.path === '/api/open').length;
    [...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(existingKey)}).click()`);
      await waitFor("window.resumeConfirmations.some(message => message.includes('ブランチ'))");
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/open').length"),
        await evaluate('window.openCountBeforeResume + 1')
      );
      await evaluate(`window.confirm = message => { window.resumeConfirmations.push(message); return true; };
    [...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(existingKey)}).click()`);
      await waitFor(
        `window.syntheticRequests.filter(request => request.path === '/api/open').length >= window.openCountBeforeResume + 3`
      );
      await waitFor(
        "document.querySelector('#run-status')?.textContent === '入力待ち' && document.querySelector('.replay-warning:not([hidden])')?.textContent.includes('再生履歴')"
      );
      assert.equal(await evaluate("document.querySelector('.replay-details').open"), false);
      await evaluate("document.querySelector('.replay-details summary').click()");
      await evaluate(
        "[...document.querySelectorAll('.replay-warning button')].find(button => button.textContent === '本文・ツール・画像・参照を比較').click()"
      );
      await waitFor("document.querySelector('.replay-warning p')?.textContent.includes('相対順序')");
      assert.match(
        await evaluate("document.querySelector('.replay-warning p').textContent"),
        /画像の実ファイル.*照合していません/
      );
      assert.match(
        await evaluate("document.querySelector('.replay-warning p').textContent"),
        /次の要求に画像が含まれるかは確認できません/
      );
      assert.match(
        await evaluate("document.querySelector('.replay-warning p').textContent"),
        /画像 ID と再生データのハッシュは一致/
      );
      // This longer fixture deliberately includes local text that the fake replay
      // does not reproduce, so its projection must report a difference.
      assert.match(
        await evaluate("document.querySelector('.replay-warning p').textContent"),
        /本文と画像 ID の相対位置・内容または役割に差/
      );
      assert.match(
        await evaluate("document.querySelector('.replay-warning p').textContent"),
        /参照リンクと本文・画像の相対位置、内容または役割に差/
      );
      assert.match(
        await evaluate("document.querySelector('.replay-warning p').textContent"),
        /参照先が読まれたかは確認できず/
      );
      const resumedRequest = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/open').body)"
      );
      assert.deepEqual(resumedRequest.target, { sessionId: newActive.sessionId, epoch: newActive.epoch });
      assert.deepEqual(resumedRequest.session, {
        rowId: existingActive.rowId,
        agentProfileId: existingActive.agentProfileId,
        agentSessionId: existingActive.sessionId,
        workspace: existingActive.cwd
      });
      assert.equal(resumedRequest.confirmedBranch, 'synthetic-existing-resume');
      await waitFor(
        `document.querySelector('.session-row.active')?.dataset.sessionKey === ${JSON.stringify(existingKey)}`
      );
      await evaluate("document.querySelector('#goal-toggle').click()");
      await waitFor("!document.querySelector('#goal-save').disabled");
      await evaluate(`window.fetchBeforeHeldGoal = window.fetch;
    window.fetch = async function (route, options) {
      const response = await window.fetchBeforeHeldGoal.apply(this, arguments);
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/goals/create' && response.ok) {
        const body = await response.json();
        window.heldGoal = true;
        await new Promise(resolve => { window.releaseGoal = resolve; });
        body.title = 'stale goal response marker';
        return new Response(JSON.stringify(body), {headers:{'Content-Type':'application/json'}});
      }
      return response;
    };
    document.querySelector('#goal-new').click();
    document.querySelector('#goal-title').value = 'goal held during session switch';
    document.querySelector('#goal-title').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#goal-form').requestSubmit()`);
      await waitFor('window.heldGoal === true');
      const heldGoalDraft = await evaluate(`(() => {
    const key = Object.keys(sessionStorage).find(key => key.startsWith('acp-local-ide-existing-goal:') &&
      JSON.parse(sessionStorage.getItem(key)).fields.title === 'goal held during session switch');
    return {key, value: JSON.parse(sessionStorage.getItem(key))};
  })()`);
      assert.ok(heldGoalDraft.value.create.id);
      await evaluate("document.querySelector('#goal-close').click()");
      await evaluate(`(() => {
    window.fetchBeforeTargetReview = window.fetch;
    window.fetch = async function (input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/git/review' && JSON.parse(options.body).path === 'tracked.txt' && !window.heldTargetReview) {
        window.heldTargetReview = true;
        const response = await window.fetchBeforeTargetReview.apply(this, arguments);
        const body = await response.json();
        await new Promise(resolve => { window.releaseTargetReview = resolve; });
        body.text = 'stale target review marker';
        return new Response(JSON.stringify(body), {headers:{'Content-Type':'application/json'}});
      }
      return window.fetchBeforeTargetReview.apply(this, arguments);
    };
    document.querySelector('#diff-scope').value = 'working';
    document.querySelector('#diff-toggle').click();
  })()`);
      await waitFor("typeof window.releaseTargetReview === 'function'");
      await evaluate(`window.fetchBeforeHeldOpen = window.fetch;
    window.fetch = async function (route, options) {
      const response = await window.fetchBeforeHeldOpen.apply(this, arguments);
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/open' && response.ok) {
        window.heldOpen = true;
        await new Promise(resolve => { window.releaseOpen = resolve; });
      }
      return response;
    };
    document.querySelector('#new-chat').click();
    document.querySelector('#new-form').requestSubmit()`);
      await waitFor('window.heldOpen === true');
      await waitFor(
        `!!document.querySelector('.session-row:not(.active)') && document.querySelector('.session-row.active')?.dataset.sessionKey !== ${JSON.stringify(existingKey)}`
      );
      await evaluate('window.releaseGoal()');
      await waitFor("!document.querySelector('#goal-save').disabled");
      assert.notEqual(await evaluate("document.querySelector('#goal-title').value"), 'stale goal response marker');
      assert.deepEqual(
        await evaluate(`JSON.parse(sessionStorage.getItem(${JSON.stringify(heldGoalDraft.key)}))`),
        heldGoalDraft.value
      );
      await evaluate('window.releaseTargetReview()');
      await sleep(200);
      assert.equal(
        await evaluate("document.querySelector('#diff-output').textContent.includes('stale target review marker')"),
        false
      );
      await evaluate(`document.querySelector('#new-dialog').close();
    [...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(existingKey)}).click()`);
      await waitFor("!document.querySelector('#return-live').hidden");
      await evaluate('window.releaseOpen(); window.fetch = window.fetchBeforeHeldGoal');
      await sleep(300);
      assert.equal(await evaluate("document.querySelector('#return-live').hidden"), false);
      assert.equal(await evaluate(`document.querySelector('.session-row.active')?.dataset.sessionKey`), existingKey);
      await evaluate("document.querySelector('#return-live').click()");
      const childWorkspace = path.join(setup.workspace, 'synthetic-workspace');
      await fs.mkdir(childWorkspace);
      await evaluate(`window.fetchBeforeHeldWorkspace = window.fetch;
    window.fetch = async function (route, options) {
      const response = await window.fetchBeforeHeldWorkspace.apply(this, arguments);
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/workspaces/preview') {
        window.heldWorkspace = true;
        await new Promise(resolve => { window.releaseWorkspace = resolve; });
      }
      return response;
    };
    document.querySelector('#add-workspace').click();
    document.querySelector('#workspace-path').value = ${JSON.stringify(childWorkspace)};
    document.querySelector('#workspace-path').dispatchEvent(new Event('input', {bubbles:true}));
    window.workspaceAddsBefore = window.syntheticRequests.filter(request => request.path === '/api/workspaces').length;
    document.querySelector('#workspace-form').requestSubmit()`);
      await waitFor('window.heldWorkspace === true');
      await evaluate(`document.querySelector('#workspace-path').value = ${JSON.stringify(setup.workspace)};
    document.querySelector('#workspace-path').dispatchEvent(new Event('input', {bubbles:true}));
    window.releaseWorkspace(); window.fetch = window.fetchBeforeHeldWorkspace`);
      await waitFor("document.querySelector('#error-message').textContent.includes('入力または接続が変わった')");
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/workspaces').length"),
        await evaluate('window.workspaceAddsBefore')
      );
      await evaluate(`window.workspaceConfirmations = [];
    window.confirm = message => { window.workspaceConfirmations.push(message); return false; };
    window.fetchBeforeOldWorkspace = window.fetch; window.oldWorkspaceHeld = false;
    window.fetch = async function(route, options) {
      const response = await window.fetchBeforeOldWorkspace.apply(this, arguments);
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/workspaces/preview') {
        window.oldWorkspaceHeld = true;
        await new Promise(resolve => { window.releaseOldWorkspace = resolve; });
      }
      return response;
    };
    document.querySelector('#workspace-path').value = ${JSON.stringify(childWorkspace)};
    document.querySelector('#workspace-path').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#workspace-form').requestSubmit()`);
      await waitFor('window.oldWorkspaceHeld');
      await evaluate(`document.querySelector('#workspace-dialog').close();
    document.querySelector('#rail-workspace').click();
    window.releaseOldWorkspace(); window.fetch = window.fetchBeforeOldWorkspace`);
      await sleep(100);
      assert.equal(await evaluate('window.workspaceConfirmations.length'), 0);
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/workspaces').length"),
        await evaluate('window.workspaceAddsBefore')
      );
      await evaluate(`window.workspaceConfirmations = [];
    window.confirm = message => { window.workspaceConfirmations.push(message); return false; };
    window.fetchBeforeReopenedWorkspace = window.fetch; window.holdReopenedWorkspace = false;
    window.fetch = async function(route, options) {
      const response = await window.fetchBeforeReopenedWorkspace.apply(this, arguments);
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/workspaces/preview') {
        window.holdReopenedWorkspace = true;
        await new Promise(resolve => { window.releaseReopenedWorkspace = resolve; });
      }
      return response;
    };
    document.querySelector('#workspace-dialog').close();
    document.querySelector('#rail-workspace').click();
    document.querySelector('#workspace-path').value = ${JSON.stringify(childWorkspace)};
    document.querySelector('#workspace-path').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#workspace-form').requestSubmit()`);
      await waitFor('window.holdReopenedWorkspace');
      await sleep(100);
      await evaluate('window.releaseReopenedWorkspace(); window.fetch = window.fetchBeforeReopenedWorkspace');
      await waitFor('window.workspaceConfirmations.length === 1');
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/workspaces').length"),
        await evaluate('window.workspaceAddsBefore')
      );
      await evaluate(`window.workspaceConfirmations = [];
    window.confirm = message => { window.workspaceConfirmations.push(message); return false; };
    document.querySelector('#workspace-path').value = ${JSON.stringify(childWorkspace)};
    document.querySelector('#workspace-path').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#workspace-form').requestSubmit()`);
      await waitFor('window.workspaceConfirmations.length === 1');
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/workspaces').length"),
        await evaluate('window.workspaceAddsBefore')
      );
      await evaluate(`window.confirm = message => { window.workspaceConfirmations.push(message); return true; };
    document.querySelector('#workspace-form').requestSubmit()`);
      await waitFor("!document.querySelector('#workspace-dialog').open");
      const workspaceRequest = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/workspaces').body)"
      );
      assert.equal(workspaceRequest.path, childWorkspace);
      assert.equal(workspaceRequest.confirmation.canonicalPath, await fs.realpath(childWorkspace));
      assert.match(workspaceRequest.confirmation.dev, /^\d+$/);
      assert.match(workspaceRequest.confirmation.ino, /^\d+$/);
      await evaluate("document.querySelector('#new-chat').click()");
      await waitFor(
        `Array.from(document.querySelector('#new-cwd').options).some(option => option.value === ${JSON.stringify(childWorkspace)})`
      );
      await evaluate(`document.querySelector('#new-cwd').value = ${JSON.stringify(childWorkspace)};
    document.querySelector('#new-form').requestSubmit()`);
      await waitFor(`(async () => !document.querySelector('#new-dialog').open &&
    (await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':window.fixtureToken}})).json()).active?.cwd === ${JSON.stringify(childWorkspace)})()`);
      const childActive = await evaluate(`(async () => {
    const token = window.fixtureToken;
    return (await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':token}})).json()).active;
  })()`);
      const childKey = JSON.stringify([
        'profile',
        childActive.agentProfileId,
        childActive.sessionId,
        childActive.rowId
      ]);
      await waitFor(
        `!![...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(existingKey)})`
      );
      await evaluate(
        `[...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(existingKey)}).click()`
      );
      await waitFor(
        `document.querySelector('.session-row.active')?.dataset.sessionKey === ${JSON.stringify(existingKey)}`
      );
      await fs.rename(childWorkspace, path.join(setup.workspace, 'synthetic-workspace-old'));
      await fs.mkdir(childWorkspace);
      await waitFor(
        `!![...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(childKey)})`
      );
      await evaluate(`window.directoryConfirmations = [];
    window.confirm = message => { window.directoryConfirmations.push(message); return true; };
    [...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(childKey)}).click()`);
      await waitFor("window.directoryConfirmations.some(message => message.includes('保存済みの作業場所'))");
      await waitFor(
        `document.querySelector('.session-row.active')?.dataset.sessionKey === ${JSON.stringify(childKey)} && document.querySelector('#run-status').textContent === '入力待ち'`
      );
      const directoryRequest = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/open').body)"
      );
      assert.match(directoryRequest.confirmedDirectory.dev, /^\d+$/);
      assert.match(directoryRequest.confirmedDirectory.ino, /^\d+$/);
      await evaluate(`window.fetchBeforeLostOpen = window.fetch;
    window.fetch = async function (route, options) {
      const response = await window.fetchBeforeLostOpen.apply(this, arguments);
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/open' && response.ok) throw new Error('synthetic lost open response');
      return response;
    };
    window.openCountBeforeLoss = window.syntheticRequests.filter(request => request.path === '/api/open').length;
    document.querySelector('#new-chat').click(); document.querySelector('#new-form').requestSubmit()`);
      await waitFor("document.querySelector('#error-message').textContent.includes('開始結果を確認できません')");
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/open').length"),
        await evaluate('window.openCountBeforeLoss + 1')
      );
      await waitFor(`(async () => (await (await fetch('/api/state', {headers:{
    'X-Copilot-Local-Token':window.fixtureToken}})).json()).active?.rowId !== ${childActive.rowId})()`);
      await evaluate("window.fetch = window.fetchBeforeLostOpen; document.querySelector('#new-dialog').close()");
      await waitFor(
        `!![...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(existingKey)})`
      );
      await evaluate(`[...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(existingKey)})
    .dispatchEvent(new MouseEvent('contextmenu', {bubbles:true}))`);
      await waitFor("document.querySelector('#manage-dialog').open");
      assert.equal(await evaluate("document.querySelector('#delete-session').disabled"), true);
      await evaluate(`document.querySelector('#session-alias').value = 'synthetic managed name';
    document.querySelector('#manage-form').requestSubmit()`);
      await waitFor("!document.querySelector('#manage-dialog').open");
      const firstLabel = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/sessions/labels').body)"
      );
      assert.deepEqual(
        {
          rowId: firstLabel.rowId,
          agentProfileId: firstLabel.agentProfileId,
          agentSessionId: firstLabel.agentSessionId
        },
        {
          rowId: existingActive.rowId,
          agentProfileId: existingActive.agentProfileId,
          agentSessionId: existingActive.sessionId
        }
      );
      assert.equal(firstLabel.alias, 'synthetic managed name');
      assert.equal(firstLabel.archived, false);
      await waitFor(
        "Array.from(document.querySelectorAll('.session-row')).some(row => row.textContent.includes('synthetic managed name'))"
      );
      await evaluate(`[...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(existingKey)})
    .dispatchEvent(new MouseEvent('contextmenu', {bubbles:true}))`);
      await waitFor("document.querySelector('#manage-dialog').open");
      await evaluate(`document.querySelector('#session-alias').value = 'unsaved separate name';
    document.querySelector('#archive-session').click()`);
      await waitFor("!document.querySelector('#manage-dialog').open");
      const archiveLabel = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/sessions/labels').body)"
      );
      assert.equal(archiveLabel.alias, 'synthetic managed name');
      assert.equal(archiveLabel.archived, true);
      assert.equal(archiveLabel.revision, firstLabel.revision + 1);
      await evaluate(
        "document.querySelector('#show-archived').checked = true; document.querySelector('#show-archived').dispatchEvent(new Event('change', {bubbles:true}))"
      );
      await waitFor(
        `!![...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(existingKey)})`
      );
      await evaluate(`[...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(existingKey)})
    .dispatchEvent(new MouseEvent('contextmenu', {bubbles:true}))`);
      await waitFor("document.querySelector('#manage-dialog').open");
      await evaluate(`window.fetchBeforeHeldLabel = window.fetch;
    window.fetch = async function (route, options) {
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/sessions/labels') {
        window.heldLabel = true;
        await new Promise(resolve => { window.releaseLabel = resolve; });
      }
      return window.fetchBeforeHeldLabel.apply(this, arguments);
    };
    document.querySelector('#session-alias').value = 'local unsaved name';
    document.querySelector('#manage-form').requestSubmit()`);
      await waitFor('window.heldLabel === true');
      assert.equal(
        await evaluate(
          "document.querySelector('#session-alias').disabled && document.querySelector('#archive-session').disabled"
        ),
        true
      );
      assert.equal(
        await secondEvaluate(`(async () => {
    const token = window.fixtureToken;
    const state = await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':token}})).json();
    const row = state.sessions.find(item => item.id === ${existingActive.rowId});
    const response = await fetch('/api/sessions/labels', {method:'POST',
      headers:{'Content-Type':'application/json', 'X-Copilot-Local-Token':token},
      body:JSON.stringify({rowId:row.id, agentProfileId:row.agentProfileId, agentSessionId:row.agentSessionId,
        revision:row.metadata._acpLocalLabelsRevision, alias:'remote name', archived:true})});
    return response.ok;
  })()`),
        true
      );
      await evaluate('window.releaseLabel(); window.fetch = window.fetchBeforeHeldLabel');
      await waitFor("document.querySelector('#error-message').textContent.includes('管理情報が変わりました')");
      assert.equal(
        await evaluate(
          "document.querySelector('#manage-dialog').open && document.querySelector('#session-alias').value === 'local unsaved name'"
        ),
        true
      );
      assert.equal(
        await evaluate(`(async () => {
    const token = window.fixtureToken;
    const state = await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':token}})).json();
    return state.sessions.find(row => row.id === ${existingActive.rowId}).metadata.alias;
  })()`),
        'remote name'
      );
      await evaluate("document.querySelector('#manage-dialog').close()");
      await waitFor(
        `Array.from(document.querySelectorAll('.session-row')).some(row => row.dataset.sessionKey === ${JSON.stringify(existingKey)} && row.textContent.includes('remote name'))`
      );
      await evaluate(`[...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(existingKey)})
    .dispatchEvent(new MouseEvent('contextmenu', {bubbles:true}))`);
      await evaluate(`window.fetchBeforeCompletedLabel = window.fetch;
    window.fetch = async function (route, options) {
      const response = await window.fetchBeforeCompletedLabel.apply(this, arguments);
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/sessions/labels' && response.ok) {
        window.completedLabelHeld = true;
        await new Promise(resolve => { window.releaseCompletedLabel = resolve; });
      }
      return response;
    };
    document.querySelector('#session-alias').value = 'completed before switching';
    document.querySelector('#manage-form').requestSubmit()`);
      await waitFor('window.completedLabelHeld === true');
      await evaluate("document.querySelector('#manage-dialog').close()");
      await waitFor(
        `!![...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(childKey)})`
      );
      await evaluate(`[...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(childKey)})
    .dispatchEvent(new MouseEvent('contextmenu', {bubbles:true}))`);
      await waitFor(
        `document.querySelector('#manage-dialog').open && document.querySelector('#session-identity').textContent.includes(${JSON.stringify(childActive.sessionId)})`
      );
      await evaluate('window.releaseCompletedLabel(); window.fetch = window.fetchBeforeCompletedLabel');
      await sleep(300);
      assert.equal(
        await evaluate(
          `document.querySelector('#manage-dialog').open && document.querySelector('#session-identity').textContent.includes(${JSON.stringify(childActive.sessionId)})`
        ),
        true
      );
      await evaluate("document.querySelector('#manage-dialog').close()");
      await waitFor(
        `!![...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(existingKey)})`
      );
      await evaluate(`window.confirm = () => true;
    [...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(existingKey)}).click()`);
      await waitFor(
        `document.querySelector('.session-row.active')?.dataset.sessionKey === ${JSON.stringify(existingKey)} && document.querySelector('#run-status').textContent === '入力待ち'`
      );
      await evaluate(`window.confirm = () => false;
    window.exportRequestsBefore = window.syntheticRequests.filter(request => request.path === '/api/history/export').length;
    document.querySelector('#export-current').click(); document.querySelector('#export-form').requestSubmit()`);
      assert.equal(
        await evaluate(
          "document.querySelector('#export-dialog').open && document.querySelector('#export-cli').disabled && !document.querySelector('#export-cli').checked"
        ),
        true
      );
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/history/export').length"),
        await evaluate('window.exportRequestsBefore')
      );
      await evaluate(`window.confirm = () => true;
    window.showSaveFilePicker = async () => ({createWritable: async () => {
      const decoder = new TextDecoder(); window.existingExportText = '';
      return { write: async chunk => { window.existingExportText += decoder.decode(chunk, {stream:true}); },
        close: async () => { window.existingExportText += decoder.decode(); window.existingExportClosed = true; },
        abort: async () => { window.existingExportAborted = true; } };
    }});
    document.querySelector('#export-dialog').close();
    document.querySelector('#export-current').click();
    document.querySelector('#export-form').requestSubmit()`);
      await waitFor("window.existingExportClosed === true && !document.querySelector('#export-dialog').open");
      const existingExport = await evaluate('window.existingExportText');
      const exportManifest = JSON.parse(existingExport.split('\n')[0]);
      assert.equal(exportManifest.format, 'acp-local-ide-rust-history');
      assert.equal(exportManifest.schemaVersion, 2);
      assert.ok(existingExport.includes('no-permission synthetic image'));
      assert.ok(
        existingExport
          .trim()
          .split('\n')
          .some((line) => JSON.parse(line).source === 'media')
      );
      const existingExportRequest = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/history/export').body)"
      );
      assert.deepEqual(existingExportRequest, {
        rowId: existingActive.rowId,
        agentProfileId: existingActive.agentProfileId,
        agentSessionId: existingActive.sessionId
      });
      // The browser must not collect a large JSONL in a Blob when a file picker
      // is available. This stream and writable are synthetic, with no disk write.
      await evaluate(`{
    const original = window.fetch; let remaining = 34 * 1024 * 1024;
    window.fetch = function (input, options) {
      if (new URL(typeof input === 'string' ? input : input.url, location.href).pathname === '/api/history/export') {
        window.fetch = original;
        return Promise.resolve(new Response(new ReadableStream({pull(controller) {
          const data = new Uint8Array(Math.min(65536, remaining)); data.fill(32); remaining -= data.length;
          if (!remaining) data[data.length - 1] = 10;
          controller.enqueue(data); if (!remaining) controller.close();
        }}), {headers:{'content-type':'application/x-ndjson','content-length':String(34 * 1024 * 1024)}}));
      }
      return original.apply(this, arguments);
    };
    window.largeExportBytes = 0; window.largeExportWrites = 0; window.largeExportClosed = false; window.largeExportAborted = false;
    window.showSaveFilePicker = async () => ({createWritable: async () => ({
      write: async chunk => { window.largeExportBytes += chunk.length; window.largeExportWrites++; },
      close: async () => { window.largeExportClosed = true; }, abort: async () => { window.largeExportAborted = true; }
    })});
    document.querySelector('#export-current').click(); document.querySelector('#export-format').value = 'jsonl';
    document.querySelector('#export-form').requestSubmit();
  }`);
      await waitFor("window.largeExportClosed === true && !document.querySelector('#export-dialog').open");
      assert.equal(await evaluate('window.largeExportBytes'), 34 * 1024 * 1024);
      assert.ok((await evaluate('window.largeExportWrites')) > 1);
      assert.equal(await evaluate('window.largeExportAborted'), false);
      // A complete HTTP response with fewer bytes than advertised must abort the
      // temporary destination and never close it as a successful export.
      await evaluate(`{
    const original = window.fetch;
    window.fetch = function (input, options) {
      if (new URL(typeof input === 'string' ? input : input.url, location.href).pathname === '/api/history/export') {
        window.fetch = original;
        return Promise.resolve(new Response('{}\\n', {headers:{'content-type':'application/x-ndjson','content-length':'5'}}));
      }
      return original.apply(this, arguments);
    };
    window.truncatedExportClosed = false; window.truncatedExportAborted = false;
    window.showSaveFilePicker = async () => ({createWritable: async () => ({
      write: async () => {}, close: async () => { window.truncatedExportClosed = true; },
      abort: async () => { window.truncatedExportAborted = true; }
    })});
    document.querySelector('#export-current').click(); document.querySelector('#export-format').value = 'jsonl';
    document.querySelector('#export-form').requestSubmit();
  }`);
      await waitFor('window.truncatedExportAborted === true');
      assert.equal(await evaluate('window.truncatedExportClosed'), false);
      await evaluate("document.querySelector('#export-dialog').close()");
      await evaluate(`window.existingExportClosed = false;
    window.showSaveFilePicker = async options => { window.markdownSuggestedName = options.suggestedName; return {
      createWritable: async () => ({write: async blob => { window.markdownExportText = await blob.text(); },
        close: async () => { window.existingExportClosed = true; }, abort: async () => { window.existingExportAborted = true; }})}; };
    document.querySelector('#export-current').click();
    document.querySelector('#export-format').value = 'markdown'; document.querySelector('#export-form').requestSubmit()`);
      await waitFor("window.existingExportClosed === true && !document.querySelector('#export-dialog').open");
      assert.equal(await evaluate('window.markdownSuggestedName'), 'acp-local-ide-history.md');
      const markdownExport = await evaluate('window.markdownExportText');
      assert.ok(markdownExport.includes('no-permission synthetic image'));
      assert.ok(markdownExport.includes('[image: image/png]'));
      assert.ok(!markdownExport.includes('"source":"media"'));
      await evaluate(`window.showSaveFilePicker = () => new Promise(resolve => { window.releaseFormatPicker = resolve; });
    window.requestsBeforeFormatSwitch = window.syntheticRequests.filter(request => request.path === '/api/history/export').length;
    document.querySelector('#error-message').textContent = '';
    document.querySelector('#export-current').click(); document.querySelector('#export-format').value = 'markdown';
    document.querySelector('#export-form').requestSubmit()`);
      await waitFor("typeof window.releaseFormatPicker === 'function'");
      await evaluate(`document.querySelector('#export-format').value = 'jsonl';
    window.releaseFormatPicker({createWritable: async () => { throw new Error('stale file must not open'); }})`);
      await waitFor("document.querySelector('#error-message').textContent.includes('書き出しを中止')");
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/history/export').length"),
        await evaluate('window.requestsBeforeFormatSwitch')
      );
      await evaluate("document.querySelector('#export-dialog').close()");
      await evaluate(`window.showSaveFilePicker = async () => ({createWritable: async () => {
    const decoder = new TextDecoder(); window.existingExportText = '';
    return {write: async chunk => { window.existingExportText += decoder.decode(chunk, {stream:true}); },
      close: async () => { window.existingExportText += decoder.decode(); window.existingExportClosed = true; },
      abort: async () => { window.existingExportAborted = true; }};
  }});`);
      await evaluate(`window.confirm = () => false;
    document.querySelector('#all-logs').click(); document.querySelector('#export-form').requestSubmit()`);
      assert.equal(
        await evaluate(
          "document.querySelector('#export-dialog').open && document.querySelector('#export-scope').value === 'all' && !document.querySelector('#export-scope option[value=all]').disabled"
        ),
        true
      );
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/history/export-all').length"),
        0
      );
      await evaluate(`window.confirm = () => true;
    window.existingExportClosed = false;
    document.querySelector('#export-form').requestSubmit()`);
      await waitFor("window.existingExportClosed === true && !document.querySelector('#export-dialog').open");
      const allExport = (await evaluate('window.existingExportText')).trim().split('\n').map(JSON.parse);
      assert.equal(allExport[0].format, 'acp-local-ide-rust-history');
      assert.equal(allExport[0].schemaVersion, 2);
      assert.ok(allExport[0].sessions.length >= 2);
      assert.ok(
        allExport.some(
          (line) =>
            line.source === 'client' &&
            line.rowId === existingActive.rowId &&
            line.agentProfileId === existingActive.agentProfileId
        )
      );
      assert.deepEqual(
        await evaluate(
          "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/history/export-all').body)"
        ),
        {}
      );
      await evaluate(`window.showSaveFilePicker = () => new Promise(resolve => { window.releaseAllPicker = resolve; });
    window.allRequestsBeforeSwitch = window.syntheticRequests.filter(request => request.path === '/api/history/export-all').length;
    document.querySelector('#all-logs').click(); document.querySelector('#export-form').requestSubmit()`);
      await waitFor("typeof window.releaseAllPicker === 'function'");
      await evaluate(`document.querySelector('#export-scope').value = 'current';
    window.releaseAllPicker({createWritable: async () => { throw new Error('stale file must not open'); }})`);
      await waitFor("document.querySelector('#error-message').textContent.includes('書き出しを中止')");
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/history/export-all').length"),
        await evaluate('window.allRequestsBeforeSwitch')
      );
      await evaluate("document.querySelector('#export-dialog').close()");
      await evaluate(`window.showSaveFilePicker = () => new Promise(resolve => { window.releaseExistingPicker = resolve; });
    document.querySelector('#error-message').textContent = '';
    window.exportRequestsBeforeSwitch = window.syntheticRequests.filter(request => request.path === '/api/history/export').length;
    document.querySelector('#export-current').click(); document.querySelector('#export-form').requestSubmit()`);
      await waitFor("typeof window.releaseExistingPicker === 'function'");
      await openAnother();
      await waitFor(
        `document.querySelector('.session-row.active')?.dataset.sessionKey !== ${JSON.stringify(existingKey)} && document.querySelector('#run-status').textContent === '入力待ち'`
      );
      await evaluate(
        "window.releaseExistingPicker({createWritable: async () => { throw new Error('stale file must not open'); }})"
      );
      await waitFor("document.querySelector('#error-message').textContent.includes('書き出しを中止')");
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/history/export').length"),
        await evaluate('window.exportRequestsBeforeSwitch')
      );
      await evaluate("document.querySelector('#export-dialog').close()");
      await waitFor(
        "!!document.querySelector('.session-row.active') && document.querySelector('#run-status').textContent === '入力待ち'"
      );
      const exportWriteActive = await evaluate(`(async () => {
    const token = window.fixtureToken;
    return (await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':token}})).json()).active;
  })()`);
      await waitFor(
        `document.querySelector('.session-row.active')?.dataset.sessionKey === ${JSON.stringify(JSON.stringify(['profile', exportWriteActive.agentProfileId, exportWriteActive.sessionId, exportWriteActive.rowId]))}`
      );
      await evaluate(`window.showSaveFilePicker = async () => ({createWritable: async () => ({
      write: async () => { window.heldExportWrite = true; await new Promise(resolve => { window.releaseExportWrite = resolve; }); },
      close: async () => { window.staleExportClosed = true; },
      abort: async () => { window.staleExportAborted = true; }
    })});
    document.querySelector('#export-current').click(); document.querySelector('#export-form').requestSubmit()`);
      await waitFor('window.heldExportWrite === true');
      await openAnother();
      await waitFor(`(async () => (await (await fetch('/api/state', {headers:{
    'X-Copilot-Local-Token':window.fixtureToken}})).json()).active?.rowId !== ${exportWriteActive.rowId})()`);
      await waitFor(
        `!!document.querySelector('.session-row.active') && document.querySelector('.session-row.active').dataset.sessionKey !== ${JSON.stringify(JSON.stringify(['profile', exportWriteActive.agentProfileId, exportWriteActive.sessionId, exportWriteActive.rowId]))}`
      );
      await evaluate('window.releaseExportWrite()');
      await waitFor('window.staleExportAborted === true');
      assert.notEqual(await evaluate('window.staleExportClosed'), true);
      await evaluate("document.querySelector('#export-dialog').close()");
      const deleteActive = await evaluate(`(async () => {
    const token = window.fixtureToken;
    return (await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':token}})).json()).active;
  })()`);
      assert.equal(deleteActive.cwd, exportWriteActive.cwd);
      const deleteKey = JSON.stringify([
        'profile',
        exportWriteActive.agentProfileId,
        exportWriteActive.sessionId,
        exportWriteActive.rowId
      ]);
      const activeKey = JSON.stringify([
        'profile',
        deleteActive.agentProfileId,
        deleteActive.sessionId,
        deleteActive.rowId
      ]);
      await waitFor(
        `!![...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(deleteKey)})`
      );
      await evaluate(`[...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(deleteKey)})
    .dispatchEvent(new MouseEvent('contextmenu', {bubbles:true}))`);
      await waitFor(
        "document.querySelector('#manage-dialog').open && !document.querySelector('#delete-session').disabled"
      );
      await evaluate("window.confirm = () => false; document.querySelector('#delete-session').click()");
      assert.equal(
        await evaluate(
          "window.syntheticRequests.filter(request => request.path === '/api/agent/sessions/delete').length"
        ),
        0
      );
      await evaluate(`(() => {
    window.confirm = () => true;
    window.fetchBeforeAgentDelete = window.fetch;
    window.fetch = async function(input, options) {
      const response = await window.fetchBeforeAgentDelete.apply(this, arguments);
      if (new URL(typeof input === 'string' ? input : input.url, location.href).pathname === '/api/agent/sessions/delete') {
        window.agentDeleteResponseHeld = true;
        await new Promise(resolve => { window.releaseAgentDelete = resolve; });
      }
      return response;
    };
    document.querySelector('#delete-session').click();
  })()`);
      await waitFor('window.agentDeleteResponseHeld === true');
      const agentDeleteRequest = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/agent/sessions/delete').body)"
      );
      assert.deepEqual(agentDeleteRequest, {
        target: { sessionId: deleteActive.sessionId, epoch: deleteActive.epoch },
        session: {
          rowId: exportWriteActive.rowId,
          agentProfileId: exportWriteActive.agentProfileId,
          agentSessionId: exportWriteActive.sessionId,
          confirmSessionId: exportWriteActive.sessionId
        }
      });
      await evaluate(`document.querySelector('#manage-dialog').close();
    [...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(activeKey)})
      .dispatchEvent(new MouseEvent('contextmenu', {bubbles:true}))`);
      await waitFor(
        `document.querySelector('#manage-dialog').open && document.querySelector('#session-identity').textContent.includes(${JSON.stringify(deleteActive.sessionId)})`
      );
      assert.equal(await evaluate("document.querySelector('#delete-session').disabled"), true);
      await evaluate('window.releaseAgentDelete(); window.fetch = window.fetchBeforeAgentDelete');
      await waitFor(`(async () => {
    const state = await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':window.fixtureToken}})).json();
    return state.sessions.some(row => row.id === ${exportWriteActive.rowId} && row.metadata?._acpLocalAgentDeletion?.status === 'removed_from_list');
  })()`);
      assert.equal(
        await evaluate(
          `document.querySelector('#manage-dialog').open && document.querySelector('#session-identity').textContent.includes(${JSON.stringify(deleteActive.sessionId)})`
        ),
        true
      );
      await evaluate("document.querySelector('#manage-dialog').close()");
      await evaluate(`[...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(deleteKey)})
    .dispatchEvent(new MouseEvent('contextmenu', {bubbles:true}))`);
      await waitFor("document.querySelector('#rust-agent-delete-status').textContent.includes('一覧からの削除に成功')");
      assert.equal(await evaluate("document.querySelector('#delete-session').disabled"), true);
      await evaluate(`window.localConfirmText = '';
    window.confirm = text => { window.localConfirmText = text; return false; };
    document.querySelector('#rust-local-delete').click()`);
      await waitFor(
        "window.localConfirmText.includes('会話記録') && !document.querySelector('#rust-local-delete').disabled"
      );
      assert.match(await evaluate('window.localConfirmText'), /Copilot CLI や GitHub 側の会話/);
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/sessions/delete').length"),
        0
      );
      const localPreviewRequest = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/sessions/delete/preview').body)"
      );
      assert.deepEqual(localPreviewRequest, {
        rowId: exportWriteActive.rowId,
        agentProfileId: exportWriteActive.agentProfileId,
        agentSessionId: exportWriteActive.sessionId
      });
      await evaluate(`(() => {
    window.confirm = () => true;
    window.fetchBeforeLocalDelete = window.fetch;
    window.fetch = async function(input, options) {
      const response = await window.fetchBeforeLocalDelete.apply(this, arguments);
      if (new URL(typeof input === 'string' ? input : input.url, location.href).pathname === '/api/sessions/delete') {
        window.localDeleteResponseHeld = true;
        await new Promise(resolve => { window.releaseLocalDelete = resolve; });
      }
      return response;
    };
    document.querySelector('#rust-local-delete').click();
  })()`);
      await waitFor('window.localDeleteResponseHeld === true');
      const localDeleteRequest = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/sessions/delete').body)"
      );
      assert.equal(localDeleteRequest.preview.rowId, exportWriteActive.rowId);
      assert.equal(localDeleteRequest.preview.agentProfileId, exportWriteActive.agentProfileId);
      assert.equal(localDeleteRequest.preview.agentSessionId, exportWriteActive.sessionId);
      assert.match(localDeleteRequest.preview.fingerprint, /^[a-f0-9]{64}$/);
      // The deletion event invalidates the saved list before the history rows are redrawn.
      await waitFor(`(() => {
    const keys = [...document.querySelectorAll('.session-row')].map(row => row.dataset.sessionKey);
    return !keys.includes(${JSON.stringify(deleteKey)}) && keys.includes(${JSON.stringify(activeKey)});
  })()`);
      await evaluate(`document.querySelector('#manage-dialog').close();
    [...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(activeKey)})
      .dispatchEvent(new MouseEvent('contextmenu', {bubbles:true}))`);
      await waitFor(
        `document.querySelector('#manage-dialog').open && document.querySelector('#session-identity').textContent.includes(${JSON.stringify(deleteActive.sessionId)})`
      );
      await evaluate('window.releaseLocalDelete(); window.fetch = window.fetchBeforeLocalDelete');
      await waitFor(`(async () => {
    const state = await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':window.fixtureToken}})).json();
    return !state.sessions.some(row => row.id === ${exportWriteActive.rowId}) && state.sessions.some(row => row.id === ${deleteActive.rowId});
  })()`);
      assert.equal(
        await evaluate(
          `document.querySelector('#manage-dialog').open && document.querySelector('#session-identity').textContent.includes(${JSON.stringify(deleteActive.sessionId)})`
        ),
        true
      );
      assert.equal(
        await evaluate(
          "window.syntheticRequests.filter(request => request.path === '/api/agent/sessions/delete').length"
        ),
        1
      );
      console.log(
        'Isolated existing UI local deletion: refusal, scoped preview, deletion and delayed response succeeded.'
      );
      await evaluate("document.querySelector('#manage-dialog').close()");
      const yoloOpen = await evaluate(`(async () => {
    const token = window.fixtureToken;
    const headers = {'X-Copilot-Local-Token':token, 'Content-Type':'application/json'};
    const state = await (await fetch('/api/state', {headers})).json();
    const response = await fetch('/api/open', {method:'POST', headers, body:JSON.stringify({
      target:{sessionId:state.active.sessionId, epoch:state.active.epoch},
      cwd:${JSON.stringify(setup.workspace)}, yoloRequested:true, yoloConsent:'request-cli-yolo'
    })});
    return {status:response.status, body:await response.text()};
  })()`);
      assert.equal(yoloOpen.status, 200, yoloOpen.body);
      await waitFor(`(async () => {
    const state = await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':window.fixtureToken}})).json();
    window.testYoloActive = state.active;
    return state.active?.yoloRequested === true && state.active.sessionId !== ${JSON.stringify(deleteActive.sessionId)};
  })()`);
      await waitFor(`!document.querySelector('#yolo-badge').hidden && document.querySelector('#yolo-badge').textContent === 'YOLO要求'
    && document.querySelector('#yolo-badge').title === 'CLI 全許可要求'`);
      console.log(
        'Isolated real Rust session shows an externally requested YOLO launch without claiming it was applied.'
      );
      await evaluate("document.querySelector('#new-chat').click()");
      await waitFor("document.querySelector('#new-dialog').open");
      assert.equal(await evaluate("document.querySelector('#rust-request-yolo').checked"), false);
      await evaluate(`window.yoloNewCount = window.syntheticRequests.filter(request => request.path === '/api/open').length;
    window.yoloNewConfirmation = ''; window.confirm = text => { window.yoloNewConfirmation = text; return false; };
    document.querySelector('#rust-request-yolo').checked = true; document.querySelector('#new-form').requestSubmit()`);
      await waitFor("window.yoloNewConfirmation.includes('--yolo')");
      assert.match(await evaluate('window.yoloNewConfirmation'), /作業場所:.*確認なしで行われる可能性/s);
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/open').length"),
        await evaluate('window.yoloNewCount')
      );
      assert.equal(await evaluate("document.querySelector('#rust-request-yolo').checked"), false);
      await evaluate(`window.confirm = () => { document.querySelector('#new-dialog').close(); return true; };
    document.querySelector('#rust-request-yolo').checked = true; document.querySelector('#new-form').requestSubmit()`);
      await waitFor("document.querySelector('#error-message').textContent.includes('開始を中止')");
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/open').length"),
        await evaluate('window.yoloNewCount')
      );
      await evaluate("document.querySelector('#new-chat').click()");
      await waitFor("document.querySelector('#new-dialog').open");
      assert.equal(await evaluate("document.querySelector('#rust-request-yolo').checked"), false);
      await evaluate(`window.confirm = () => { document.querySelector('#new-dialog').dispatchEvent(new Event('close')); return true; };
    document.querySelector('#rust-request-yolo').checked = true;
    document.querySelector('#new-form').requestSubmit()`);
      await waitFor(
        "window.syntheticRequests.filter(request => request.path === '/api/open').length === window.yoloNewCount + 1"
      );
      await waitFor(
        "!document.querySelector('#new-dialog').open && document.querySelector('#yolo-badge').textContent === 'YOLO要求'"
      );
      const selectedYoloOpen = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/open').body)"
      );
      assert.equal(selectedYoloOpen.yoloRequested, true);
      assert.equal(selectedYoloOpen.yoloConsent, 'request-cli-yolo');
      assert.deepEqual(selectedYoloOpen.target, {
        sessionId: (await evaluate('window.testYoloActive')).sessionId,
        epoch: (await evaluate('window.testYoloActive')).epoch
      });
      await evaluate("document.querySelector('#new-chat').click()");
      await waitFor("document.querySelector('#new-dialog').open");
      assert.equal(await evaluate("document.querySelector('#rust-request-yolo').checked"), false);
      await evaluate("document.querySelector('#new-dialog').close()");
      console.log(
        'Isolated existing UI YOLO selection: refusal, stale confirmation, explicit consent and reset succeeded.'
      );
      const yoloPriorActive = await evaluate('window.testYoloActive');
      const yoloPriorKey = JSON.stringify([
        'profile',
        yoloPriorActive.agentProfileId,
        yoloPriorActive.sessionId,
        yoloPriorActive.rowId
      ]);
      await waitFor(
        `!![...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(yoloPriorKey)})`
      );
      await evaluate(`[...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(yoloPriorKey)})
    .dispatchEvent(new MouseEvent('contextmenu', {bubbles:true}))`);
      await waitFor(
        "document.querySelector('#manage-dialog').open && !document.querySelector('#delete-session').disabled"
      );
      await evaluate("window.confirm = () => true; document.querySelector('#delete-session').click()");
      await waitFor(`(async () => {
    const state = await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':window.fixtureToken}})).json();
    window.reviewDeletion = state.sessions.find(row => row.id === ${yoloPriorActive.rowId})?.metadata?._acpLocalAgentDeletion;
    return window.reviewDeletion?.status === 'removed_from_list';
  })()`);
      await waitFor(
        "!document.querySelector('#toast').hidden && document.querySelector('#toast').textContent.includes('一覧からの削除に成功') && document.querySelector('#rust-agent-delete-status').textContent.includes('一覧からの削除に成功')"
      );
      await evaluate(`document.querySelector('#manage-dialog').close(); window.reviewConfirmation = '';
    window.confirm = text => { window.reviewConfirmation = text; return false; };
    window.reviewOpenCount = window.syntheticRequests.filter(request => request.path === '/api/open').length;
    [...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(yoloPriorKey)}).click()`);
      await waitFor("window.reviewConfirmation.includes('一覧から削除')");
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/open').length"),
        await evaluate('window.reviewOpenCount + 1')
      );
      await evaluate(`window.reviewStatuses = []; window.fetchBeforeReview = window.fetch;
    window.fetch = async function(route, options) {
      const response = await window.fetchBeforeReview.apply(this, arguments);
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/open') window.reviewStatuses.push(response.status);
      return response;
    };
    window.confirm = () => true;
    [...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(yoloPriorKey)}).click()`);
      await waitFor(
        "window.reviewStatuses.length === 2 && document.querySelector('#run-status').textContent !== '設定中'"
      );
      assert.equal(await evaluate('window.reviewStatuses[0]'), 409);
      assert.ok((await evaluate('window.reviewStatuses[1]')) >= 400);
      const reviewedOpen = await evaluate(
        "JSON.parse(window.syntheticRequests.findLast(request => request.path === '/api/open').body)"
      );
      assert.equal(reviewedOpen.confirmedAgentDeletionAttempt, (await evaluate('window.reviewDeletion')).attemptId);
      assert.deepEqual(reviewedOpen.session, {
        rowId: yoloPriorActive.rowId,
        agentProfileId: yoloPriorActive.agentProfileId,
        agentSessionId: yoloPriorActive.sessionId,
        workspace: yoloPriorActive.cwd
      });
      await evaluate('window.fetch = window.fetchBeforeReview');
      await waitFor(
        `document.querySelector('#run-status').textContent === '履歴を閲覧中' &&
          document.querySelector('#stop').hidden && document.querySelector('#stop').disabled &&
          [...document.querySelectorAll('.session-row')].some(row =>
            row.dataset.sessionKey === ${JSON.stringify(yoloPriorKey)} && row.getAttribute('aria-current') === 'true')`
      );
      await evaluate(
        "if (document.querySelector('#error-dialog').open) document.querySelector('#dismiss-error').click()"
      );
      console.log(
        'Isolated real Rust deletion-review resume: the fake agent rejected the deleted session, and the same saved history remained read-only.'
      );
      await evaluate("document.querySelector('#new-chat').click()");
      await waitFor("document.querySelector('#new-dialog').open");
      await evaluate("window.confirm = () => true; document.querySelector('#new-form').requestSubmit()");
      await waitFor(
        "!document.querySelector('#new-dialog').open && document.querySelector('#run-status').textContent === '入力待ち' && document.querySelector('#run-indicator').classList.contains('online')"
      );
      const restartTarget = await evaluate(`(async () =>
    (await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':window.fixtureToken}})).json()).active)()`);
      const restartKey = JSON.stringify([
        'profile',
        restartTarget.agentProfileId,
        restartTarget.sessionId,
        restartTarget.rowId
      ]);
      await searchReference();
      await evaluate("document.querySelector('#rust-mention-results button').click()");
      await waitFor("document.querySelector('#rust-reference-list').textContent.includes('reference-synthetic.txt')");
      await selectSyntheticImage();
      await waitFor("document.querySelectorAll('#attachment-preview .attachment-tile').length === 1");
      await evaluate(`document.querySelector('#prompt').value = 'synthetic input across server restart';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}))`);
      const restartOffset = output.length;
      fixture.stdin.write('restart\n');
      let restarted;
      const restartDeadline = Date.now() + 15000;
      while (Date.now() < restartDeadline) {
        const match = /ACPBROWSER_RESTART=([^\r\n]+)/.exec(output.slice(restartOffset));
        if (match) {
          restarted = JSON.parse(match[1]);
          break;
        }
        if (fixture.exitCode !== null || fixture.signalCode !== null)
          throw new Error(`Rust fixture failed to restart: ${errors}`);
        await sleep(50);
      }
      assert.ok(restarted, `Rust fixture did not restart: ${errors}`);
      const restartedOrigin = new URL(restarted.url).origin;
      assert.notEqual(restartedOrigin, origin);
      await command('Fetch.enable', {
        patterns: [
          { urlPattern: `${origin}/*`, requestStage: 'Request' },
          { urlPattern: `${restartedOrigin}/*`, requestStage: 'Request' }
        ]
      });
      await openFixture(command, evaluate, restarted, '/?existing-ui');
      await waitFor(`!location.hash && !!window.fixtureToken &&
    !![...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(restartKey)})`);
      assert.equal(await evaluate("document.querySelector('#prompt').value"), '');
      await evaluate(`window.confirm = () => true;
    [...document.querySelectorAll('.session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(restartKey)}).click()`);
      await waitFor(
        "document.querySelector('#run-status').textContent === '入力待ち' && document.querySelector('#run-indicator').classList.contains('online')"
      );
      assert.equal(await evaluate("document.querySelector('#prompt').value"), '');
      assert.equal(await evaluate("document.querySelectorAll('#attachment-preview .attachment-tile').length"), 0);
      assert.equal(await evaluate("document.querySelector('#rust-reference-list').textContent"), '');
      assert.equal(await evaluate("document.querySelector('#rust-persistent-composer')"), null);
      assert.equal(
        await evaluate("window.syntheticRequests.filter(request => request.path === '/api/prompt').length"),
        0
      );
      console.log('Isolated existing UI did not restore composer input after a server restart on a different port.');
      const setCommandDraft = (text) =>
        evaluate(`(() => {
          const input = document.querySelector('#prompt');
          input.value = ${JSON.stringify(text)};
          input.focus();
          input.dispatchEvent(new Event('input', {bubbles:true}));
        })()`);
      const commandOptions = "[...document.querySelectorAll('#commands [role=option]')]";
      const commandSelection = `document.getElementById(document.querySelector('#prompt').getAttribute('aria-activedescendant'))`;
      const commandKey = (key) =>
        evaluate(
          `document.querySelector('#prompt').dispatchEvent(new KeyboardEvent('keydown', {key:${JSON.stringify(key)}, bubbles:true, cancelable:true}))`
        );
      const scheduleCommandAdvertisement = async (name) => {
        await setCommandDraft(`command-fixture-${name}`);
        await evaluate("document.querySelector('#send').click()");
        await waitFor(
          "document.querySelector('#run-status').textContent === '入力待ち' && !document.querySelector('#prompt').value"
        );
      };
      await scheduleCommandAdvertisement('context');
      await setCommandDraft('/');
      await waitFor(`!document.querySelector('#commands').hidden && ${commandOptions}[0]?.textContent === '/usage'`);
      await commandKey('ArrowDown');
      assert.equal(await evaluate(`${commandSelection}?.textContent`), '/usage');
      await waitFor(`!document.querySelector('#commands').hidden && ${commandOptions}[0]?.title === 'Updated command'`);
      const refreshedCommands = await evaluate(`${commandOptions}.map(option => option.textContent)`);
      assert.equal(refreshedCommands[0], '/context');
      assert.equal(refreshedCommands.includes('/usage'), false);
      assert.equal(refreshedCommands.includes('/synthetic-skill'), false);
      assert.equal(await evaluate("document.querySelector('#prompt').hasAttribute('aria-activedescendant')"), false);
      await commandKey('ArrowDown');
      assert.equal(await evaluate(`${commandSelection}?.matches('#commands [aria-selected="true"]')`), true);

      await scheduleCommandAdvertisement('help');
      await setCommandDraft('/');
      await commandKey('Escape');
      await waitFor(`(async () => {
        const state = await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':window.fixtureToken}})).json();
        return state.active.commands.some(command => command.name === 'help' && command.description === 'Updated command');
      })()`);
      assert.equal(await evaluate("document.querySelector('#commands').hidden"), true);
      assert.equal(await evaluate("document.querySelector('#prompt').hasAttribute('aria-activedescendant')"), false);

      await setCommandDraft('/');
      await waitFor(`!document.querySelector('#commands').hidden && ${commandOptions}[0]?.textContent === '/help'`);
      await evaluate(`document.querySelector('#new-chat').focus();
        document.querySelector('#new-dialog').addEventListener('close', () => {
          window.newChatCloseCount = (window.newChatCloseCount ?? 0) + 1;
        });`);
      await pressKey('Enter', 'Enter', 13);
      await waitFor("document.querySelector('#new-dialog').open");
      await pressKey('Escape', 'Escape', 27);
      await waitFor('window.newChatCloseCount === 1');
      assert.equal(await evaluate('document.activeElement.id'), 'new-chat');
      await pressKey('Enter', 'Enter', 13);
      await waitFor("document.querySelector('#new-dialog').open");
      await evaluate("document.querySelector('#new-form button[type=submit]').focus()");
      await pressKey('Enter', 'Enter', 13);
      await waitFor(
        "window.newChatCloseCount === 2 && document.querySelector('#run-status').textContent === '入力待ち' && !document.querySelector('#prompt').value"
      );
      assert.equal(await evaluate('document.activeElement.id'), 'prompt');
      assert.equal(await evaluate("document.querySelector('#commands').hidden"), true);
      assert.equal(await evaluate(`${commandOptions}.length`), 0);
      await setCommandDraft('/');
      await waitFor(`${commandOptions}[0]?.textContent === '/usage'`);
      assert.equal(await evaluate(`${commandOptions}.some(option => option.title === 'Updated command')`), false);
      console.log(
        'Isolated ACP command advertisements refreshed open suggestions, preserved dismissal and reset on session change.'
      );
      await evaluate(`document.querySelector('#prompt').value = 'invalid-peer';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#send').click()`);
      await waitFor(`document.querySelector('#run-status').textContent === '未接続'
    && document.querySelector('#error-dialog').open
    && document.querySelector('#error-message').textContent.includes('invalid ACP message')
    && document.querySelector('#error-message').textContent.includes('outcome is unknown')`);
      assert.equal(await evaluate("document.querySelector('#send').disabled"), true);
      assert.doesNotMatch(await evaluate('document.body.textContent'), /synthetic-(protocol|stderr)-secret/);
      if (process.platform === 'darwin' && process.env.ACP_TEST_BUNDLED_SUPERVISOR) {
        fixture.stdin.write('expect-unconfirmed\n');
      }
      console.log('Isolated existing UI displayed a safe invalid ACP message and unknown-turn warning.');
      console.log(
        'Isolated existing UI with real Rust authentication, prompts, new sessions, confirmed resume and view-switch races succeeded; test-only assets.'
      );
      console.log(
        'Two isolated Chrome tabs and Rust preview: Git review, renewal, history, media inspection, export and session-switch races succeeded.'
      );
    }
  }
} finally {
  ws?.close();
  secondWs?.close();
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
