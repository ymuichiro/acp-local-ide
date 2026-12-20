// Isolated Chrome, Rust server and synthetic ACP only; no external model call.
import assert from 'node:assert/strict';
import { openHistoryTools } from './browser-history-actions.mjs';
import { createFixtureTrust, openFixture } from './browser-https.mjs';
import { spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout as sleep } from 'node:timers/promises';

const root = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const temp = await fs.mkdtemp(path.join(os.tmpdir(), 'acp-setup-form-browser-'));
const profile = path.join(temp, 'profile');
const fixtureTrustConfig = await createFixtureTrust(root, path.join(temp, 'fixture-ca'));
const chrome = spawn(
  process.env.ACP_TEST_CHROME || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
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
    for (let i = 0; i < 300; i++) {
      try {
        if (await evaluate(expression)) return;
      } catch (error) {
        if (!/navigat|context|target/i.test(error.message)) throw error;
      }
      await sleep(50);
    }
    const state = await evaluate(`JSON.stringify({error:document.querySelector('#error')?.textContent,
      agentError:document.querySelector('#agent-error')?.textContent, connection:document.querySelector('#connection')?.textContent,
      host:location.host,
      openRequests:window.syntheticOpenRequests, selected:document.querySelector('#workspaces')?.value,
      workspaceOptions:document.querySelector('#workspaces')?.options?.length, newDisabled:document.querySelector('#new-session')?.disabled,
      errorMessage:document.querySelector('#error-message')?.textContent, phase:document.querySelector('#phase')?.textContent,
      setup:document.querySelector('#setup-elicitation-dialog')?.outerHTML.slice(0,1000),
      newDialog:document.querySelector('#new-dialog')?.open, promptDisabled:document.querySelector('#prompt')?.disabled})`);
    throw new Error(`Chrome did not reach expected state: ${expression}; ${state}`);
  };
  await command('Page.enable');
  await command('Page.addScriptToEvaluateOnNewDocument', {
    source: `
    window.syntheticPageId = crypto.randomUUID();
    window.syntheticSetupAnswers = [];
    window.syntheticOpenRequests = [];
    const originalFetch = window.fetch;
    window.fetch = function (input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/setup-elicitation') window.syntheticSetupAnswers.push(options?.body || '');
      if (url.pathname === '/api/open') {
        const index = window.syntheticOpenRequests.push('pending') - 1;
        return originalFetch.apply(this, arguments).then((response) => { window.syntheticOpenRequests[index] = response.status; return response; }, (error) => { window.syntheticOpenRequests[index] = 'network error'; throw error; });
      }
      return originalFetch.apply(this, arguments);
    };`
  });
  for (const mode of ['development', 'existing'])
    for (const stage of ['initialize', 'session-new', 'listing', 'replaced', 'bidi', 'date', 'uri']) {
      console.log(`CHECK: ${mode} ${stage}`);
      const resultPath = path.join(temp, `result-${mode}-${stage}.json`);
      fixture = spawn(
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
            ACP_TEST_IDENTITY_FILE: fixtureTrustConfig.file,
            ACP_TEST_NODE: process.execPath,
            FAKE_REQUEST_SCOPED_FIELDS: '1',
            ...(stage === 'listing'
              ? { FAKE_REQUEST_SCOPED_LIST: '1' }
              : { ACP_TEST_BROWSER_SETUP_FORM: '1', FAKE_REQUEST_SCOPED_FORM: stage }),
            ...(['replaced', 'date', 'uri'].includes(stage) ? { FAKE_REQUEST_SCOPED_RESULT_FILE: resultPath } : {}),
            ...(stage === 'bidi' ? { ACP_TEST_BROWSER_SETUP_BIDI: '1', FAKE_REQUEST_SCOPED_BIDI: '1' } : {}),
            ...(['date', 'uri'].includes(stage) ? { FAKE_REQUEST_SCOPED_FORMAT: stage } : {}),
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
      for (let i = 0; i < 1800 && !setup; i++) {
        const match = /ACPBROWSER_FIXTURE=([^\r\n]+)/.exec(output);
        if (match) setup = JSON.parse(match[1]);
        else {
          if (fixture.exitCode !== null) throw new Error(`fixture exited: ${errors}`);
          await sleep(50);
        }
      }
      assert.ok(setup, `fixture did not start (${mode}, ${stage}); ${errors.slice(-1200)}`);
      const previousPageId = await evaluate('window.syntheticPageId ?? null');
      await openFixture(command, evaluate, setup);
      await waitFor(
        `location.host === ${JSON.stringify(setup.address)} && !location.hash && window.syntheticPageId &&
          window.syntheticPageId !== ${JSON.stringify(previousPageId)} &&
          document.querySelector('#login-dialog')?.open === false && document.querySelector('#logout')?.hidden === false`
      );
      if (stage === 'listing') {
        await waitFor(
          "!location.hash && document.querySelector('#prompt') && !document.querySelector('#prompt').disabled"
        );
        if (mode === 'development') {
          await waitFor("!document.querySelector('#discover-sessions').disabled");
          await evaluate("document.querySelector('#discover-sessions').click()");
        } else {
          await openHistoryTools(evaluate, waitFor);
          await evaluate("document.querySelector('#rust-discovery').open = true");
          await waitFor("!document.querySelector('#rust-discovery-search').disabled");
          await evaluate("document.querySelector('#rust-discovery-search').click()");
        }
      } else if (mode === 'development') {
        await waitFor(
          "!location.hash && document.querySelector('#new-session') && !document.querySelector('#new-session').disabled"
        );
        await evaluate("document.querySelector('#new-session').click()");
      } else {
        await waitFor(
          "!location.hash && document.querySelector('#new-chat') && !document.querySelector('#new-chat').disabled"
        );
        await evaluate("document.querySelector('#new-chat').click()");
        await waitFor("document.querySelector('#new-dialog').open && document.querySelector('#new-cwd').value");
        await evaluate("document.querySelector('#new-form').requestSubmit()");
      }
      await waitFor(
        "document.querySelector('#setup-elicitation-dialog').open && document.querySelector('#setup-elicitation-dialog .elicitation-card')"
      );
      const question = await evaluate("document.querySelector('#setup-elicitation-dialog').textContent");
      assert.match(question, /synthetic setup question/);
      assert.ok(
        question.includes(
          stage === 'initialize' ? '操作: 初期化' : stage === 'listing' ? '操作: 既存会話の検索' : '操作: 会話開始'
        )
      );
      assert.ok(question.includes('作業場所:') && question.includes('/project'));
      if (stage === 'bidi') {
        assert.ok(question.includes('\\u202e'));
        assert.ok(!question.includes('\u202e'));
      }
      if (mode === 'existing' && stage !== 'listing')
        assert.equal(await evaluate("document.querySelector('#new-dialog').open"), true);
      await command('Input.dispatchKeyEvent', {
        type: 'keyDown',
        key: 'Escape',
        code: 'Escape',
        windowsVirtualKeyCode: 27
      });
      await command('Input.dispatchKeyEvent', {
        type: 'keyUp',
        key: 'Escape',
        code: 'Escape',
        windowsVirtualKeyCode: 27
      });
      assert.equal(await evaluate("document.querySelector('#setup-elicitation-dialog').open"), true);
      if (stage === 'date' || stage === 'uri') {
        await evaluate(`{
        const card = document.querySelector('#setup-elicitation-dialog .elicitation-card');
        const input = card.querySelector('textarea'); input.value = ${JSON.stringify(stage === 'date' ? '2023-02-29' : 'https://example.com/%GG')}; input.dispatchEvent(new Event('input',{bubbles:true}));
        [...card.querySelectorAll('button')].find(button => button.textContent === '回答内容を確認').click();
      }`);
        await waitFor(
          "document.querySelector('#setup-elicitation-dialog').textContent.includes('必須項目と入力内容を確認')"
        );
        assert.equal(await evaluate('window.syntheticSetupAnswers.length'), 0);
      }
      const answerValue =
        stage === 'bidi'
          ? 'browser-\u202esynthetic'
          : stage === 'date'
            ? '2024-02-29'
            : stage === 'uri'
              ? 'https://example.com/a?x=1'
              : 'browser-synthetic';
      await evaluate(`{
      const card = document.querySelector('#setup-elicitation-dialog .elicitation-card');
      const input = card.querySelector('textarea'); input.value = ${JSON.stringify(answerValue)}; input.dispatchEvent(new Event('input',{bubbles:true}));
      [...card.querySelectorAll('button')].find(button => button.textContent === '回答内容を確認').click();
    }`);
      const expectedReview = stage === 'bidi' ? 'browser-\\u202esynthetic' : answerValue;
      await waitFor(
        `document.querySelector('#setup-elicitation-dialog pre:not([hidden])')?.textContent.includes(${JSON.stringify(expectedReview)})`
      );
      if (stage === 'replaced') {
        assert.ok(path.isAbsolute(setup.workspace));
        await fs.rename(setup.workspace, `${setup.workspace}-original`);
        await fs.mkdir(setup.workspace);
      }
      await evaluate(
        "[...document.querySelectorAll('#setup-elicitation-dialog button')].find(button => button.textContent === '回答を送信').click()"
      );
      if (stage === 'replaced') {
        await waitFor(`!document.querySelector('#setup-elicitation-dialog').open &&
        (document.querySelector('#agent-error')?.textContent || document.querySelector('#error-message')?.textContent || '').includes('作業場所のフォルダーが変更')`);
        const result = JSON.parse(await fs.readFile(resultPath, 'utf8'));
        assert.deepEqual(result, [{ action: 'cancel' }]);
      } else {
        await waitFor(
          "!document.querySelector('#setup-elicitation-dialog').open && !document.querySelector('#prompt').disabled"
        );
        if (stage === 'date' || stage === 'uri') {
          const result = JSON.parse(await fs.readFile(resultPath, 'utf8'));
          assert.deepEqual(result, [{ action: 'accept', content: { answer: answerValue } }]);
        }
      }
      const answers = await evaluate('window.syntheticSetupAnswers.map(value => JSON.parse(value))');
      assert.equal(answers.length, 1);
      assert.equal(answers[0].action, 'accept');
      assert.deepEqual(answers[0].content, { answer: answerValue });
      assert.equal(Object.hasOwn(answers[0], 'requestId'), false);
      fixture.stdin.end('\n');
      const code = await new Promise((resolve) => fixture.once('exit', resolve));
      assert.equal(code, 0, `fixture failed: ${errors}`);
      fixture = null;
    }
  console.log(
    'PASS: isolated Chrome handled setup and discovery questions, dates, URIs, replaced workspaces and visible directional controls in both interfaces'
  );
} finally {
  if (fixture && fixture.exitCode === null) fixture.kill('SIGTERM');
  socket?.close();
  chrome.kill('SIGTERM');
  await new Promise((resolve) => chrome.once('exit', resolve));
  await fs.rm(temp, { recursive: true, force: true });
}
