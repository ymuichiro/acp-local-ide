// Probe-only installed Chrome driver. Bootstrap data is received on stdin and
// never printed or placed in Chrome's process arguments.
import assert from 'node:assert/strict';
import { fixtureTrust, openFixture, submitFixtureLogin } from './browser-https.mjs';
import { spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';

const textPrompt = 'Reply with only SYNTHETIC_CHROME_OK. Do not read files, use tools, or run commands.';
const toolPrompt = 'Run the fixed synthetic tool test.';
const chromePath = '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
let input = '';
for await (const chunk of process.stdin) {
  input += chunk;
  if (input.length > 4096) throw new Error('probe input too large');
}
const setup = JSON.parse(input);
assert.match(setup.address, /^127\.0\.0\.1:[0-9]{1,5}$/);
assert.match(setup.password, /^fixture-/);
assert.ok(['SYNTHETIC_CHROME_OK', 'SYNTHETIC_DONE'].includes(setup.expectedMarker));
assert.ok(['development', 'existing'].includes(setup.ui));
assert.equal(typeof setup.uiStart, 'boolean');
assert.ok([null, 'allow', 'reject'].includes(setup.toolDecision));
assert.ok(!setup.toolDecision || setup.ui === 'existing');
assert.ok(!setup.uiStart || setup.ui === 'existing');
if (setup.ui === 'existing' && setup.uiStart) {
  assert.equal(typeof setup.workspace, 'string');
  assert.ok(path.isAbsolute(setup.workspace) && !setup.workspace.includes('\0'));
  assert.equal(typeof setup.workspaceTwo, 'string');
  assert.ok(
    path.isAbsolute(setup.workspaceTwo) && setup.workspaceTwo !== setup.workspace && !setup.workspaceTwo.includes('\0')
  );
}
const marker = setup.expectedMarker;
const prompt = setup.toolDecision ? toolPrompt : textPrompt;
const profile = await fs.mkdtemp(path.join(os.tmpdir(), 'acp-real-browser-'));
let chrome, socket, evaluate;
const result = {
  event: 'chrome_turn',
  authenticated: false,
  user_visible: false,
  assistant_visible: false,
  marker_after_trim: false,
  end_turn: false,
  permission_seen: false,
  workspace_added: false,
  file_edited: false,
  diff_visible: false,
  second_workspace: false,
  session_resumed: false,
  history_reloaded: false,
  success: false,
  stage: 'start',
  diagnostic_user: false,
  diagnostic_assistant: false,
  diagnostic_marker: false,
  diagnostic_marker_exact: false,
  diagnostic_idle: false,
  diagnostic_permission_closed: false
};
try {
  result.stage = 'start_chrome';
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
  const untilPort = Date.now() + 15000;
  let port;
  while (Date.now() < untilPort) {
    if (chrome.exitCode !== null || chrome.signalCode !== null) throw new Error('chrome exited');
    try {
      port = Number((await fs.readFile(path.join(profile, 'DevToolsActivePort'), 'utf8')).split('\n')[0]);
      break;
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
      await sleep(50);
    }
  }
  if (!Number.isInteger(port) || port <= 0 || port > 65535) throw new Error('chrome not ready');
  result.stage = 'discover_page';
  const pages = await (await fetch(`http://127.0.0.1:${port}/json`)).json();
  const page = pages.find((item) => item.type === 'page');
  if (!page?.webSocketDebuggerUrl) throw new Error('page unavailable');
  result.stage = 'connect_debugger';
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
      message.error ? callback.reject(new Error('CDP failed')) : callback.resolve(message.result);
    }
  });
  const command = (method, params = {}) =>
    new Promise((resolve, reject) => {
      const next = ++id;
      const timer = setTimeout(() => {
        pending.delete(next);
        reject(new Error('CDP timed out'));
      }, 12000);
      pending.set(next, {
        resolve: (value) => {
          clearTimeout(timer);
          resolve(value);
        },
        reject: (error) => {
          clearTimeout(timer);
          reject(error);
        }
      });
      socket.send(JSON.stringify({ id: next, method, params }));
    });
  evaluate = async (expression) => {
    const response = await command('Runtime.evaluate', {
      expression,
      awaitPromise: true,
      returnByValue: true,
      userGesture: true
    });
    if (response.exceptionDetails) throw new Error('page evaluation failed');
    return response.result.value;
  };
  const waitFor = async (expression, timeout) => {
    const deadline = Date.now() + timeout;
    while (Date.now() < deadline) {
      if (await evaluate(expression)) return;
      await sleep(100);
    }
    throw new Error('page did not reach the expected state');
  };
  await command('Page.enable');
  result.stage = 'navigate';
  await openFixture(command, evaluate, setup);
  result.stage = 'authenticate';
  if (setup.ui === 'existing') {
    await waitFor("!location.hash && !!window.fixtureToken && !document.querySelector('#new-chat')?.disabled", 20000);
    if (setup.uiStart) {
      result.stage = 'open_session';
      await evaluate(`window.confirm = () => true; document.querySelector('#new-chat').click();
        document.querySelector('#workspace-path').value = ${JSON.stringify(setup.workspace)};
        document.querySelector('#workspace-path').dispatchEvent(new Event('input', {bubbles:true}));
        document.querySelector('#workspace-form').requestSubmit()`);
      await waitFor("!document.querySelector('#workspace-dialog')?.open", 20000);
      result.workspace_added = true;
      await evaluate("document.querySelector('#new-chat').click()");
      await waitFor(
        "document.querySelector('#new-dialog')?.open && !!document.querySelector('#new-cwd')?.value",
        20000
      );
      await evaluate(
        "document.querySelector('#rust-new-model').value = 'gpt-6-luna'; document.querySelector('#new-form').requestSubmit()"
      );
    }
    await waitFor(
      "!document.querySelector('#new-dialog')?.open && document.querySelector('#run-indicator')?.classList.contains('online') && document.querySelector('#run-status')?.textContent === '入力待ち'",
      30000
    );
  } else {
    await waitFor(
      "!location.hash && document.querySelector('#connection')?.textContent === '接続中' && !document.querySelector('#send')?.disabled",
      20000
    );
  }
  result.authenticated = true;
  result.stage = 'submit';
  await evaluate(`document.querySelector('#prompt').value = ${JSON.stringify(prompt)};
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles:true}));
    document.querySelector('#send').click()`);
  if (setup.toolDecision) {
    result.stage = 'approval';
    await waitFor(
      "!document.querySelector('#permission-tray')?.hidden && !!document.querySelector('#permission-tray .permission-allow')",
      60000
    );
    result.permission_seen = true;
    if (setup.toolDecision === 'allow') {
      await evaluate("document.querySelector('#permission-tray .permission-allow').click()");
    } else {
      await evaluate(`(() => {
        const reject = [...document.querySelectorAll('#permission-tray button')].find(button => button.textContent.startsWith('拒否'));
        if (!reject) throw new Error('rejection option missing');
        reject.click();
      })()`);
    }
  }
  result.stage = 'wait_turn';
  let visible;
  if (setup.ui === 'existing') {
    const hasExpectedAnswer = setup.toolDecision !== 'reject';
    await waitFor(
      `document.querySelector('#messages .message.user')?.textContent.includes(${JSON.stringify(prompt)}) &&
      document.querySelector('#run-status')?.textContent === '入力待ち' && document.querySelector('#permission-tray')?.hidden &&
      (${!hasExpectedAnswer} || [...document.querySelectorAll('#messages .message.assistant .message-body')].some(node => node.textContent.trim() === ${JSON.stringify(marker)}))`,
      75000
    );
    visible = await evaluate(`(() => {
      const users = [...document.querySelectorAll('#messages .message.user .message-body')];
      const assistants = [...document.querySelectorAll('#messages .message.assistant .message-body')];
      return {userVisible:users.some(node => node.textContent.includes(${JSON.stringify(prompt)})),
        assistantVisible:assistants.length > 0, markerAfterTrim:assistants.some(node => node.textContent.trim() === ${JSON.stringify(marker)}),
        endTurn:document.querySelector('#run-status')?.textContent === '入力待ち', permissionSeen:${Boolean(setup.toolDecision)}};
    })()`);
    // Preserve observations made before later file/session operations can fail.
    Object.assign(result, {
      user_visible: visible.userVisible,
      assistant_visible: visible.assistantVisible,
      marker_after_trim: visible.markerAfterTrim,
      end_turn: visible.endTurn,
      permission_seen: visible.permissionSeen
    });
    if (setup.uiStart) {
      const first = await evaluate(`(async () => {
        const token = window.fixtureToken;
        return (await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':token}})).json()).active;
      })()`);
      assert.equal(first.cwd, setup.workspace);
      assert.ok(first.sessionId && first.epoch && first.agentProfileId && Number.isSafeInteger(first.rowId));

      result.stage = 'files';
      await evaluate("document.querySelector('#rust-files-toggle').click()");
      await waitFor(
        "[...document.querySelectorAll('#rust-files-list button')].some(button => button.textContent === 'synthetic-edit.txt')",
        20000
      );
      await evaluate(
        "[...document.querySelectorAll('#rust-files-list button')].find(button => button.textContent === 'synthetic-edit.txt').click()"
      );
      await waitFor(
        "!document.querySelector('#rust-file-editor')?.hidden && document.querySelector('#rust-file-text')?.value === 'before\\n'",
        20000
      );
      await evaluate(`document.querySelector('#rust-file-text').value = 'after\\n';
        document.querySelector('#rust-file-text').dispatchEvent(new Event('input', {bubbles:true}))`);
      await waitFor(
        "document.querySelector('#rust-file-status')?.textContent.includes('下書きを保存しました') && !document.querySelector('#rust-file-save')?.disabled",
        20000
      );
      await evaluate("document.querySelector('#rust-file-save').click()");
      await waitFor(
        "document.querySelector('#rust-file-status')?.textContent.includes('ファイルを保存しました')",
        20000
      );
      result.file_edited = true;

      result.stage = 'diff';
      await evaluate("document.querySelector('#diff-toggle').click()");
      await waitFor("document.querySelector('#diff-output')?.textContent.includes('+after')", 20000);
      result.diff_visible = true;

      result.stage = 'second_workspace';
      await evaluate(`document.querySelector('#add-workspace').click();
        document.querySelector('#workspace-path').value = ${JSON.stringify(setup.workspaceTwo)};
        document.querySelector('#workspace-path').dispatchEvent(new Event('input', {bubbles:true}));
        document.querySelector('#workspace-form').requestSubmit()`);
      await waitFor("!document.querySelector('#workspace-dialog')?.open", 20000);
      await evaluate("document.querySelector('#new-chat').click()");
      await waitFor(
        `document.querySelector('#new-dialog')?.open && [...document.querySelector('#new-cwd').options].some(option => option.value === ${JSON.stringify(setup.workspaceTwo)})`,
        20000
      );
      await evaluate(`document.querySelector('#new-cwd').value = ${JSON.stringify(setup.workspaceTwo)};
        document.querySelector('#rust-new-model').value = 'gpt-6-luna'; document.querySelector('#new-form').requestSubmit()`);
      await waitFor(
        `(async () => {
        const token = window.fixtureToken;
        const state = await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':token}})).json();
        return state.phase === 'idle' && state.active?.cwd === ${JSON.stringify(setup.workspaceTwo)} &&
          state.active?.sessionId !== ${JSON.stringify(first.sessionId)};
      })()`,
        30000
      );
      result.second_workspace = true;

      result.stage = 'resume_row';
      const firstKey = JSON.stringify(['profile', first.agentProfileId, first.sessionId, first.rowId]);
      await waitFor(
        `!![...document.querySelectorAll('.session-entry')].find(entry => entry.querySelector('.session-row')?.dataset.sessionKey === ${JSON.stringify(firstKey)})?.querySelector('.rust-preview-history')`,
        20000
      );
      await evaluate(
        `[...document.querySelectorAll('.session-entry')].find(entry => entry.querySelector('.session-row')?.dataset.sessionKey === ${JSON.stringify(firstKey)}).querySelector('.rust-preview-history').click()`
      );
      result.stage = 'resume_view';
      await waitFor(
        "!document.querySelector('#rust-resume-model')?.hidden && !document.querySelector('#rust-resume-model')?.disabled",
        20000
      );
      await evaluate("document.querySelector('#rust-resume-model').click()");
      result.stage = 'resume_dialog';
      await waitFor("document.querySelector('#rust-resume-model-dialog')?.open", 10000);
      await evaluate(
        "document.querySelector('#rust-resume-model-input').value = 'gpt-6-luna'; document.querySelector('#rust-resume-model-dialog form').requestSubmit()"
      );
      result.stage = 'resume_active';
      await waitFor(
        `(async () => {
        const token = window.fixtureToken;
        const state = await (await fetch('/api/state', {headers:{'X-Copilot-Local-Token':token}})).json();
        return state.phase === 'idle' && state.active?.sessionId === ${JSON.stringify(first.sessionId)} &&
          state.active?.rowId === ${first.rowId} && state.active?.cwd === ${JSON.stringify(setup.workspace)} &&
          state.active?.epoch !== ${JSON.stringify(first.epoch)};
      })()`,
        30000
      );
      result.session_resumed = true;
    }
    result.stage = 'reload';
    await command('Page.reload');
    await submitFixtureLogin(evaluate, setup);
    await waitFor(
      `document.querySelector('#run-status')?.textContent === '入力待ち' &&
      document.querySelector('#messages .message.user')?.textContent.includes(${JSON.stringify(prompt)}) &&
      (${!hasExpectedAnswer} || [...document.querySelectorAll('#messages .message.assistant .message-body')].some(node => node.textContent.trim() === ${JSON.stringify(marker)}))`,
      30000
    );
    result.history_reloaded = true;
  } else {
    await waitFor(
      "[...document.querySelectorAll('#messages article')].some(a => a.querySelector('h3')?.textContent === 'あなた') && !document.querySelector('#turn-outcome').hidden",
      75000
    );
    visible = await evaluate(`(() => {
      const articles = [...document.querySelectorAll('#messages article')];
      const assistants = articles.filter(a => a.querySelector('h3')?.textContent === 'エージェント');
      const text = assistants.map(a => a.textContent.slice('エージェント'.length)).join('').trim();
      return {userVisible:articles.some(a => a.querySelector('h3')?.textContent === 'あなた'),
        assistantVisible:assistants.length > 0, markerAfterTrim:text === ${JSON.stringify(marker)},
        endTurn:document.querySelector('#turn-outcome').textContent.includes('応答は終了しました'),
        permissionSeen:document.querySelector('#permissions')?.children.length > 0};
    })()`);
  }
  Object.assign(result, {
    user_visible: visible.userVisible,
    assistant_visible: visible.assistantVisible,
    marker_after_trim: visible.markerAfterTrim,
    end_turn: visible.endTurn,
    permission_seen: visible.permissionSeen
  });
  result.success =
    result.authenticated &&
    result.user_visible &&
    result.end_turn &&
    (setup.ui !== 'existing' || result.history_reloaded) &&
    (!setup.uiStart ||
      (result.workspace_added &&
        result.file_edited &&
        result.diff_visible &&
        result.second_workspace &&
        result.session_resumed)) &&
    (setup.toolDecision === 'reject' || (result.assistant_visible && result.marker_after_trim)) &&
    result.permission_seen === Boolean(setup.toolDecision);
  result.stage = 'completed';
} catch {
  // Keep only boolean observations; never log browser text, paths or secrets.
  if (setup.ui === 'existing' && evaluate) {
    try {
      Object.assign(
        result,
        await evaluate(`(() => {
        const users = [...document.querySelectorAll('#messages .message.user')];
        const assistants = [...document.querySelectorAll('#messages .message.assistant .message-body')];
        return {diagnostic_user:users.some(node => node.textContent.includes(${JSON.stringify(prompt)})),
          diagnostic_assistant:assistants.length > 0,
          diagnostic_marker:assistants.some(node => node.textContent.includes(${JSON.stringify(marker)})),
          diagnostic_marker_exact:assistants.some(node => node.textContent.trim() === ${JSON.stringify(marker)}),
          diagnostic_idle:document.querySelector('#run-status')?.textContent === '入力待ち',
          diagnostic_permission_closed:document.querySelector('#permission-tray')?.hidden === true};
      })()`)
      );
    } catch {
      /* The page may already have closed. */
    }
  }
} finally {
  socket?.close();
  if (chrome && chrome.exitCode === null && chrome.signalCode === null) {
    chrome.kill('SIGTERM');
    await Promise.race([new Promise((resolve) => chrome.once('exit', resolve)), sleep(3000)]);
    if (chrome.exitCode === null && chrome.signalCode === null) chrome.kill('SIGKILL');
  }
  await fs.rm(profile, { recursive: true, force: true });
}
console.log(JSON.stringify(result));
if (!result.success) process.exitCode = 1;
