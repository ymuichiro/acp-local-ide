// Optional macOS browser integration test with isolated Chrome and synthetic data.
import assert from 'node:assert/strict';
import { previewSavedConversation } from './browser-history-actions.mjs';
import { createFixtureTrust, openFixture } from './browser-https.mjs';
import { spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout as sleep } from 'node:timers/promises';

const root = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const chromePath = process.env.ACP_TEST_CHROME || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
const temp = await fs.mkdtemp(path.join(os.tmpdir(), 'acp-raw-record-browser-'));
const profile = path.join(temp, 'profile');
const fixtureTrustConfig = await createFixtureTrust(root, path.join(temp, 'fixture-ca'));
const chrome = spawn(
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
  { stdio: 'ignore' }
);
let socket, fixture;
try {
  let port;
  for (let i = 0; i < 300 && !port; i++) {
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
    for (let i = 0; i < 300; i++) {
      try {
        if (await evaluate(expression)) return;
      } catch (error) {
        if (!/navigat|context|target/i.test(error.message)) throw error;
      }
      await sleep(50);
    }
    const status = await evaluate(`JSON.stringify({ backend:document.documentElement.dataset.backend,
      title:document.title, connection:document.querySelector('#connection-text')?.textContent,
      error:document.querySelector('#error-message')?.textContent, count:document.querySelectorAll('#history .session-row').length,
      history:document.querySelector('#history')?.textContent })`);
    throw new Error(`Chrome did not reach expected state: ${expression}; ${status}`);
  };
  await command('Page.enable');
  await command('Page.addScriptToEvaluateOnNewDocument', {
    source: `
    window.rawRecordRequests = [];
    const originalFetch = window.fetch;
    window.fetch = function (input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/history/export-record') window.rawRecordRequests.push(options?.body || '');
      return originalFetch.apply(this, arguments);
    };`
  });

  for (const mode of ['development', 'existing']) {
    const directory = path.join(temp, mode);
    await fs.mkdir(directory);
    await command('Page.setDownloadBehavior', { behavior: 'allow', downloadPath: directory });
    fixture = spawn(
      'cargo',
      [
        'test',
        '--test',
        'chrome_media_preview',
        'raw_record_browser_fixture',
        '--',
        '--ignored',
        '--exact',
        '--nocapture'
      ],
      {
        cwd: root,
        env: {
          ...process.env,
          ACP_TEST_IDENTITY_FILE: fixtureTrustConfig.file,
          ...(mode === 'existing' ? { ACP_TEST_BROWSER_EXISTING: '1' } : {})
        },
        stdio: ['pipe', 'pipe', 'pipe']
      }
    );
    let output = '',
      errors = '';
    fixture.stdout.setEncoding('utf8');
    fixture.stderr.setEncoding('utf8');
    fixture.stdout.on('data', (chunk) => {
      output += chunk;
    });
    fixture.stderr.on('data', (chunk) => {
      errors += chunk;
    });
    let setup;
    for (let i = 0; i < 600 && !setup; i++) {
      const match = /ACPBROWSER_FIXTURE=([^\r\n]+)/.exec(output);
      if (match) setup = JSON.parse(match[1]);
      else {
        if (fixture.exitCode !== null) throw new Error(`fixture exited: ${errors}`);
        await sleep(50);
      }
    }
    assert.ok(setup, 'fixture did not start');
    await openFixture(command, evaluate, setup);
    if (mode === 'development') {
      await waitFor(
        "document.querySelector('#connection')?.textContent === '接続中' && document.querySelector('#sessions .session-row [aria-label^=\"合成履歴 の保存履歴を閲覧\"]')"
      );
      await evaluate(
        'document.querySelector(\'#sessions .session-row [aria-label^="合成履歴 の保存履歴を閲覧"]\').click()'
      );
      await waitFor(
        "document.querySelector('#saved-history-messages')?.textContent.includes('読み取れない旧履歴') && document.querySelector('#saved-history-messages')?.textContent.includes('大きな履歴')"
      );
    } else {
      await waitFor('!location.hash');
      await previewSavedConversation(evaluate, waitFor, { title: '合成履歴' });
      await waitFor(
        "document.querySelector('#messages')?.textContent.includes('読み取れない旧履歴') && document.querySelector('#messages')?.textContent.includes('大きな履歴')"
      );
    }
    const container = mode === 'development' ? '#saved-history-messages' : '#messages';
    const findButton = (text) =>
      `[...document.querySelectorAll(${JSON.stringify(`${container} article`)})].find(article => article.textContent.includes(${JSON.stringify(text)}))?.querySelector('button${mode === 'existing' ? '.raw-history-export' : ''}')`;
    const confirm =
      mode === 'development'
        ? "document.querySelector('#confirmation-accept')"
        : "[...document.querySelectorAll('dialog[open] button')].find(button => button.textContent === '続ける')";
    const cancel =
      mode === 'development'
        ? "document.querySelector('#confirmation-cancel')"
        : "[...document.querySelectorAll('dialog[open] button')].find(button => button.textContent === 'キャンセル')";
    await evaluate(`${findButton('読み取れない旧履歴')}.click()`);
    await waitFor(`!!document.querySelector('dialog[open]') && !!${cancel}`);
    await evaluate(`${cancel}.click()`);
    await waitFor(`!document.querySelector('dialog[open]') && !${findButton('読み取れない旧履歴')}.disabled`);
    assert.equal(await evaluate('window.rawRecordRequests.length'), 0);
    await evaluate(`${findButton('読み取れない旧履歴')}.click()`);
    await waitFor(`!!document.querySelector('dialog[open]') && !!${confirm}`);
    await evaluate(`${confirm}.click()`);
    const outputFile = path.join(directory, 'acp-local-ide-record.bin');
    let actual;
    for (let i = 0; i < 300 && !actual; i++) {
      try {
        actual = await fs.readFile(outputFile);
      } catch (error) {
        if (error.code !== 'ENOENT') throw error;
        await sleep(50);
      }
    }
    if (!actual) {
      const status = await evaluate(`JSON.stringify({ requests: window.rawRecordRequests.length,
        error: document.querySelector('#error')?.textContent, errorMessage: document.querySelector('#error-message')?.textContent,
        dialog: [...document.querySelectorAll('dialog[open]')].map(node => node.textContent),
        notice: document.querySelector(${JSON.stringify(container)})?.textContent })`);
      throw new Error(
        `raw record download missing for ${mode}: ${status}; files: ${(await fs.readdir(directory)).join(',')}`
      );
    }
    assert.deepEqual(actual, Buffer.from([0xff, 0, 0x0a]));
    assert.equal(await evaluate('window.rawRecordRequests.length'), 1);
    const first = await evaluate('JSON.parse(window.rawRecordRequests[0])');
    assert.equal(first.agentProfileId, 'synthetic');
    assert.equal(first.agentSessionId, 'synthetic-record');
    assert.equal(first.cursor.source, 'legacy');
    await fs.rename(outputFile, path.join(directory, 'legacy.bin'));
    await evaluate(`${findButton('大きな履歴')}.click()`);
    await waitFor(`!!document.querySelector('dialog[open]') && !!${confirm}`);
    await evaluate(`${confirm}.click()`);
    actual = null;
    for (let i = 0; i < 300 && !actual; i++) {
      try {
        actual = await fs.readFile(outputFile);
      } catch (error) {
        if (error.code !== 'ENOENT') throw error;
        await sleep(50);
      }
    }
    assert.equal(JSON.parse(actual.toString()).data.text.length, 1024 * 1024);
    assert.equal(await evaluate('window.rawRecordRequests.length'), 2);
    assert.equal((await evaluate('JSON.parse(window.rawRecordRequests[1])')).cursor.source, 'event');
    if (mode === 'development') {
      await waitFor(`!${findButton('読み取れない旧履歴')}.disabled`);
      await evaluate(`${findButton('読み取れない旧履歴')}.click()`);
      await waitFor(`!!document.querySelector('dialog[open]') && !!${confirm}`);
      await evaluate("document.querySelector('#saved-history-close').click()");
      await evaluate(`${confirm}.click()`);
      await sleep(100);
      assert.equal(await evaluate('window.rawRecordRequests.length'), 2);
    } else {
      await waitFor(`!${findButton('読み取れない旧履歴')}.disabled`);
      await evaluate(`${findButton('読み取れない旧履歴')}.click()`);
      await waitFor(`!!document.querySelector('dialog[open]') && !!${confirm}`);
      // Force a target switch while the export confirmation is still pending.
      await evaluate(`[...document.querySelectorAll('#history .session-row')]
        .find(row => row.querySelector('.session-name').textContent === '別の合成履歴')
        .dispatchEvent(new MouseEvent('contextmenu', { bubbles: true }))`);
      await waitFor("!!document.querySelector('#manage-dialog[open] #manage-preview:enabled')");
      await evaluate("document.querySelector('#manage-preview').click()");
      await waitFor("document.querySelector('#session-title')?.textContent === '別の合成履歴'");
      await evaluate(`${confirm}.click()`);
      await sleep(100);
      assert.equal(await evaluate('window.rawRecordRequests.length'), 2);
    }
    fixture.stdin.end('\n');
    const code = await new Promise((resolve) => fixture.once('exit', resolve));
    assert.equal(code, 0, `fixture failed: ${errors}`);
    fixture = null;
  }
  console.log(
    'PASS: both Chrome interfaces exported exact synthetic record bytes; cancellation and stale selection were rejected'
  );
} finally {
  if (fixture && fixture.exitCode === null) {
    fixture.kill('SIGTERM');
  }
  socket?.close();
  chrome.kill('SIGTERM');
  await new Promise((resolve) => chrome.once('exit', resolve));
  await fs.rm(temp, { recursive: true, force: true });
}
