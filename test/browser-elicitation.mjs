// Isolated Chrome, Rust server and synthetic ACP; no external model request.
import assert from 'node:assert/strict';
import { createFixtureTrust, openFixture, submitFixtureLogin } from './browser-https.mjs';
import { spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout as sleep } from 'node:timers/promises';
import { sessionIdentity } from '../public/activity.mjs';

const root = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const chromePath = process.env.ACP_TEST_CHROME || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
const temp = await fs.mkdtemp(path.join(os.tmpdir(), 'acp-form-browser-'));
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
    const status = await evaluate(`JSON.stringify({error:document.querySelector('#error')?.textContent,
      errorMessage:document.querySelector('#error-message')?.textContent, phase:document.querySelector('#phase')?.textContent,
      run:document.querySelector('#run-status')?.textContent, cards:document.querySelectorAll('.elicitation-card').length,
      preferenceWrites:window.syntheticPreferenceWrites?.length, notificationDisabled:document.querySelector('#notification-error')?.disabled,
      notificationPressed:document.querySelector('#notification-error')?.getAttribute('aria-pressed'),
      notificationNotice:document.querySelector('#rust-notification-notice')?.textContent,
      notificationMenuHidden:document.querySelector('#notification-menu')?.hidden,
      notificationMenuInert:document.querySelector('#notification-menu')?.inert,
      notificationPreferencesHidden:document.querySelector('#notification-preferences')?.hidden,
      messages:document.querySelector('#messages')?.textContent.slice(-600)})`);
    throw new Error(`Chrome did not reach expected state: ${expression}; ${status}`);
  };
  await command('Page.enable');
  await command('Page.addScriptToEvaluateOnNewDocument', {
    source: `
    window.syntheticAnswers = [];
    window.syntheticLiveActions = [];
    window.syntheticOpens = 0;
    window.syntheticPreferenceWrites = [];
    const originalFetch = window.fetch;
    window.fetch = function (input, options) {
      const url = new URL(typeof input === 'string' ? input : input.url, location.href);
      if (url.pathname === '/api/elicitation') {
        window.syntheticAnswers.push(options?.body || '');
        if (window.syntheticAnswerBranchChanged) {
          window.syntheticAnswerBranchChanged = false;
          return Promise.resolve(Response.json({ error: 'Branch changed', details: { kind: 'branch_changed' } }, { status: 409 }));
        }
      }
      if (url.pathname === '/api/open') window.syntheticOpens++;
      if (['/api/permission', '/api/cancel'].includes(url.pathname)) window.syntheticLiveActions.push(url.pathname);
      if (url.pathname === '/api/notifications/preferences') window.syntheticPreferenceWrites.push(options?.body || '');
      if (url.pathname === '/api/media' && window.syntheticHoldMedia) {
        const result = window.syntheticHoldMedia === 'invalid'
          ? new Response('bad media', { headers: { 'Content-Type': 'text/plain' } })
          : originalFetch.apply(this, arguments);
        window.syntheticHoldMedia = null;
        return new Promise((resolve) => { window.releaseSyntheticMedia = () => resolve(result); });
      }
      return originalFetch.apply(this, arguments);
    };`
  });
  for (const mode of ['development', 'existing']) {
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
          FAKE_AGENT_NAME: 'Copilot',
          FAKE_SESSION_FILE: path.join(temp, `sessions-${mode}.json`),
          ...(mode === 'existing' ? { ACP_TEST_BROWSER_EXISTING: '1', ACP_TEST_BROWSER_MISSING_RESUME: '1' } : {})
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
    await waitFor("!location.hash && document.querySelector('#prompt') && !document.querySelector('#prompt').disabled");
    const liveRow = mode === 'development' ? '#sessions .session-row button' : '.session-row[aria-current="true"]';
    if (mode === 'existing') await evaluate("document.querySelector('#sidebar-toggle').click()");
    await waitFor(`!!document.querySelector(${JSON.stringify(liveRow)})`);
    await evaluate(`document.querySelector(${JSON.stringify(liveRow)}).click()`);
    await waitFor("document.activeElement === document.querySelector('#prompt')");
    assert.equal(await evaluate('window.syntheticOpens'), 0);
    if (mode === 'existing') {
      const appearance = async (scheme, contrast = 'no-preference', transparency = 'no-preference') => {
        await command('Emulation.setEmulatedMedia', {
          features: [
            { name: 'prefers-color-scheme', value: scheme },
            { name: 'prefers-contrast', value: contrast },
            { name: 'prefers-reduced-transparency', value: transparency }
          ]
        });
        return evaluate(`(() => {
          const styles = getComputedStyle(document.querySelector('#sidebar'));
          const foreground = getComputedStyle(document.querySelector('#history-heading')).color;
          const body = getComputedStyle(document.body).backgroundColor;
          const ctx = document.createElement('canvas').getContext('2d');
          const sample = (...colors) => {
            ctx.clearRect(0, 0, 1, 1);
            for (const color of colors) {
              ctx.fillStyle = color;
              ctx.fillRect(0, 0, 1, 1);
            }
            const pixel = ctx.getImageData(0, 0, 1, 1).data;
            return { luminance: [...pixel.slice(0, 3)].map(channel => {
              const value = channel / 255;
              return value <= 0.04045 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4;
            }).reduce((sum, value, index) => sum + value * [0.2126, 0.7152, 0.0722][index], 0), alpha: pixel[3] };
          };
          const a = sample(foreground).luminance, b = sample(body, styles.backgroundColor).luminance;
          return {
            background: body, filter: styles.backdropFilter, border: styles.borderColor,
            alpha: sample(styles.backgroundColor).alpha,
            ratio: (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05)
          };
        })()`);
      };
      const light = await appearance('light');
      const dark = await appearance('dark');
      assert.notEqual(light.background, dark.background);
      for (const [scheme, glass] of [
        ['light', light],
        ['dark', dark]
      ]) {
        assert.match(glass.filter, /blur/);
        assert.ok(glass.ratio >= 4.5, `${scheme} glass text contrast: ${glass.ratio}`);
        const opaque = await appearance(scheme, 'no-preference', 'reduce');
        assert.equal(opaque.filter, 'none');
        assert.equal(opaque.alpha, 255);
        const contrast = await appearance(scheme, 'more');
        assert.equal(contrast.filter, 'none');
        assert.notEqual(contrast.border, glass.border);
      }
      await command('Emulation.setEmulatedMedia', { features: [] });

      const request = await evaluate(`(async () => {
        const credential = window.fixtureToken;
        const response = await fetch('/api/synthetic-diagnostics-private-path?secret=private-query', {
          method: 'POST', headers: {'X-Copilot-Local-Token': credential}, body: 'private-body'
        });
        return { id: response.headers.get('X-Acp-Diagnostic-Id'), status: response.status };
      })()`);
      assert.equal(request.status, 404);
      assert.ok(request.id);
      await command('Browser.setDownloadBehavior', { behavior: 'allow', downloadPath: temp });
      await evaluate("document.querySelector('#rail-export').click()");
      await evaluate(
        "document.querySelector('#open-diagnostics').focus(); document.querySelector('#open-diagnostics').click()"
      );
      await waitFor("document.querySelector('#diagnostics-dialog').matches(':modal')");
      await evaluate("document.querySelector('#save-diagnostics').click()");
      await waitFor(
        "!document.querySelector('#diagnostics-dialog').open && document.activeElement.id === 'open-diagnostics'"
      );
      const download = path.join(temp, 'acp-local-ide-diagnostics.jsonl');
      let bytes;
      for (let i = 0; i < 120 && !bytes; i++) {
        try {
          bytes = await fs.readFile(download, 'utf8');
        } catch (error) {
          if (error.code !== 'ENOENT') throw error;
          await sleep(50);
        }
      }
      assert.ok(bytes, 'diagnostics download did not complete');
      assert.doesNotMatch(bytes, /private-path|private-query|private-body/);
      const diagnosticRows = bytes.trim().split('\n').map(JSON.parse);
      assert.equal(diagnosticRows[0].format, 'acp-local-ide-diagnostics');
      assert.ok(diagnosticRows.some((row) => row.correlationId === request.id && row.code === 'not_found'));
      await evaluate("document.querySelector('#export-dialog').close()");
    }

    const container = mode === 'development' ? '#elicitations' : '#elicitation-tray';
    const submit = async (text) => {
      const ready = mode === 'existing' ? " && document.querySelector('#run-status').textContent === '入力待ち'" : '';
      await waitFor(
        "!document.querySelector('#prompt').disabled && !document.querySelector('.elicitation-card')" + ready
      );
      await evaluate(`document.querySelector('#prompt').value=${JSON.stringify(text)};
        document.querySelector('#prompt').dispatchEvent(new Event('input',{bubbles:true}));
        ${mode === 'development' ? "document.querySelector('#prompt-form').requestSubmit()" : "document.querySelector('#send').click()"}`);
    };
    const button = (card, text) =>
      `[...${card}.querySelectorAll('button')].find(button => button.textContent === ${JSON.stringify(text)})`;
    const card = `document.querySelector(${JSON.stringify(`${container} .elicitation-card`)})`;
    await submit('elicitation-test');
    await waitFor(`${card}?.textContent.includes('synthetic question text')`);
    await evaluate(`${button(card, '回答内容を確認')}.click()`);
    await waitFor(`${card}?.textContent.includes('必須項目と入力内容を確認')`);
    assert.equal(await evaluate('window.syntheticAnswers.length'), 0);
    await evaluate(`{
      const card = ${card}; const input=card.querySelector('textarea'), select=card.querySelector('select');
      input.dispatchEvent(new CompositionEvent('compositionstart', {bubbles:true}));
      input.value='private-answer-sentinel'; input.dispatchEvent(new Event('input',{bubbles:true}));
      select.value='2'; select.dispatchEvent(new Event('change',{bubbles:true}));
      [...card.querySelectorAll('button')].find(button => button.textContent === '回答内容を確認').click();
    }`);
    await waitFor(`${card}?.textContent.includes('文字の変換を確定')`);
    assert.equal(await evaluate('window.syntheticAnswers.length'), 0);
    await evaluate(
      `${card}.querySelector('textarea').dispatchEvent(new CompositionEvent('compositionend', {bubbles:true}));
      ${mode === 'existing' ? `${button(card, '回答内容を確認')}.focus();` : ''} ${button(card, '回答内容を確認')}.click()`
    );
    await waitFor(`${card}?.querySelector('pre:not([hidden])')?.textContent.includes('private-answer-sentinel')`);
    if (mode === 'existing') {
      assert.equal(await evaluate(`document.activeElement === ${button(card, '回答を送信')}`), true);
      await evaluate(`${button(card, '編集に戻る')}.focus(); ${button(card, '編集に戻る')}.click()`);
      assert.equal(await evaluate(`document.activeElement === ${button(card, '回答内容を確認')}`), true);
      await evaluate(`${button(card, '回答内容を確認')}.click()`);
    }
    await evaluate(
      `${mode === 'existing' ? `${button(card, '回答を送信')}.focus();` : ''} ${button(card, '回答を送信')}.click()`
    );
    if (mode === 'existing') assert.equal(await evaluate('document.activeElement.id'), 'prompt');
    await waitFor(
      "document.querySelector('#messages')?.textContent.includes('FORM:accept:true') && !document.querySelector('.elicitation-card')"
    );
    assert.equal(await evaluate('window.syntheticAnswers.length'), 1);
    const accepted = await evaluate('JSON.parse(window.syntheticAnswers[0])');
    assert.equal(accepted.action, 'accept');
    assert.deepEqual(accepted.content, { answer: 'private-answer-sentinel', enabled: false });

    for (const [format, invalid, valid, hint] of [
      ['date', '2023-02-29', '2024-02-29', 'YYYY-MM-DD'],
      ['date-time', '2024-02-29T12:30:45', '2024-02-29T12:30:45+09:00', 'YYYY-MM-DDTHH:MM:SS+09:00'],
      ['email', 'alice..bob@example.com', 'alice+tag@example.com', 'name@example.com'],
      ['uri', 'https://example.com/%GG', 'https://example.com/a?x=1', 'https://example.com']
    ]) {
      const before = await evaluate('window.syntheticAnswers.length');
      const confirmations = await evaluate(
        "(document.querySelector('#messages')?.textContent.match(/FORM:accept:true/g) || []).length"
      );
      await submit(`elicitation-test-${format}`);
      await waitFor(`${card}?.querySelector('textarea')?.placeholder === ${JSON.stringify(hint)}`);
      await evaluate(`{
        const card = ${card}; const input = card.querySelector('textarea'), select = card.querySelector('select');
        input.value=${JSON.stringify(invalid)}; input.dispatchEvent(new Event('input',{bubbles:true}));
        select.value='2'; select.dispatchEvent(new Event('change',{bubbles:true}));
        [...card.querySelectorAll('button')].find(button => button.textContent === '回答内容を確認').click();
      }`);
      await waitFor(`${card}?.textContent.includes('必須項目と入力内容を確認')`);
      assert.equal(await evaluate('window.syntheticAnswers.length'), before);
      await evaluate(`{
        const card = ${card}, input = card.querySelector('textarea');
        input.value=${JSON.stringify(valid)}; input.dispatchEvent(new Event('input',{bubbles:true}));
        [...card.querySelectorAll('button')].find(button => button.textContent === '回答内容を確認').click();
      }`);
      await waitFor(`${card}?.querySelector('pre:not([hidden])')?.textContent.includes(${JSON.stringify(valid)})`);
      await evaluate(`${button(card, '回答を送信')}.click()`);
      await waitFor(`!${card} && window.syntheticAnswers.length === ${before + 1} &&
        (document.querySelector('#messages')?.textContent.match(/FORM:accept:true/g) || []).length > ${confirmations}`);
      const answer = await evaluate(`JSON.parse(window.syntheticAnswers[${before}])`);
      assert.equal(answer.action, 'accept');
      assert.deepEqual(answer.content, { answer: valid, enabled: false });
    }

    await submit('elicitation-test-two');
    await waitFor(`document.querySelectorAll(${JSON.stringify(`${container} .elicitation-card`)}).length === 2`);
    const first = `[...document.querySelectorAll(${JSON.stringify(`${container} .elicitation-card`)})].find(card => card.textContent.includes('synthetic question text'))`;
    const second = `[...document.querySelectorAll(${JSON.stringify(`${container} .elicitation-card`)})].find(card => card.textContent.includes('second synthetic question'))`;
    await evaluate(`${button(first, 'キャンセル')}.click()`);
    await waitFor(`!${first} && !!${second}`);
    await evaluate(`${button(second, '回答を拒否')}.click()`);
    await waitFor(
      "document.querySelector('#messages')?.textContent.includes('FORM:cancel:false:SECOND:decline') && !document.querySelector('.elicitation-card')"
    );
    assert.deepEqual(await evaluate('window.syntheticAnswers.map(value => JSON.parse(value).action)'), [
      'accept',
      'accept',
      'accept',
      'accept',
      'accept',
      'cancel',
      'decline'
    ]);

    await submit('plan-test no-permission');
    const plan = mode === 'development' ? '#agent-plan-entries' : '#acp-plan-list';
    await waitFor(
      `document.querySelector(${JSON.stringify(plan)})?.textContent.includes('Inspect') && document.querySelector(${JSON.stringify(plan)})?.textContent.includes('Implement')`
    );
    const entries = await evaluate(
      `[...document.querySelectorAll(${JSON.stringify(`${plan} li`)})].map(node => node.textContent)`
    );
    assert.equal(entries.length, 2);
    assert.ok(entries[0].includes('完了'));
    assert.ok(entries[1].includes('進行中'));
    assert.ok(!entries.join('').includes('Old plan'));
    const mentionResults = mode === 'development' ? '#mention-results' : '#rust-mention-results';
    const referenceTray = mode === 'development' ? '#prompt-references' : '#rust-reference-list';
    const userReference =
      mode === 'development'
        ? "[...document.querySelectorAll('#messages article')].findLast(node => node.querySelector('h3')?.textContent === 'あなた' && node.textContent.includes('reference-browser.txt'))"
        : "[...document.querySelectorAll('#messages .message.user')].findLast(node => node.querySelector('.message-references')?.textContent.includes('reference-browser.txt'))";
    await waitFor("!document.querySelector('#prompt').disabled");
    await evaluate(`{
      const input = document.querySelector('#prompt'); input.focus(); input.value='@reference-browser';
      input.setSelectionRange(input.value.length, input.value.length); input.dispatchEvent(new Event('input',{bubbles:true}));
    }`);
    await waitFor(
      `[...document.querySelectorAll(${JSON.stringify(`${mentionResults} button`)})].some(button => button.textContent.includes('reference-browser.txt'))`
    );
    await evaluate(
      `[...document.querySelectorAll(${JSON.stringify(`${mentionResults} button`)})].find(button => button.textContent.includes('reference-browser.txt')).click()`
    );
    await waitFor(
      `document.querySelector(${JSON.stringify(referenceTray)})?.textContent.includes('reference-browser.txt') && document.querySelector('#prompt').value === ''`
    );
    await evaluate(
      mode === 'development'
        ? "document.querySelector('#prompt-form').requestSubmit()"
        : "document.querySelector('#send').click()"
    );
    await waitFor(
      `${userReference} && document.querySelector('#messages')?.textContent.includes('resource_link') && !document.querySelector('#prompt').disabled`
    );
    if (mode === 'existing') assert.match(await evaluate(`${userReference}.textContent`), /取得は未確認/);
    await evaluate('window.beforeFormReload = true');
    await command('Page.reload');
    await submitFixtureLogin(evaluate, setup);
    await waitFor(
      `!window.beforeFormReload && !location.hash && ${userReference} && !document.querySelector('#prompt').disabled`
    );
    await submit('/question question-fixture');
    await waitFor(`${card}?.textContent.includes('選択と追記を入力してください')`);
    await evaluate(`${button(card, '回答内容を確認')}.click()`);
    assert.equal(await evaluate('window.syntheticAnswers.length'), 0);
    await evaluate(`{
      const card = ${card};
      const select = card.querySelector('select');
      select.value = [...select.options].find((option) => option.textContent === 'blue').value;
      select.dispatchEvent(new Event('change', {bubbles:true}));
      const note = card.querySelector('textarea');
      note.value = '日本語の回答'; note.dispatchEvent(new Event('input', {bubbles:true}));
      ${button('card', '回答内容を確認')}.click();
    }`);
    await waitFor(`${button(card, '回答を送信')}?.hidden === false`);
    await evaluate(`window.syntheticAnswerBranchChanged = true; ${button(card, '回答を送信')}.click()`);
    await waitFor(`${card}?.textContent.includes('回答は送信されていません')`);
    assert.equal(await evaluate(`${button(card, 'キャンセル')}.matches(':disabled')`), false);
    assert.equal(await evaluate(`${button(card, '回答を送信')}.matches(':disabled')`), false);
    assert.equal(await evaluate('window.syntheticAnswers.length'), 1);
    await evaluate(`${button(card, '回答を送信')}.click()`);
    await waitFor(
      "document.querySelector('#messages').textContent.includes('ANSWER:blue:日本語の回答') && !document.querySelector('.elicitation-card')"
    );
    assert.deepEqual(
      await evaluate(
        'window.syntheticAnswers.map((body) => { const { action, content } = JSON.parse(body); return { action, content }; })'
      ),
      [
        { action: 'accept', content: { choice: 'blue', note: '日本語の回答' } },
        { action: 'accept', content: { choice: 'blue', note: '日本語の回答' } }
      ]
    );
    await submit('/question question-fixture');
    await waitFor(`${card}?.textContent.includes('選択と追記を入力してください')`);
    await evaluate(`${button(card, 'キャンセル')}.click()`);
    await waitFor("!document.querySelector('.elicitation-card') && !document.querySelector('#prompt').disabled");
    await submit('/question question-invalid-fixture');
    await waitFor(
      "document.querySelector('#messages').textContent.includes('確認質問をフォームで表示できませんでした') && !document.querySelector('.elicitation-card') && !document.querySelector('#prompt').disabled"
    );
    await submit('reply-content-test');
    await waitFor(
      "document.querySelector('#messages').textContent.includes('返信の末尾') && !document.querySelector('#prompt').disabled"
    );
    assert.equal(
      await evaluate(
        "!![...document.querySelectorAll('.message-resource a')].find(link => link.href.startsWith('javascript:'))"
      ),
      false
    );
    assert.equal(
      await evaluate(
        "[...document.querySelectorAll('.message-resource p')].some(p => p.textContent.includes('音声プレーヤーを表示できません'))"
      ),
      true
    );
    const mediaButton = (text) =>
      `[...document.querySelectorAll('.message-resource button')].find(button => button.textContent === ${JSON.stringify(text)})`;
    await evaluate(`${mediaButton('画像を表示')}.click()`);
    await waitFor("document.querySelector('.message-resource img')?.naturalWidth === 1");
    await evaluate(`${mediaButton('音声プレーヤーを表示')}.click()`);
    await waitFor("document.querySelector('.message-resource audio')?.duration > 0");
    await evaluate('window.beforeMediaReload = true');
    await command('Page.reload');
    await submitFixtureLogin(evaluate, setup);
    await waitFor(
      `!window.beforeMediaReload && ${mediaButton('画像を表示')} && !document.querySelector('#prompt').disabled`
    );
    const loadMediaDuringRedraw = async (kind) => {
      await evaluate(`window.releaseSyntheticMedia = null; window.syntheticHoldMedia = ${JSON.stringify(kind)};
        window.syntheticMediaButton = ${mediaButton('画像を表示')}; window.syntheticMediaButton.click();`);
      await waitFor('typeof window.releaseSyntheticMedia === "function"');
      const marker = `no-permission media redraw ${kind}`;
      await submit(marker);
      await waitFor(
        `document.querySelector('#messages').textContent.includes(${JSON.stringify(marker)}) && !document.querySelector('#prompt').disabled`
      );
      assert.equal(
        await evaluate(
          `${mediaButton('画像を表示')} === window.syntheticMediaButton && window.syntheticMediaButton.disabled`
        ),
        true
      );
      await evaluate('window.releaseSyntheticMedia()');
    };
    await loadMediaDuringRedraw('invalid');
    await waitFor(
      `${mediaButton('画像を表示')}?.disabled === false && ${mediaButton('画像を表示')}?.closest('.message-resource').textContent.includes('添付ファイルを取得できませんでした')`
    );
    await loadMediaDuringRedraw('valid');
    await waitFor("document.querySelector('.message-resource img')?.naturalWidth === 1");
    await evaluate("window.syntheticMediaPreview = document.querySelector('.message-resource img')");
    await submit('no-permission displayed media redraw');
    await waitFor(
      "document.querySelector('#messages').textContent.includes('no-permission displayed media redraw') && !document.querySelector('#prompt').disabled"
    );
    assert.equal(
      await evaluate(
        "document.querySelector('.message-resource img') === window.syntheticMediaPreview && window.syntheticMediaPreview.naturalWidth === 1"
      ),
      true
    );
    if (mode === 'existing') {
      await evaluate(
        "if (document.querySelector('#notification-menu').hidden) document.querySelector('#notification-bell').click()"
      );
      await waitFor(
        "!document.querySelector('#notification-menu').hidden && !document.querySelector('#notification-menu').inert"
      );
      await evaluate(
        "if (document.querySelector('#notification-preferences').hidden) document.querySelector('#notification-settings-toggle').click()"
      );
      await waitFor("!document.querySelector('#notification-preferences').hidden");
      await waitFor("document.querySelector('#notification-error')?.disabled === false");
      const previousNotification = await evaluate(
        "document.querySelector('#notification-error').getAttribute('aria-pressed')"
      );
      const oldBrowserPreferences = await evaluate("localStorage.getItem('copilot-local-notifications-v1')");
      // A refresh may disable the button between DevTools calls. Open the
      // actual panel and verify the click event before waiting for one write.
      let clicked = 0;
      for (let i = 0; i < 200 && !clicked; i++) {
        clicked = await evaluate(
          "(() => { const button = document.querySelector('#notification-error'); if (!button || button.disabled || button.closest('[inert], [hidden]')) return 0; let received = false; const before = window.syntheticPreferenceWrites.length; button.addEventListener('click', () => { received = true; }, {once:true}); button.click(); return received && window.syntheticPreferenceWrites.length === before + 1 ? 1 : 2; })()"
        );
        if (!clicked) await sleep(50);
      }
      assert.equal(clicked, 1, 'eligible notification click did not start exactly one preference write');
      await waitFor(
        `window.syntheticPreferenceWrites.length === 1 && document.querySelector('#notification-error')?.disabled === false && document.querySelector('#notification-error').getAttribute('aria-pressed') !== ${JSON.stringify(previousNotification)}`
      );
      assert.equal(await evaluate("localStorage.getItem('copilot-local-notifications-v1')"), oldBrowserPreferences);
      const savedNotification = await evaluate(
        "document.querySelector('#notification-error').getAttribute('aria-pressed')"
      );
      await evaluate('window.beforeFormReload = true');
      await command('Page.reload');
      await submitFixtureLogin(evaluate, setup);
      await waitFor(
        `!window.beforeFormReload && document.querySelector('#notification-error')?.disabled === false && document.querySelector('#notification-error').getAttribute('aria-pressed') === ${JSON.stringify(savedNotification)}`
      );
      fixture.stdin.write('restart\n');
      let restarted;
      for (let i = 0; i < 600 && !restarted; i++) {
        const match = /ACPBROWSER_RESTART=([^\r\n]+)/.exec(output);
        if (match) restarted = JSON.parse(match[1]);
        else {
          if (fixture.exitCode !== null) throw new Error(`fixture restart failed: ${errors}`);
          await sleep(50);
        }
      }
      assert.ok(restarted && restarted.address !== setup.address, 'fixture did not restart on a different origin');
      await evaluate('window.beforeFormNavigation = true');
      await openFixture(command, evaluate, restarted);
      await waitFor(
        `!window.beforeFormNavigation && !location.hash && document.querySelector('#notification-error')?.disabled === false && document.querySelector('#notification-error').getAttribute('aria-pressed') === ${JSON.stringify(savedNotification)}`
      );
      assert.equal(await evaluate("localStorage.getItem('copilot-local-notifications-v1')"), null);
      await waitFor("document.querySelector('#run-status')?.textContent === '入力待ち'");
      await submit('hostile-status-test');
      // The peer ends the turn without a final tool result. The UI must show
      // an unknown outcome while still rejecting the peer's CSS class names.
      const hostileTool =
        "[...document.querySelectorAll('#messages .message.tool')].find(node => node.querySelector('.step-label')?.textContent === 'Synthetic status')";
      await waitFor(
        `${hostileTool}?.querySelector('.step-status')?.textContent === '結果未確認（CLI の最終通知なし）' && document.querySelector('#run-status')?.textContent === '入力待ち'`
      );
      assert.deepEqual(await evaluate(`[...${hostileTool}.querySelector('.step-status').classList]`), ['step-status']);
      assert.equal(
        await evaluate(
          "!!document.querySelector('#messages .step-status.auth, #messages .step-status.synthetic-overlay')"
        ),
        false
      );
      await submit('synthetic approval layout');
      await waitFor("!!document.querySelector('#permission-tray .permission-actions button')");
      assert.equal(await evaluate("document.querySelector('#permission-tray details').open"), false);
      await evaluate("document.querySelector('#permission-tray details > summary').click()");
      const layout = await evaluate(`(() => {
        const tray=document.querySelector('#permission-tray').getBoundingClientRect();
        const actions=document.querySelector('#permission-tray .permission-actions').getBoundingClientRect();
        return { top:actions.top, bottom:actions.bottom, trayTop:tray.top, trayBottom:tray.bottom,
          detailsOpen:document.querySelector('#permission-tray details').open };
      })()`);
      assert.equal(layout.detailsOpen, true);
      assert.ok(
        layout.top >= layout.trayTop && layout.bottom <= layout.trayBottom,
        `approval actions must remain visible while details are expanded: ${JSON.stringify(layout)}`
      );
      await evaluate(
        "[...document.querySelectorAll('#permission-tray .permission-actions button')].find(button => button.textContent.startsWith('拒否')).click()"
      );
      await waitFor(
        "document.querySelector('#messages')?.textContent.includes('Permission was denied') && document.querySelector('#run-status')?.textContent === '入力待ち'"
      );
      const before = await evaluate(`(async () => (await (await fetch('/api/state', {headers:{
        'X-Copilot-Local-Token':window.fixtureToken}})).json()).active)()`);
      await evaluate("document.querySelector('#new-chat').click()");
      await waitFor("document.querySelector('#new-dialog').open");
      await evaluate("document.querySelector('#new-form').requestSubmit()");
      await waitFor(`(async () => {
        const state = await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':window.fixtureToken}})).json();
        return state.active?.sessionId !== ${JSON.stringify(before.sessionId)} && state.phase === 'idle';
      })()`);
      const savedKey = sessionIdentity(before);
      const savedRow = `[...document.querySelectorAll('#history .session-row')].find(row => row.dataset.sessionKey === ${JSON.stringify(savedKey)})`;
      const openSavedHistory = async () => {
        await evaluate(`(() => {
          const trigger = document.querySelector('#sidebar-toggle');
          if (trigger.getAttribute('aria-expanded') !== 'true') trigger.click();
        })()`);
        await waitFor(`(() => {
          const button = ${savedRow}?.parentElement.querySelector('.rust-preview-history');
          if (!button || button.disabled || button.closest('[hidden], [inert]') || !button.getClientRects().length)
            return false;
          button.click();
          return true;
        })()`);
        await waitFor(
          `${savedRow}?.getAttribute('aria-current') === 'true' && document.querySelector('#messages').textContent.includes('synthetic approval layout')`
        );
      };
      const browseWhileRunning = async () => {
        await openSavedHistory();
        await waitFor(
          "!document.querySelector('#resume-view').hidden && document.querySelector('#resume-view').disabled"
        );
        assert.equal(await evaluate("document.querySelector('#run-status').textContent"), '履歴を閲覧中');
        assert.equal(
          await evaluate("document.querySelector('#stop').hidden && document.querySelector('#stop').disabled"),
          true
        );
      };
      await submit('elicitation-test');
      await waitFor(`${card}?.querySelector('textarea') && ${card}?.querySelector('select')`);
      await evaluate(`window.activeQuestionCard = ${card};
        ${card}.querySelector('textarea').value = '未送信の回答';
        ${card}.querySelector('textarea').dispatchEvent(new Event('input', { bubbles: true }));
        ${card}.querySelector('select').value = '1';
        ${card}.querySelector('select').dispatchEvent(new Event('change', { bubbles: true }));`);
      const answerCount = await evaluate('window.syntheticAnswers.length');
      const liveActionCount = await evaluate('window.syntheticLiveActions.length');
      await browseWhileRunning();
      assert.equal(await evaluate("document.querySelector('#elicitation-tray').hidden"), true);
      assert.equal(await evaluate(`${button(card, 'キャンセル')}.matches(':disabled')`), true);
      await evaluate(`${button(card, 'キャンセル')}.click(); document.querySelector('#stop').click()`);
      assert.equal(await evaluate('window.syntheticAnswers.length'), answerCount);
      assert.equal(await evaluate('window.syntheticLiveActions.length'), liveActionCount);
      await evaluate("document.querySelector('#return-live').click()");
      assert.equal(
        await evaluate(`${card} === window.activeQuestionCard && !document.querySelector('#elicitation-tray').hidden`),
        true
      );
      assert.equal(await evaluate(`${card}.querySelector('textarea').value`), '未送信の回答');
      assert.equal(await evaluate(`${card}.querySelector('select').value`), '1');
      assert.equal(await evaluate("document.querySelector('#stop').hidden"), false);
      await evaluate(`${button(card, 'キャンセル')}.click()`);
      await waitFor(
        "!document.querySelector('.elicitation-card') && document.querySelector('#run-status').textContent === '入力待ち'"
      );
      assert.equal(await evaluate('window.syntheticAnswers.length'), answerCount + 1);

      await submit('synthetic approval history isolation');
      await waitFor("!!document.querySelector('#permission-tray .permission-allow')");
      await browseWhileRunning();
      assert.equal(await evaluate("document.querySelector('#permission-tray').hidden"), true);
      assert.equal(await evaluate("document.querySelector('#permission-tray .permission-allow').disabled"), true);
      await evaluate(
        "document.querySelector('#permission-tray .permission-allow').click(); document.querySelector('#stop').click()"
      );
      assert.equal(await evaluate('window.syntheticLiveActions.length'), liveActionCount);
      await evaluate("document.querySelector('#return-live').click()");
      assert.equal(await evaluate("document.querySelector('#permission-tray').hidden"), false);
      assert.equal(await evaluate("document.querySelector('#permission-tray .permission-allow').disabled"), false);
      await evaluate("document.querySelector('#stop').click()");
      await waitFor(
        "document.querySelector('#permission-tray').hidden && document.querySelector('#run-status').textContent === '入力待ち'"
      );
      assert.deepEqual(await evaluate(`window.syntheticLiveActions.slice(${liveActionCount})`), ['/api/cancel']);

      await openSavedHistory();
      await waitFor(
        "!document.querySelector('#rust-resume-model').hidden && !document.querySelector('#rust-resume-model').disabled"
      );
      await evaluate("document.querySelector('#rust-resume-model').click()");
      await waitFor("document.querySelector('#rust-resume-model-dialog').open");
      await evaluate(`document.querySelector('#rust-resume-model-input').focus();
        document.querySelector('#rust-resume-model-input').value = '-invalid';
        document.querySelector('#rust-resume-model-dialog form').requestSubmit()`);
      await waitFor(
        "document.querySelector('#error-dialog').matches(':modal') && document.querySelector('#error-message').textContent.includes('モデル ID') && document.querySelector('#rust-resume-model-dialog').open"
      );
      await evaluate("document.querySelector('#dismiss-error').click()");
      await waitFor(
        "!document.querySelector('#error-dialog').open && document.activeElement.id === 'rust-resume-model-input'"
      );
      const opensBeforeStale = await evaluate('window.syntheticOpens');
      const labelsStatus = await evaluate(`(async () => {
        const token = window.fixtureToken;
        const state = await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':token}})).json();
        const row = state.sessions.find(row => row.id === ${before.rowId} && row.agentProfileId === ${JSON.stringify(before.agentProfileId)} && row.agentSessionId === ${JSON.stringify(before.sessionId)});
        const body = {rowId:row.id, agentProfileId:row.agentProfileId, agentSessionId:row.agentSessionId,
          revision:row.metadata?._acpLocalLabelsRevision ?? 0, alias:'更新された合成会話', archived:false};
        return (await fetch('/api/sessions/labels', {method:'POST', headers:{'Content-Type':'application/json',
          'X-Copilot-Local-Token':token}, body:JSON.stringify(body)})).status;
      })()`);
      assert.equal(labelsStatus, 200);
      await waitFor("document.querySelector('#error-message').textContent.includes('一覧が変わったため')");
      await evaluate(`document.querySelector('#rust-resume-model-input').value = 'demo-gpt';
        document.querySelector('#rust-resume-model-dialog form').requestSubmit()`);
      await waitFor(
        "!document.querySelector('#rust-resume-model-dialog').open && document.querySelector('#error-message').textContent.includes('会話または状態が変わりました')"
      );
      assert.equal(await evaluate('window.syntheticOpens'), opensBeforeStale);
      await evaluate("document.querySelector('#dismiss-error').click()");
      await openSavedHistory();
      await waitFor(
        "!document.querySelector('#rust-resume-model').hidden && !document.querySelector('#rust-resume-model').disabled"
      );
      await evaluate("document.querySelector('#rust-resume-model').click()");
      await waitFor("document.querySelector('#rust-resume-model-dialog').open");
      await evaluate(`document.querySelector('#rust-resume-model-input').value = 'demo-gpt';
        document.querySelector('#rust-resume-model-dialog form').requestSubmit()`);
      await waitFor(`(async () => {
        const state = await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':window.fixtureToken}})).json();
        return state.active?.sessionId === ${JSON.stringify(before.sessionId)} && state.active?.epoch !== ${JSON.stringify(before.epoch)} &&
          state.active?.requestedModel === 'demo-gpt' && state.phase === 'idle';
      })()`);
      assert.doesNotMatch(
        await evaluate("document.querySelector('#error-message').textContent"),
        /一覧が変わったため、保存履歴を閉じました/
      );

      // Remove only the synthetic peer's persisted session; the application's
      // SQLite history remains. Start elsewhere to verify workspace selection.
      await waitFor("!document.querySelector('#new-chat').disabled && !document.querySelector('#error-dialog').open");
      await evaluate("document.querySelector('#new-chat').click()");
      await waitFor("document.querySelector('#new-dialog').open");
      const otherWorkspace = await evaluate(`(() => {
        const choice = [...document.querySelector('#new-cwd').options].find(option => option.value.endsWith('/other-project'));
        document.querySelector('#new-cwd').value = choice.value;
        document.querySelector('#new-form').requestSubmit();
        return choice.value;
      })()`);
      const stateRequest =
        "await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':window.fixtureToken}})).json()";
      await waitFor(`(async () => { const state = ${stateRequest};
        return state.active?.cwd === ${JSON.stringify(otherWorkspace)} && state.phase === 'idle' && !document.querySelector('#new-dialog').open;
      })()`);
      const sessionFile = path.join(temp, `sessions-${mode}.json`);
      const sessions = JSON.parse(await fs.readFile(sessionFile, 'utf8'));
      assert.ok(sessions[before.sessionId]);
      delete sessions[before.sessionId];
      await fs.writeFile(sessionFile, JSON.stringify(sessions));
      await evaluate("document.querySelector('#sidebar-toggle').click()");
      const savedHistory =
        "[...document.querySelectorAll('.rust-preview-history')].find(button => button.getAttribute('aria-label').includes('更新された合成会話'))";
      await waitFor(`!!${savedHistory}`);
      await evaluate(`${savedHistory}.click()`);
      await waitFor(
        "!document.querySelector('#resume-view').disabled && !document.querySelector('#resume-view').hidden"
      );
      const opensBeforeFailure = await evaluate('window.syntheticOpens');
      await evaluate("document.querySelector('#resume-view').click()");
      await waitFor(
        "!document.querySelector('#reopen-workspace').hidden && document.querySelector('#messages').textContent.includes('Permission was denied')"
      );
      assert.equal(await evaluate('window.syntheticOpens'), opensBeforeFailure + 1);
      await evaluate("document.querySelector('#reopen-workspace').click()");
      await waitFor("document.querySelector('#new-dialog').open");
      assert.equal(await evaluate("document.querySelector('#new-cwd').value"), before.cwd);
      assert.equal(await evaluate("document.querySelector('#rust-request-yolo').checked"), false);
      assert.equal(await evaluate('window.syntheticOpens'), opensBeforeFailure + 1);
      await evaluate("document.querySelector('#new-form').requestSubmit()");
      await waitFor(`(async () => { const state = ${stateRequest};
        return state.active?.cwd === ${JSON.stringify(before.cwd)} && state.active?.sessionId !== ${JSON.stringify(before.sessionId)} && state.phase === 'idle' &&
          state.sessions.some(row => row.id === ${before.rowId});
      })()`);
      await waitFor("!document.querySelector('#new-dialog').open && !document.querySelector('#error-dialog').open");
      assert.equal(await evaluate('window.syntheticOpens'), opensBeforeFailure + 2);
    }
    fixture.stdin.end('\n');
    const code = await new Promise((resolve) => fixture.once('exit', resolve));
    assert.equal(code, 0, `fixture failed: ${errors}`);
    fixture = null;
  }
  console.log(
    'PASS: both Chrome interfaces handled synthetic forms including date, date-time, email and URI, plans and reference-only history; preferences survived a server restart and different origin; explicit-model resume, missing-session recovery and approval layout were verified'
  );
} finally {
  if (fixture && fixture.exitCode === null) fixture.kill('SIGTERM');
  socket?.close();
  chrome.kill('SIGTERM');
  await new Promise((resolve) => chrome.once('exit', resolve));
  await fs.rm(temp, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
}
