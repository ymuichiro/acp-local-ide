// Optional isolated Chrome smoke test with synthetic data and no real account.
import assert from 'node:assert/strict';
import { X509Certificate, randomBytes } from 'node:crypto';
import { fixtureTrust, submitFixtureLogin } from './browser-https.mjs';
import { execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import https from 'node:https';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout as sleep } from 'node:timers/promises';

const root = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const chromePath = process.env.ACP_TEST_CHROME || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
const profile = await fs.mkdtemp(path.join(os.tmpdir(), 'acp-auth-chrome-'));
const password = randomBytes(32).toString('hex');
const token = randomBytes(32).toString('hex');
const snapshot = {
  phase: 'offline',
  active: null,
  workspaces: [],
  sessions: [],
  permissions: [],
  bootId: 'synthetic',
  seq: 0,
  capabilities: {}
};
const historyCursor = (position) => ({ source: 'event', position });
const historyRow = (position, text) => ({
  cursor: historyCursor(position),
  payload: { type: 'user', seq: position, data: { text } },
  invalidLegacyLine: false,
  omittedBytes: null
});
const imageId = `${'a'.repeat(64)}.png`;
const imageBytes = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/aN0AAAAASUVORK5CYII=',
  'base64'
);
const assets = new Map([
  ['/', ['dev-web/index.html', 'text/html']],
  ['/dev-app.mjs', ['dev-web/app.mjs', 'text/javascript']],
  ['/dev-style.css', ['dev-web/style.css', 'text/css']],
  ['/model.mjs', ['public/model.mjs', 'text/javascript']],
  ['/history.mjs', ['public/history.mjs', 'text/javascript']],
  ['/login.mjs', ['public/login.mjs', 'text/javascript']],
  ['/markdown.mjs', ['public/markdown.mjs', 'text/javascript']],
  ['/message-content.mjs', ['public/message-content.mjs', 'text/javascript']],
  ['/media-recovery.mjs', ['public/media-recovery.mjs', 'text/javascript']],
  ['/event-frames.mjs', ['public/event-frames.mjs', 'text/javascript']],
  ['/mentions.mjs', ['public/mentions.mjs', 'text/javascript']],
  ['/reconnect.mjs', ['public/reconnect.mjs', 'text/javascript']],
  ['/submission.mjs', ['dev-web/submission.mjs', 'text/javascript']],
  ['/session-selection.mjs', ['public/session-selection.mjs', 'text/javascript']],
  ['/file-navigation.mjs', ['public/file-navigation.mjs', 'text/javascript']],
  ['/notifications.mjs', ['public/notifications.mjs', 'text/javascript']],
  ['/commands.mjs', ['public/commands.mjs', 'text/javascript']],
  ['/form-composition.mjs', ['public/form-composition.mjs', 'text/javascript']],
  ['/elicitation.mjs', ['public/elicitation.mjs', 'text/javascript']],
  ['/replay-comparison.mjs', ['public/replay-comparison.mjs', 'text/javascript']],
  ['/replay-viewer.mjs', ['public/replay-viewer.mjs', 'text/javascript']],
  ['/replay-library.mjs', ['public/replay-library.mjs', 'text/javascript']],
  ['/draft-keys.mjs', ['dev-web/draft-keys.mjs', 'text/javascript']]
]);
let loginCount = 0,
  stateCount = 0;
let historyRequests = 0,
  badOlderPage = false;
let savedHistoryRequests = [],
  holdSavedHistory = false,
  heldSavedHistory = null,
  badSavedOlderPage = false;
const savedReplayRequests = [];
let holdSavedOlder = false,
  heldSavedOlder = null;
let holdSavedMedia = false,
  heldSavedMedia = null;
let badSearchPage = true;
let mediaRequests = 0,
  exportRequests = 0,
  heldMedia = null,
  holdMedia = false;
let draftWrites = 0,
  fileReads = 0,
  holdDraftWrite = false,
  heldDraftWrite = null;
let holdFileList = false,
  heldFileList = null,
  holdFileRead = false,
  heldFileRead = null;
let omitListsOnStream = false;
let openRequests = [];
let openReply = { status: 503, body: { error: 'unexpected synthetic open' } };
let agentDeleteRequests = 0;
const initialNotificationPreferences = {
  revision: 0,
  configured: false,
  values: { complete: true, approval: true, error: true, sound: false }
};
let notificationPages = {
  first: { notifications: [], nextBefore: null, desktopEnabled: false, preferences: initialNotificationPreferences },
  older: null
};
let notificationReads = [],
  notificationDeletes = [];
const permissionRequests = [];
const heldGoalCreates = [];
const sockets = new Set();
const streams = new Set();
const keyPath = path.join(profile, 'test.key');
const certificatePath = path.join(profile, 'test.crt');
execFileSync(
  '/usr/bin/openssl',
  [
    'req',
    '-x509',
    '-newkey',
    'rsa:2048',
    '-nodes',
    '-days',
    '1',
    '-subj',
    '/CN=127.0.0.1',
    '-keyout',
    keyPath,
    '-out',
    certificatePath
  ],
  { stdio: 'ignore' }
);
const key = await fs.readFile(keyPath);
const cert = await fs.readFile(certificatePath);
const server = https.createServer({ key, cert }, async (req, res) => {
  try {
    const url = new URL(req.url, 'https://127.0.0.1');
    const asset = assets.get(url.pathname);
    if (req.method === 'GET' && asset) {
      const content = await fs.readFile(path.join(root, asset[0]));
      res.writeHead(200, { 'Content-Type': `${asset[1]}; charset=utf-8`, 'Cache-Control': 'no-store' });
      return res.end(content);
    }
    const reply = (status, body) => {
      res.writeHead(status, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify(body));
    };
    if (url.pathname === '/api/auth/login' && req.method === 'POST') {
      let body = '';
      for await (const chunk of req) body += chunk;
      const value = JSON.parse(body);
      if (value.id !== 'fixture' || value.password !== password) return reply(401, { error: 'invalid login' });
      loginCount++;
      return reply(200, { token });
    }
    if (req.headers['x-copilot-local-token'] !== token) return reply(401, { error: 'unauthorized' });
    if (url.pathname === '/api/state') {
      stateCount++;
      return reply(200, snapshot);
    }
    if (url.pathname === '/api/open' && req.method === 'POST') {
      let body = '';
      for await (const chunk of req) body += chunk;
      openRequests.push(JSON.parse(body));
      return reply(openReply.status, openReply.body);
    }
    if (url.pathname === '/api/agent/sessions/delete' && req.method === 'POST') {
      agentDeleteRequests++;
      return reply(200, {});
    }
    if (url.pathname === '/api/permission' && req.method === 'POST') {
      let body = '';
      for await (const chunk of req) body += chunk;
      permissionRequests.push(JSON.parse(body));
      return reply(200, {});
    }
    if (url.pathname === '/api/history/search' && req.method === 'POST') {
      let body = '';
      for await (const chunk of req) body += chunk;
      const { before, query } = JSON.parse(body);
      if (query === 'saved-search') {
        return reply(200, {
          hits: [
            {
              session: {
                id: 99,
                agentProfileId: 'saved-profile',
                agentSessionId: 'saved-session',
                workspace: null,
                metadata: { alias: '保存会話 B' }
              },
              matched: 'body',
              snippet: '合成検索'
            }
          ],
          nextBefore: null,
          partial: false,
          truncatedSession: false
        });
      }
      const hit = (id, name) => ({
        session: {
          id,
          agentProfileId: 'synthetic',
          agentSessionId: name,
          workspace: '/synthetic',
          metadata: { alias: name }
        },
        matched: 'body',
        snippet: '合成本文'
      });
      if (before === null)
        return reply(200, { hits: [hit(8, '最初の検索結果')], nextBefore: 8, partial: false, truncatedSession: false });
      if (before === 8)
        return reply(200, {
          hits: badSearchPage
            ? [hit(7, '追加してはいけない'), { ...hit(6, '不正な結果'), snippet: {} }]
            : [hit(7, '次の検索結果')],
          nextBefore: null,
          partial: false,
          truncatedSession: false
        });
      return reply(400, { error: 'invalid search cursor' });
    }
    if (url.pathname === '/api/history/saved-replays' && req.method === 'POST') {
      let body = '';
      for await (const chunk of req) body += chunk;
      savedReplayRequests.push(JSON.parse(body));
      return reply(200, { snapshots: [] });
    }
    if (url.pathname === '/api/history') {
      historyRequests++;
      if (url.searchParams.get('rowId') === '99') {
        const query = url.searchParams;
        savedHistoryRequests.push(Object.fromEntries(query));
        if (query.get('agentProfileId') !== 'saved-profile' || query.get('agentSessionId') !== 'saved-session')
          return reply(400, { error: 'invalid saved target' });
        if (query.has('beforePosition')) {
          if (query.get('beforePosition') !== '4' || query.get('throughPosition') !== '5')
            return reply(400, { error: 'invalid saved cursor' });
          const send = () =>
            reply(
              200,
              badSavedOlderPage
                ? { records: [historyRow(4, '不正な重複')], nextBefore: null }
                : { records: [historyRow(3, '保存会話の古い履歴')], nextBefore: null }
            );
          if (holdSavedOlder) {
            heldSavedOlder = send;
            return;
          }
          return send();
        }
        if (query.has('throughPosition')) return reply(400, { error: 'unexpected saved watermark' });
        const row = historyRow(5, '保存会話の画像付き履歴');
        row.payload.data.images = [{ assetId: imageId, mimeType: 'image/png' }];
        const send = () =>
          reply(200, { records: [historyRow(4, '保存会話の履歴'), row], nextBefore: historyCursor(4) });
        if (holdSavedHistory) {
          heldSavedHistory = send;
          return;
        }
        return send();
      }
      if (
        url.searchParams.get('rowId') !== String(snapshot.active?.rowId) ||
        url.searchParams.get('throughPosition') !== '3' ||
        url.searchParams.get('agentProfileId') !== snapshot.active?.agentProfileId ||
        url.searchParams.get('agentSessionId') !== snapshot.active?.sessionId
      ) {
        return reply(400, { error: 'invalid history target' });
      }
      if (url.searchParams.has('beforePosition')) {
        return reply(
          200,
          badOlderPage
            ? { records: [historyRow(3, '重複してはいけない')], nextBefore: null }
            : { records: [historyRow(1, '古い合成履歴')], nextBefore: null }
        );
      }
      const assistant = {
        cursor: historyCursor(2),
        payload: {
          type: 'update',
          bootId: 'synthetic',
          seq: 2,
          turn: 1,
          data: {
            sessionUpdate: 'agent_message_chunk',
            content: {
              type: 'text',
              text: '新しい合成履歴 **強調** [安全](https://example.invalid) <img src=x onerror=alert(1)>\n\n```js\nconst x = 1;\n```'
            }
          }
        },
        invalidLegacyLine: false,
        omittedBytes: null
      };
      const user = historyRow(3, '末尾の合成履歴');
      user.payload.data.images = [{ assetId: imageId, mimeType: 'image/png' }];
      return reply(200, { records: [assistant, user], nextBefore: historyCursor(2) });
    }
    if (url.pathname === '/api/media') {
      if (url.searchParams.get('rowId') === '99') {
        if (
          url.searchParams.get('agentProfileId') !== 'saved-profile' ||
          url.searchParams.get('agentSessionId') !== 'saved-session' ||
          url.searchParams.get('id') !== imageId
        )
          return reply(400, { error: 'invalid saved media target' });
        const send = () => {
          res.writeHead(200, { 'Content-Type': 'image/png' });
          res.end(imageBytes);
        };
        if (holdSavedMedia) {
          heldSavedMedia = send;
          return;
        }
        return send();
      }
      mediaRequests++;
      if (
        url.searchParams.get('rowId') !== '1' ||
        url.searchParams.get('id') !== imageId ||
        url.searchParams.get('agentProfileId') !== snapshot.active?.agentProfileId ||
        url.searchParams.get('agentSessionId') !== snapshot.active?.sessionId
      )
        return reply(400, { error: 'invalid media target' });
      const send = () => {
        res.writeHead(200, { 'Content-Type': 'image/png' });
        res.end(imageBytes);
      };
      if (holdMedia) {
        heldMedia = send;
        return;
      }
      return send();
    }
    if (url.pathname === '/api/history/export' && req.method === 'POST') {
      let body = '';
      for await (const chunk of req) body += chunk;
      const identity = JSON.parse(body);
      exportRequests++;
      if (
        identity.rowId !== 1 ||
        identity.agentProfileId !== snapshot.active?.agentProfileId ||
        identity.agentSessionId !== snapshot.active?.sessionId
      )
        return reply(400, { error: 'invalid export target' });
      const data = '{"synthetic":true}\n';
      res.writeHead(200, { 'Content-Type': 'application/x-ndjson', 'Content-Length': Buffer.byteLength(data) });
      return res.end(data);
    }
    if (url.pathname === '/api/files/list') {
      const send = () =>
        reply(200, {
          entries: [
            { name: 'example.txt', kind: 'file' },
            { name: 'other.txt', kind: 'file' }
          ],
          nextAfter: null
        });
      if (holdFileList) {
        heldFileList = send;
        return;
      }
      return send();
    }
    if (url.pathname === '/api/files/read') {
      fileReads++;
      const send = () => reply(200, { text: '元のファイル', version: 'synthetic-version' });
      if (holdFileRead) {
        heldFileRead = send;
        return;
      }
      return send();
    }
    if (url.pathname === '/api/drafts/read') return reply(200, { draft: null });
    if (url.pathname === '/api/drafts/write') {
      draftWrites++;
      if (holdDraftWrite) {
        heldDraftWrite = () => reply(200, { revision: 1 });
        return;
      }
      return reply(409, { error: 'synthetic draft write failure' });
    }
    if (url.pathname === '/api/goals/list') return reply(200, { goals: [] });
    if (url.pathname === '/api/goals/create') {
      heldGoalCreates.push(() => reply(200, { id: 'synthetic' }));
      return;
    }
    if (url.pathname === '/api/events') {
      res.writeHead(200, { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-store' });
      streams.add(res);
      res.on('close', () => streams.delete(res));
      const { sessions, workspaces, ...runtimeSnapshot } = snapshot;
      return res.write(`event: snapshot\ndata: ${JSON.stringify(omitListsOnStream ? runtimeSnapshot : snapshot)}\n\n`);
    }
    if (url.pathname === '/api/notifications/list') {
      let body = '';
      for await (const chunk of req) body += chunk;
      const { before } = JSON.parse(body);
      return reply(200, before === null ? notificationPages.first : notificationPages.older);
    }
    if (url.pathname === '/api/notifications/read' || url.pathname === '/api/notifications/delete') {
      let body = '';
      for await (const chunk of req) body += chunk;
      (url.pathname.endsWith('/read') ? notificationReads : notificationDeletes).push(JSON.parse(body));
      return reply(200, { ok: true });
    }
    if (url.pathname === '/api/auth/renew') return reply(200, { token });
    return reply(404, { error: 'not found' });
  } catch {
    res.writeHead(500);
    res.end();
  }
});
server.on('connection', (socket) => {
  sockets.add(socket);
  socket.on('close', () => sockets.delete(socket));
});
let chrome, ws;
try {
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const origin = `https://127.0.0.1:${server.address().port}`;
  chrome = spawn(
    chromePath,
    [
      '--headless=new',
      fixtureTrust(new X509Certificate(cert).raw.toString('base64')),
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
  while (!debugPort && Date.now() < deadline) {
    if (chrome.exitCode !== null || chrome.signalCode !== null)
      throw new Error('Chrome exited before DevTools started');
    try {
      debugPort = Number((await fs.readFile(path.join(profile, 'DevToolsActivePort'), 'utf8')).split('\n')[0]);
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
    }
    if (!debugPort) await sleep(50);
  }
  if (!debugPort) throw new Error('Chrome DevTools did not start');
  const targets = await (await fetch(`http://127.0.0.1:${debugPort}/json`)).json();
  const target = targets.find((entry) => entry.type === 'page');
  assert.ok(target?.webSocketDebuggerUrl);
  ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    ws.addEventListener('open', resolve, { once: true });
    ws.addEventListener('error', reject, { once: true });
  });
  let nextId = 0;
  const pending = new Map();
  const pageErrors = [];
  ws.addEventListener('message', ({ data }) => {
    const message = JSON.parse(data),
      callback = pending.get(message.id);
    if (message.method === 'Runtime.exceptionThrown') {
      pageErrors.push(
        (
          message.params.exceptionDetails.exception?.description ||
          message.params.exceptionDetails.text ||
          'page error'
        ).split('\n')[0]
      );
    }
    if (callback) {
      pending.delete(message.id);
      message.error ? callback.reject(new Error(message.error.message)) : callback.resolve(message.result);
    }
  });
  const command = (method, params = {}) =>
    new Promise((resolve, reject) => {
      const id = ++nextId;
      pending.set(id, { resolve, reject });
      ws.send(JSON.stringify({ id, method, params }));
    });
  const evaluate = async (expression) => {
    const result = await command('Runtime.evaluate', { expression, returnByValue: true });
    if (result.exceptionDetails) throw new Error('Chrome evaluation failed');
    return result.result.value;
  };
  const waitFor = async (expression) => {
    const until = Date.now() + 10000;
    while (Date.now() < until) {
      if (await evaluate(expression)) return;
      await sleep(50);
    }
    const diagnostic = await evaluate(`JSON.stringify({ ready: document.readyState, hasHash: !!location.hash,
      error: document.querySelector('#error')?.textContent, hidden: document.querySelector('#error')?.hidden,
      connected: document.querySelector('#connection')?.textContent,
      storedToken: !!sessionStorage.getItem('acp-local-ide-preview-token'),
      mediaInspection: document.querySelector('#media-inspect-status')?.textContent })`);
    throw new Error(
      `Chrome did not reach expected state: ${expression}; ${diagnostic}; pageErrors=${JSON.stringify(pageErrors)}`
    );
  };
  await command('Runtime.enable');
  await command('Page.enable');
  await command('Page.navigate', { url: origin + '/' });
  await waitFor("document.querySelector('#login-dialog')?.open");
  assert.equal(loginCount, 0);
  assert.equal(stateCount, 0);
  const setup = { id: 'fixture', password, url: `${origin}/` };
  await submitFixtureLogin(evaluate, { ...setup, password: 'invalid fixture password' });
  await waitFor("document.querySelector('#login-error').textContent.includes('IDまたはパスワード')");
  assert.equal(stateCount, 0);
  await submitFixtureLogin(evaluate, setup);
  await waitFor("document.querySelector('#connection')?.textContent === '接続中'");
  const stateDeadline = Date.now() + 10000;
  while (!stateCount && Date.now() < stateDeadline) await sleep(50);
  assert.equal(loginCount, 1);
  assert.ok(stateCount >= 1);
  assert.equal(await evaluate("sessionStorage.getItem('acp-local-ide-preview-token')"), null);
  const statesBeforeReload = stateCount;
  await command('Page.reload');
  await waitFor("document.querySelector('#login-dialog')?.open");
  assert.equal(stateCount, statesBeforeReload);
  await submitFixtureLogin(evaluate, setup);
  await waitFor("document.querySelector('#connection')?.textContent === '接続中'");
  assert.equal(loginCount, 2);
  await waitFor("document.querySelector('#media-inspect')?.disabled === false");
  await evaluate(`window.auditPreviousFetch = window.fetch;
    window.auditResult = {referencedChecked:2,valid:1,missing:1,invalidOrUnavailable:0,metadataMismatch:0,
      unconfirmedNames:3,unknownNames:1,referencedTruncated:false,namesTruncated:false,byteBudgetExceeded:false,legacyPresent:true,
      legacyRecordsScanned:3,legacyRecordsInvalid:1,legacyReferencesChecked:2,legacyValid:1,legacyMissing:1,
      legacyInvalidOrUnavailable:0,legacyMetadataMismatch:0,legacyScanTruncated:true};
    window.fetch = function(route, options) {
      if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/media/inspect') {
        const result = structuredClone(window.auditResult);
        const reply = () => new Response(JSON.stringify(result), {headers:{'Content-Type':'application/json'}});
        if (window.holdAudit) return new Promise(resolve => { window.releaseAudit = () => resolve(reply()); });
        return Promise.resolve(reply());
      }
      return window.auditPreviousFetch.apply(this, arguments);
    };
    document.querySelector('#media-inspect').click()`);
  await waitFor("document.querySelector('#media-inspect-status').textContent.includes('旧画像参照 2 件')");
  assert.match(
    await evaluate("document.querySelector('#media-inspect-status').textContent"),
    /旧記録 3 件中 1 件.*欠落 1.*一部のみ.*削除対象の判定ではありません/
  );
  await evaluate(`window.auditResult.legacyMissing = 0; document.querySelector('#media-inspect').click()`);
  await waitFor("document.querySelector('#media-inspect-status').textContent.includes('失敗')");
  await evaluate(
    `window.auditResult.legacyMissing = 1; window.holdAudit = true; document.querySelector('#media-inspect').click()`
  );
  await waitFor("typeof window.releaseAudit === 'function'");
  for (const stream of streams) stream.end();
  await waitFor("document.querySelector('#media-inspect-status').textContent.includes('接続が変わったため')");
  await evaluate('window.releaseAudit()');
  await sleep(100);
  assert.match(await evaluate("document.querySelector('#media-inspect-status').textContent"), /接続が変わったため/);
  await evaluate('window.fetch = window.auditPreviousFetch');
  await waitFor("document.querySelector('#connection')?.textContent === '接続中'");
  const notice = (cursor, id) => ({
    cursor,
    id,
    sessionId: null,
    agentSessionId: null,
    agentProfileId: null,
    kind: 'complete',
    at: `synthetic-${id}`,
    read: false,
    resolved: true,
    resolution: null
  });
  let currentNotificationPreferences = initialNotificationPreferences;
  const noticePage = (notifications, nextBefore = null) => ({
    notifications,
    nextBefore,
    desktopEnabled: false,
    preferences: currentNotificationPreferences
  });
  notificationPages.first = noticePage([notice(9, 'first')], 9);
  notificationPages.older = noticePage([notice(9, 'duplicate')]);
  for (const stream of streams) stream.write('event: notifications_changed\ndata: {}\n\n');
  await waitFor("document.querySelector('#notifications')?.textContent.includes('synthetic-first')");
  await evaluate("document.querySelector('#notifications-more').click()");
  await waitFor("document.querySelector('#error')?.textContent.includes('通知の識別情報を確認できません')");
  assert.equal(
    await evaluate("document.querySelector('#notifications').textContent.includes('synthetic-duplicate')"),
    false
  );
  notificationPages.older = noticePage([notice(8, 'older')]);
  await evaluate("document.querySelector('#notifications-more').click()");
  await waitFor("document.querySelector('#notifications')?.textContent.includes('synthetic-older')");
  await evaluate(
    "[...document.querySelectorAll('#notifications article')].find(x => x.textContent.includes('synthetic-first')).querySelector('button').click()"
  );
  const untilRead = Date.now() + 10000;
  while (!notificationReads.length && Date.now() < untilRead) await sleep(50);
  assert.deepEqual(notificationReads, [{ ids: ['first'] }]);
  await evaluate(
    "[...document.querySelectorAll('#notifications article')].find(x => x.textContent.includes('synthetic-first')).querySelectorAll('button')[1].click()"
  );
  await waitFor("document.querySelector('#confirmation-dialog').open");
  notificationPages.first = noticePage([notice(10, 'new')]);
  for (const stream of streams) stream.write('event: notifications_changed\ndata: {}\n\n');
  await waitFor("document.querySelector('#notifications')?.textContent.includes('synthetic-new')");
  await evaluate("document.querySelector('#confirmation-accept').click()");
  await waitFor("!document.querySelector('#confirmation-dialog').open");
  await sleep(100);
  assert.deepEqual(notificationDeletes, []);
  await evaluate(`window.syntheticNotices = [];
    const originalNotification = Object.getOwnPropertyDescriptor(window, 'Notification'), originalRandom = Math.random;
    Object.defineProperty(document, 'hidden', { configurable: true, get: () => true });
    Object.defineProperty(window, 'Notification', { configurable: true, value: class {
      static permission = 'granted'; constructor(title, options) { window.syntheticNotices.push({title, options}); }
    } });
    Math.random = () => 0.999;
    const realSetTimeout = window.setTimeout, realClearTimeout = window.clearTimeout;
    window.syntheticNoticeTimers = new Map(); let syntheticTimerId = -1;
    window.setTimeout = (fn, delay, ...args) => {
      if (delay !== 149) return realSetTimeout(fn, delay, ...args);
      const id = syntheticTimerId--; window.syntheticNoticeTimers.set(id, fn); return id;
    };
    window.clearTimeout = (id) => { if (id < 0) window.syntheticNoticeTimers.delete(id); else realClearTimeout(id); };
    window.syntheticRestoreNotices = () => {
      delete document.hidden; if (originalNotification) Object.defineProperty(window, 'Notification', originalNotification);
      else delete window.Notification; Math.random = originalRandom;
      window.setTimeout = realSetTimeout; window.clearTimeout = realClearTimeout;
    };`);
  const desktopPage = (rows) => ({ ...noticePage(rows), desktopEnabled: true });
  notificationPages.first = desktopPage([notice(12, 'desktop')]);
  for (const stream of streams) stream.write('event: notifications_changed\ndata: {}\n\n');
  await waitFor(
    "document.querySelector('#notifications')?.textContent.includes('synthetic-desktop') && window.syntheticNoticeTimers.size === 1"
  );
  notificationPages.first = desktopPage([{ ...notice(12, 'desktop'), at: 'synthetic-desktop-refreshed' }]);
  for (const stream of streams) stream.write('event: notifications_changed\ndata: {}\n\n');
  await waitFor(
    "document.querySelector('#notifications')?.textContent.includes('synthetic-desktop-refreshed') && window.syntheticNoticeTimers.size === 1"
  );
  await evaluate(
    'for (const callback of window.syntheticNoticeTimers.values()) callback(); window.syntheticNoticeTimers.clear()'
  );
  assert.equal(
    await evaluate('window.syntheticNotices.length'),
    1,
    'refresh must preserve a still-unread pending notification'
  );
  notificationPages.first = desktopPage([notice(13, 'read-before-delay')]);
  for (const stream of streams) stream.write('event: notifications_changed\ndata: {}\n\n');
  await waitFor(
    "document.querySelector('#notifications')?.textContent.includes('synthetic-read-before-delay') && window.syntheticNoticeTimers.size === 1"
  );
  notificationPages.first = desktopPage([{ ...notice(13, 'read-before-delay'), read: true }]);
  for (const stream of streams) stream.write('event: notifications_changed\ndata: {}\n\n');
  await waitFor(
    "document.querySelector('#notifications')?.textContent.includes('既読 / 完了') && window.syntheticNoticeTimers.size === 0"
  );
  assert.equal(await evaluate('window.syntheticNotices.length'), 1, 'a read notification must not fire later');
  const savedPreferences = {
    revision: 1,
    configured: true,
    values: { complete: false, approval: true, error: true, sound: false }
  };
  notificationPages.first = { ...desktopPage([notice(14, 'disabled-kind')]), preferences: savedPreferences };
  for (const stream of streams) stream.write('event: notifications_changed\ndata: {}\n\n');
  await waitFor("document.querySelector('#notifications')?.textContent.includes('synthetic-disabled-kind')");
  assert.equal(
    await evaluate('window.syntheticNoticeTimers.size'),
    0,
    'a disabled notification kind must not be scheduled'
  );
  notificationPages.first = {
    ...desktopPage([notice(15, 'silent-kind')]),
    preferences: { ...savedPreferences, revision: 2, values: { ...savedPreferences.values, complete: true } }
  };
  for (const stream of streams) stream.write('event: notifications_changed\ndata: {}\n\n');
  await waitFor(
    "document.querySelector('#notifications')?.textContent.includes('synthetic-silent-kind') && window.syntheticNoticeTimers.size === 1"
  );
  await evaluate(
    'for (const callback of window.syntheticNoticeTimers.values()) callback(); window.syntheticNoticeTimers.clear()'
  );
  assert.equal(await evaluate('window.syntheticNotices.at(-1).options.silent'), true);
  await evaluate('window.syntheticRestoreNotices()');
  currentNotificationPreferences = {
    ...savedPreferences,
    revision: 2,
    values: { ...savedPreferences.values, complete: true }
  };
  notificationPages.first = noticePage([]);
  await evaluate(
    "document.querySelector('#history-query').value = 'synthetic'; document.querySelector('#history-search-form').requestSubmit()"
  );
  await waitFor(
    "document.querySelector('#history-search-results')?.textContent.includes('最初の検索結果') && !document.querySelector('#history-search-more').hidden"
  );
  await evaluate("document.querySelector('#history-search-more').click()");
  await waitFor("document.querySelector('#error')?.textContent.includes('履歴検索の結果を確認できません')");
  assert.equal(
    await evaluate("document.querySelector('#history-search-results').textContent.includes('追加してはいけない')"),
    false
  );
  assert.equal(
    await evaluate("document.querySelector('#history-search-results').textContent.includes('最初の検索結果')"),
    true
  );
  badSearchPage = false;
  await evaluate("document.querySelector('#history-search-more').click()");
  await waitFor("document.querySelector('#history-search-results')?.textContent.includes('次の検索結果')");
  await evaluate(
    "document.querySelector('#history-query').value = ''; document.querySelector('#history-query').dispatchEvent(new Event('input', {bubbles:true}))"
  );
  snapshot.active = {
    rowId: 1,
    agentProfileId: 'copilot',
    sessionId: 'synthetic-session',
    epoch: 'synthetic-epoch',
    cwd: '/synthetic',
    latestCursor: historyCursor(3),
    configOptions: [],
    commands: []
  };
  snapshot.phase = 'idle';
  snapshot.sessions = [
    {
      id: 1,
      agentProfileId: 'copilot',
      agentSessionId: 'synthetic-session',
      workspace: '/synthetic',
      metadata: { alias: '合成会話 A' }
    }
  ];
  badOlderPage = true;
  await command('Page.reload');
  await submitFixtureLogin(evaluate, setup);
  await waitFor("document.querySelector('#messages')?.textContent.includes('末尾の合成履歴')");
  await waitFor("document.querySelector('#session-title')?.textContent === '合成会話 A'");
  notificationPages.first = noticePage([
    { ...notice(11, 'target'), sessionId: 1, agentSessionId: 'synthetic-session', agentProfileId: 'copilot' }
  ]);
  for (const stream of streams) stream.write('event: notifications_changed\ndata: {}\n\n');
  await waitFor("document.querySelector('#notifications')?.textContent.includes('synthetic-target')");
  snapshot.sessions[0] = {
    ...snapshot.sessions[0],
    agentProfileId: 'other-profile',
    metadata: { alias: '別プロフィール' }
  };
  for (const stream of streams) stream.write('event: sessions_changed\ndata: {}\n\n');
  await waitFor("document.querySelector('#sessions')?.textContent.includes('別プロフィール')");
  await evaluate(
    "[...document.querySelectorAll('#notifications article')].find(x => x.textContent.includes('synthetic-target')).querySelectorAll('button')[1].click()"
  );
  await waitFor("document.querySelector('#error')?.textContent.includes('通知の会話を確認できません')");
  assert.equal(openRequests.length, 0);
  snapshot.sessions[0] = { ...snapshot.sessions[0], agentProfileId: 'copilot', metadata: { alias: '合成会話 A' } };
  for (const stream of streams) stream.write('event: sessions_changed\ndata: {}\n\n');
  await waitFor("document.querySelector('#sessions')?.textContent.includes('合成会話 A')");
  snapshot.sessions.push({
    id: 99,
    agentProfileId: 'saved-profile',
    agentSessionId: 'saved-session',
    workspace: null,
    metadata: { alias: '保存会話 B' }
  });
  for (const stream of streams) stream.write('event: sessions_changed\ndata: {}\n\n');
  await waitFor("document.querySelector('#sessions')?.textContent.includes('保存会話 B')");
  assert.equal(
    await evaluate(
      "[...document.querySelectorAll('#sessions .session-row')].find(row => row.textContent.includes('保存会話 B')).querySelector('button').disabled"
    ),
    true
  );
  const opensBeforeHistory = openRequests.length;
  holdSavedHistory = true;
  await evaluate(
    "[...document.querySelectorAll('#sessions .session-row')].find(row => row.textContent.includes('保存会話 B')).querySelector('[aria-label$=\"の保存履歴を閲覧\"]').click()"
  );
  let savedDeadline = Date.now() + 10000;
  while (!heldSavedHistory && Date.now() < savedDeadline) await sleep(50);
  assert.ok(heldSavedHistory);
  await evaluate("document.querySelector('#saved-history-close').click()");
  heldSavedHistory();
  heldSavedHistory = null;
  holdSavedHistory = false;
  await sleep(100);
  assert.equal(await evaluate("document.querySelector('#saved-history').hidden"), true);
  assert.equal(await evaluate("document.querySelector('#saved-history-messages').textContent"), '');
  await evaluate(
    "[...document.querySelectorAll('#sessions .session-row')].find(row => row.textContent.includes('保存会話 B')).querySelector('[aria-label$=\"の保存履歴を閲覧\"]').click()"
  );
  await waitFor("document.querySelector('#saved-history-messages')?.textContent.includes('保存会話の画像付き履歴')");
  assert.equal(await evaluate("document.querySelector('#saved-history-replays').disabled"), false);
  await evaluate("document.querySelector('#saved-history-replays').click()");
  await waitFor(
    "[...document.querySelectorAll('dialog[open]')].some(dialog => dialog.textContent.includes('保存した再生はありません'))"
  );
  assert.deepEqual(savedReplayRequests.at(-1), {
    rowId: 99,
    agentProfileId: 'saved-profile',
    agentSessionId: 'saved-session'
  });
  await evaluate(
    "[...document.querySelectorAll('dialog[open]')].find(dialog => dialog.textContent.includes('保存した再生はありません')).querySelector('button:last-child').click()"
  );
  assert.equal(
    await evaluate(
      "document.querySelector('#messages').textContent.includes('末尾の合成履歴') && !document.querySelector('#send').disabled"
    ),
    true
  );
  assert.equal(openRequests.length, opensBeforeHistory);
  badSavedOlderPage = true;
  await evaluate("document.querySelector('#saved-history-older').click()");
  await waitFor("document.querySelector('#error')?.textContent.includes('履歴の応答または順序')");
  assert.equal(
    await evaluate("document.querySelector('#saved-history-messages').textContent.includes('不正な重複')"),
    false
  );
  badSavedOlderPage = false;
  holdSavedOlder = true;
  await evaluate("document.querySelector('#saved-history-older').click()");
  savedDeadline = Date.now() + 10000;
  while (!heldSavedOlder && Date.now() < savedDeadline) await sleep(50);
  assert.ok(heldSavedOlder);
  await evaluate(
    "[...document.querySelectorAll('#sessions .session-row')].find(row => row.textContent.includes('保存会話 B')).querySelector('[aria-label$=\"の保存履歴を閲覧\"]').click()"
  );
  await waitFor("document.querySelector('#saved-history-messages')?.textContent.includes('保存会話の画像付き履歴')");
  heldSavedOlder();
  heldSavedOlder = null;
  holdSavedOlder = false;
  await sleep(100);
  assert.equal(
    await evaluate("document.querySelector('#saved-history-messages').textContent.includes('保存会話の古い履歴')"),
    false
  );
  assert.equal(await evaluate("document.querySelector('#saved-history-older').disabled"), false);
  await evaluate("document.querySelector('#saved-history-older').click()");
  await waitFor("document.querySelector('#saved-history-messages')?.textContent.includes('保存会話の古い履歴')");
  assert.deepEqual(savedHistoryRequests.at(-1), {
    rowId: '99',
    agentProfileId: 'saved-profile',
    agentSessionId: 'saved-session',
    limit: '100',
    beforeSource: 'event',
    beforePosition: '4',
    throughSource: 'event',
    throughPosition: '5'
  });
  await evaluate(
    "document.querySelector('#saved-history-close').click(); document.querySelector('#history-query').value = 'saved-search'; document.querySelector('#history-search-form').requestSubmit()"
  );
  await waitFor("document.querySelector('#history-search-results')?.textContent.includes('合成検索')");
  assert.equal(await evaluate("document.querySelector('#history-search-results .session-row button').disabled"), true);
  await evaluate('document.querySelector(\'#history-search-results [aria-label$="の保存履歴を閲覧"]\').click()');
  await waitFor("document.querySelector('#saved-history-messages')?.textContent.includes('保存会話の画像付き履歴')");
  holdSavedMedia = true;
  await evaluate(
    "[...document.querySelectorAll('#saved-history-messages button')].find(b => b.textContent === '画像 1 を表示').click()"
  );
  savedDeadline = Date.now() + 10000;
  while (!heldSavedMedia && Date.now() < savedDeadline) await sleep(50);
  assert.ok(heldSavedMedia);
  snapshot.sessions.pop();
  for (const stream of streams) stream.write('event: sessions_changed\ndata: {}\n\n');
  await waitFor("document.querySelector('#saved-history').hidden");
  heldSavedMedia();
  heldSavedMedia = null;
  holdSavedMedia = false;
  await sleep(100);
  assert.equal(await evaluate("document.querySelector('#saved-history-messages img')"), null);
  assert.equal(await evaluate("document.querySelector('#messages').textContent.includes('末尾の合成履歴')"), true);
  const approval = {
    id: 'synthetic-approval',
    rowId: 1,
    agentProfileId: 'copilot',
    sessionId: 'synthetic-session',
    epoch: 'synthetic-epoch',
    toolCall: { title: '合成操作' },
    choices: [{ kind: 'allow_once', optionId: 'allow' }]
  };
  snapshot.permissions = [{ ...approval, rowId: 2 }];
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor("document.querySelector('#error')?.textContent.includes('承認要求の対象を確認できません')");
  assert.equal(await evaluate("document.querySelector('#permissions').children.length"), 0);
  snapshot.permissions = [approval, { ...approval }];
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await sleep(200);
  assert.equal(
    await evaluate("document.querySelector('#permissions').children.length"),
    0,
    'duplicate approval IDs must not render'
  );
  snapshot.permissions = [{ ...approval, choices: [{ kind: 'allow_always', optionId: 'allow-always' }] }];
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await sleep(200);
  assert.equal(
    await evaluate("document.querySelector('#permissions').children.length"),
    0,
    'an unsupported approval must not be labeled as a rejection'
  );
  snapshot.permissions = [approval];
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor(
    "[...document.querySelectorAll('#permissions button')].some(b => b.textContent.startsWith('今回のみ許可'))"
  );
  await evaluate(
    "[...document.querySelectorAll('#permissions button')].find(b => b.textContent.startsWith('今回のみ許可')).click()"
  );
  const approvalDeadline = Date.now() + 10000;
  while (!permissionRequests.length && Date.now() < approvalDeadline) await sleep(50);
  assert.deepEqual(permissionRequests, [
    { target: { sessionId: approval.sessionId, epoch: approval.epoch }, id: approval.id, optionId: 'allow' }
  ]);
  snapshot.permissions = [];
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor("document.querySelector('#permissions').children.length === 0");
  snapshot.sessions.push({ ...snapshot.sessions[0], agentProfileId: 'other', metadata: { alias: '誤った会話' } });
  for (const stream of streams) stream.write('event: sessions_changed\ndata: {}\n\n');
  await waitFor("document.querySelector('#error')?.textContent.includes('識別情報が重複')");
  assert.equal(await evaluate("document.querySelector('#session-title')?.textContent"), '合成会話 A');
  assert.equal(await evaluate("document.querySelector('#sessions')?.textContent.includes('誤った会話')"), false);
  snapshot.sessions.pop();
  const beforeListRefresh = stateCount;
  for (const stream of streams) stream.write('event: sessions_changed\ndata: {}\n\n');
  const listDeadline = Date.now() + 10000;
  while (stateCount === beforeListRefresh && Date.now() < listDeadline) await sleep(50);
  assert.ok(stateCount > beforeListRefresh);
  assert.equal(await evaluate("document.querySelector('#messages strong')?.textContent"), '強調');
  assert.equal(await evaluate("document.querySelector('#messages a')?.rel"), 'noopener noreferrer');
  assert.equal(await evaluate("document.querySelector('#messages img')"), null);
  assert.equal(await evaluate("document.querySelector('#messages .code-block pre')?.textContent"), 'const x = 1;');
  await evaluate("document.querySelector('#load-older').click()");
  await waitFor("document.querySelector('#error')?.textContent.includes('履歴の応答または順序')");
  assert.equal(await evaluate("document.querySelector('#messages').textContent.includes('重複してはいけない')"), false);
  assert.equal(await evaluate("document.querySelector('#messages').textContent.includes('末尾の合成履歴')"), true);
  badOlderPage = false;
  await evaluate("document.querySelector('#load-older').click()");
  await waitFor("document.querySelector('#messages')?.textContent.includes('古い合成履歴')");
  assert.ok(historyRequests >= 3);
  await evaluate(`window.syntheticMediaBlobs = 0;
    const originalBlob = Response.prototype.blob;
    Response.prototype.blob = async function () {
      const blob = await originalBlob.call(this);
      window.syntheticMediaBlobs++;
      return blob;
    };`);
  holdMedia = true;
  await evaluate(
    "[...document.querySelectorAll('#messages button')].find(b => b.textContent === '画像 1 を表示').click()"
  );
  const mediaDeadline = Date.now() + 10000;
  while (!heldMedia && Date.now() < mediaDeadline) await sleep(50);
  assert.ok(heldMedia);
  snapshot.active.agentProfileId = 'media-other-profile';
  snapshot.active.epoch = 'media-other-epoch';
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor(
    "[...document.querySelectorAll('#messages button')].some(b => b.textContent === '画像 1 を表示' && !b.disabled)"
  );
  assert.equal(await evaluate("document.querySelector('#session-title')?.textContent"), '会話');
  heldMedia();
  heldMedia = null;
  holdMedia = false;
  await waitFor('window.syntheticMediaBlobs === 1');
  assert.equal(await evaluate("document.querySelector('#messages img')"), null);
  await evaluate(
    "[...document.querySelectorAll('#messages button')].find(b => b.textContent === '画像 1 を表示').click()"
  );
  await waitFor("document.querySelector('#messages img.history-image')?.complete");
  assert.equal(mediaRequests, 2);
  await evaluate("document.querySelector('#export-history').click()");
  await waitFor("document.querySelector('#confirmation-dialog')?.open");
  snapshot.active.agentProfileId = 'copilot';
  snapshot.active.epoch = 'synthetic-epoch';
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor("document.querySelector('#messages img.history-image') === null");
  assert.equal(await evaluate("document.querySelector('#session-title')?.textContent"), '合成会話 A');
  await evaluate("document.querySelector('#confirmation-accept').click()");
  await waitFor("document.querySelector('#error')?.textContent.includes('会話が切り替わったため、書き出しを中止')");
  assert.equal(exportRequests, 0);
  await evaluate(`HTMLAnchorElement.prototype.click = function () { window.syntheticDownload = this.download; };
    document.querySelector('#export-history').click()`);
  await waitFor("document.querySelector('#confirmation-dialog')?.open");
  await evaluate("document.querySelector('#confirmation-accept').click()");
  await waitFor("window.syntheticDownload === 'acp-local-ide-history.jsonl'");
  assert.equal(exportRequests, 1);
  for (const [seq, rowId, profile, epoch, text] of [
    [1, 2, 'copilot', 'synthetic-epoch', '別の保存行'],
    [2, 1, 'copilot', 'old-epoch', '古い実行世代'],
    [3, 1, 'other-profile', 'synthetic-epoch', '別のプロフィール'],
    [4, 1, 'copilot', 'synthetic-epoch', '現在の通知']
  ]) {
    const record = {
      type: 'update',
      bootId: 'synthetic',
      seq,
      rowId,
      agentProfileId: profile,
      epoch,
      sessionId: 'synthetic-session',
      turn: seq,
      cursor: historyCursor(seq + 3),
      data: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text } }
    };
    for (const stream of streams) stream.write(`event: record\ndata: ${JSON.stringify(record)}\n\n`);
  }
  await waitFor("document.querySelector('#messages')?.textContent.includes('現在の通知')");
  assert.equal(await evaluate("document.querySelector('#messages').textContent.includes('別の保存行')"), false);
  assert.equal(await evaluate("document.querySelector('#messages').textContent.includes('古い実行世代')"), false);
  assert.equal(await evaluate("document.querySelector('#messages').textContent.includes('別のプロフィール')"), false);
  await evaluate(`sessionStorage.setItem('acp-preview-prompt:synthetic-session', '帰属未確認の旧下書き');
    document.querySelector('#prompt').value = 'プロフィール A';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles: true}));`);
  snapshot.active.agentProfileId = 'other-profile';
  snapshot.active.epoch = 'other-epoch';
  let previousStateCount = stateCount;
  await command('Page.reload');
  await submitFixtureLogin(evaluate, setup);
  let reloadDeadline = Date.now() + 10000;
  while (stateCount === previousStateCount && Date.now() < reloadDeadline) await sleep(50);
  assert.ok(stateCount > previousStateCount);
  await waitFor("document.querySelector('#messages')?.textContent.includes('末尾の合成履歴')");
  assert.equal(await evaluate("document.querySelector('#prompt').value"), '');
  assert.equal(await evaluate("sessionStorage.getItem('acp-preview-prompt:synthetic-session')"), null);
  assert.equal(await evaluate("document.querySelector('#legacy-drafts')"), null);
  await evaluate(`document.querySelector('#prompt').value = 'プロフィール B';
    document.querySelector('#prompt').dispatchEvent(new Event('input', {bubbles: true}));`);
  snapshot.active.agentProfileId = 'copilot';
  snapshot.active.epoch = 'another-epoch';
  previousStateCount = stateCount;
  await command('Page.reload');
  await submitFixtureLogin(evaluate, setup);
  reloadDeadline = Date.now() + 10000;
  while (stateCount === previousStateCount && Date.now() < reloadDeadline) await sleep(50);
  assert.ok(stateCount > previousStateCount);
  await waitFor("document.querySelector('#prompt')?.value === ''");
  snapshot.capabilities = { promptCapabilities: { image: true } };
  const selectImage = async (name, size) => {
    await evaluate(`(() => {
      const transfer = new DataTransfer();
      transfer.items.add(new File([new Uint8Array(${size})], ${JSON.stringify(name)}, {type: 'image/png'}));
      const input = document.querySelector('#attachment-input');
      input.files = transfer.files;
      input.dispatchEvent(new Event('change', {bubbles: true}));
    })()`);
  };
  for (let i = 0; i < 5; i++) {
    snapshot.active.agentProfileId = `attachment-profile-${i}`;
    snapshot.active.epoch = `attachment-epoch-${i}`;
    for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
    await waitFor(
      "document.querySelector('#attachment-status')?.textContent === '0 枚を選択中' && !document.querySelector('#attachment-input')?.disabled"
    );
    await selectImage(`image-${i}.png`, (i === 4 ? 3 : 5) * 1024 * 1024);
    await waitFor("document.querySelector('#attachment-status')?.textContent === '1 枚を選択中'");
  }
  await selectImage('extra.png', 1024 * 1024);
  await waitFor("document.querySelector('#attachment-status')?.textContent === '2 枚を選択中'");
  await selectImage('over-limit.png', 1024 * 1024);
  await waitFor("document.querySelector('#error')?.textContent.includes('このタブに保持できる画像の上限')");
  assert.equal(await evaluate("document.querySelector('#attachment-status').textContent"), '2 枚を選択中');
  snapshot.workspaces = [{ id: 1, path: '/synthetic', displayPath: '/synthetic' }];
  for (const stream of streams) stream.write('event: sessions_changed\ndata: {}\n\n');
  await waitFor("document.querySelector('#workspaces')?.value === '1'");
  snapshot.workspaces = [...snapshot.workspaces, { id: 1, path: '/other', displayPath: '/other' }];
  for (const stream of streams) stream.write('event: sessions_changed\ndata: {}\n\n');
  await waitFor("document.querySelector('#error')?.textContent.includes('作業場所の識別情報が重複')");
  assert.equal(await evaluate("document.querySelector('#workspaces').options.length"), 1);
  assert.equal(await evaluate("document.querySelector('#workspaces').value"), '1');
  snapshot.workspaces = snapshot.workspaces.slice(0, 1);
  for (const stream of streams) stream.write('event: sessions_changed\ndata: {}\n\n');
  await evaluate("document.querySelector('#error').textContent = ''");
  const invalidState = {
    ...snapshot,
    workspaces: [...snapshot.workspaces, { id: 1, path: '/other', displayPath: '/other' }]
  };
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(invalidState)}\n\n`);
  await waitFor("document.querySelector('#error')?.textContent.includes('作業場所の識別情報が重複')");
  assert.equal(await evaluate("document.querySelector('#workspaces').options.length"), 1);
  await waitFor("document.querySelector('#connection')?.textContent === '接続中'");
  await evaluate("document.querySelector('#error').textContent = ''");
  const invalidEpoch = { ...snapshot, active: { ...snapshot.active, epoch: undefined } };
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(invalidEpoch)}\n\n`);
  await waitFor("document.querySelector('#error')?.textContent.includes('履歴の対象または位置')");
  await waitFor("document.querySelector('#connection')?.textContent === '接続中'");
  await evaluate("document.querySelector('#error').textContent = ''");
  const missingRecordState = {
    ...snapshot,
    active: { ...snapshot.active, latestCursor: historyCursor(4) },
    phase: 'running'
  };
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(missingRecordState)}\n\n`);
  await waitFor("document.querySelector('#error')?.textContent.includes('履歴の水位が一致しない')");
  assert.notEqual(await evaluate("document.querySelector('#phase').textContent"), '実行中');
  await waitFor("document.querySelector('#connection')?.textContent === '接続中'");
  await evaluate(
    "document.querySelector('#request-yolo').checked = true; document.querySelector('#new-session').click()"
  );
  await waitFor("document.querySelector('#confirmation-dialog').open");
  snapshot.active = { ...snapshot.active, rowId: 2 };
  snapshot.sessions = [
    {
      id: 2,
      agentProfileId: snapshot.active.agentProfileId,
      agentSessionId: snapshot.active.sessionId,
      workspace: '/synthetic',
      metadata: { alias: '確認中に切替' }
    }
  ];
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor("document.querySelector('#session-title').textContent === '確認中に切替'");
  await evaluate("document.querySelector('#confirmation-accept').click()");
  await waitFor("!document.querySelector('#confirmation-dialog').open");
  await sleep(200);
  assert.equal(openRequests.length, 0, 'confirmation for another saved row must not start a session');
  await waitFor("document.querySelector('#error').textContent.includes('会話が切り替わったため、開始を中止')");
  await evaluate("document.querySelector('#request-yolo').checked = false");
  snapshot.active = { ...snapshot.active, rowId: 1 };
  snapshot.sessions = [{ ...snapshot.sessions[0], id: 1, metadata: { alias: '確認後の会話' } }];
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor("document.querySelector('#session-title').textContent === '確認後の会話'");
  await evaluate(
    "document.querySelector('#request-yolo').checked = true; document.querySelector('#new-session').click()"
  );
  await waitFor("document.querySelector('#confirmation-dialog').open");
  snapshot.active = { ...snapshot.active, rowId: 2 };
  snapshot.sessions = [{ ...snapshot.sessions[0], id: 2, metadata: { alias: '一時切替' } }];
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor("document.querySelector('#session-title').textContent === '一時切替'");
  snapshot.active = { ...snapshot.active, rowId: 1 };
  snapshot.sessions = [{ ...snapshot.sessions[0], id: 1, metadata: { alias: '切替前に戻る' } }];
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor("document.querySelector('#session-title').textContent === '切替前に戻る'");
  await evaluate("document.querySelector('#confirmation-accept').click()");
  await waitFor("document.querySelector('#error').textContent.includes('会話が切り替わったため、開始を中止')");
  assert.equal(openRequests.length, 0, 'switching away and back invalidates a pending confirmation');
  await evaluate("document.querySelector('#request-yolo').checked = false");
  const branchTarget = {
    id: 3,
    agentProfileId: 'saved-profile',
    agentSessionId: 'saved-session',
    workspace: '/synthetic',
    metadata: { alias: '再開対象' }
  };
  snapshot.sessions.push(branchTarget);
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor(
    "[...document.querySelectorAll('#sessions .session-row')].some(row => row.textContent.includes('再開対象'))"
  );
  openReply = {
    status: 409,
    body: { error: 'branch changed', details: { kind: 'branch_changed', recorded: 'old', current: 'new' } }
  };
  await evaluate(
    "[...document.querySelectorAll('#sessions .session-row')].find(row => row.textContent.includes('再開対象')).querySelector('button').click()"
  );
  await waitFor(
    "document.querySelector('#confirmation-dialog').open && document.querySelector('#confirmation-message').textContent.includes('ブランチ')"
  );
  assert.equal(openRequests.length, 1);
  snapshot.active = { ...snapshot.active, rowId: 2 };
  snapshot.sessions = [{ ...snapshot.sessions[0], id: 2, metadata: { alias: '再試行前に切替' } }, branchTarget];
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor("document.querySelector('#session-title').textContent === '再試行前に切替'");
  await evaluate("document.querySelector('#confirmation-accept').click()");
  await waitFor("document.querySelector('#error').textContent.includes('会話が切り替わったため、開始を中止')");
  assert.equal(openRequests.length, 1, 'confirmation retry must not send an old target after a row change');
  await evaluate(
    "[...document.querySelectorAll('#sessions .session-row')].find(row => row.textContent.includes('再開対象')).querySelector('button').click()"
  );
  await waitFor(
    "document.querySelector('#confirmation-dialog').open && document.querySelector('#confirmation-message').textContent.includes('ブランチ')"
  );
  openReply = { status: 200, body: {} };
  await evaluate("document.querySelector('#confirmation-accept').click()");
  const openDeadline = Date.now() + 10000;
  while (openRequests.length < 3 && Date.now() < openDeadline) await sleep(50);
  assert.equal(openRequests.length, 3, 'an unchanged target should allow the confirmed retry');
  assert.equal(openRequests[2].confirmedBranch, 'new');
  snapshot.active = { ...snapshot.active, rowId: 1 };
  snapshot.sessions = [
    { ...snapshot.sessions[0], id: 1, metadata: { alias: '削除前の会話' } },
    {
      id: 3,
      agentProfileId: snapshot.active.agentProfileId,
      agentSessionId: 'other-session',
      workspace: '/synthetic',
      metadata: { alias: '削除対象' }
    }
  ];
  snapshot.capabilities.sessionCapabilities = { delete: {} };
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor("document.querySelector('#session-title').textContent === '削除前の会話'");
  await evaluate('document.querySelector(\'[aria-label="削除対象 を管理"]\').click()');
  await waitFor("!document.querySelector('#agent-manage-delete').disabled");
  await evaluate("document.querySelector('#agent-manage-delete').click()");
  await waitFor("document.querySelector('#confirmation-dialog').open");
  snapshot.active = { ...snapshot.active, rowId: 2 };
  snapshot.sessions[0] = { ...snapshot.sessions[0], id: 2, metadata: { alias: '削除確認中に切替' } };
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor("document.querySelector('#session-title').textContent === '削除確認中に切替'");
  await evaluate("document.querySelector('#confirmation-accept').click()");
  await waitFor("document.querySelector('#error').textContent.includes('会話が切り替わったため削除を中止')");
  assert.equal(agentDeleteRequests, 0);
  await evaluate("document.querySelector('#agent-manage-delete').click()");
  await waitFor("document.querySelector('#confirmation-dialog').open");
  await evaluate("document.querySelector('#confirmation-accept').click()");
  const deleteDeadline = Date.now() + 10000;
  while (!agentDeleteRequests && Date.now() < deleteDeadline) await sleep(50);
  assert.equal(agentDeleteRequests, 1, 'unchanged target should allow confirmed agent deletion');
  snapshot.active = { ...snapshot.active, rowId: 1 };
  snapshot.sessions = [{ ...snapshot.sessions[0], id: 1, metadata: { alias: '確認後の会話' } }];
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor("document.querySelector('#session-title').textContent === '確認後の会話'");
  await evaluate("document.querySelector('#refresh-files').click()");
  await waitFor("document.querySelector('#files')?.textContent.includes('example.txt')");
  await evaluate("document.querySelector('#files button').click()");
  await waitFor(
    "!document.querySelector('#editor').hidden && document.querySelector('#editor-text').value === '元のファイル'"
  );
  await evaluate(`document.querySelector('#editor-text').value = '未保存の編集';
    document.querySelector('#editor-text').dispatchEvent(new Event('input', {bubbles: true}));`);
  const backupKey = `acp-preview-v2:${JSON.stringify(['file', snapshot.active.agentProfileId, snapshot.active.sessionId, 1, 'example.txt'])}`;
  assert.equal(JSON.parse(await evaluate(`sessionStorage.getItem(${JSON.stringify(backupKey)})`)).text, '未保存の編集');
  const oldProfile = snapshot.active.agentProfileId,
    oldEpoch = snapshot.active.epoch;
  snapshot.active = { ...snapshot.active, agentProfileId: 'reconnected-profile', epoch: 'reconnected-epoch' };
  snapshot.sessions = [
    {
      id: 1,
      agentProfileId: 'reconnected-profile',
      agentSessionId: snapshot.active.sessionId,
      workspace: '/synthetic',
      metadata: { alias: '切断中に変更された一覧' }
    }
  ];
  omitListsOnStream = true;
  for (const stream of streams) stream.end();
  await waitFor(
    "document.querySelector('#connection')?.textContent === '接続中' && document.querySelector('#session-title').textContent === '切断中に変更された一覧' && document.querySelector('#prompt').value === ''"
  );
  assert.equal(
    await evaluate("document.querySelector('#editor').hidden"),
    true,
    'reconnect must hide an editor for a different active conversation'
  );
  assert.equal(JSON.parse(await evaluate(`sessionStorage.getItem(${JSON.stringify(backupKey)})`)).text, '未保存の編集');
  const writesAfterSwitch = draftWrites;
  await sleep(500);
  assert.equal(draftWrites, writesAfterSwitch, 'reconnect must cancel pending old-editor writes');
  await waitFor("document.querySelector('#session-title').textContent === '切断中に変更された一覧'");
  snapshot.active = { ...snapshot.active, agentProfileId: oldProfile, epoch: oldEpoch };
  snapshot.sessions[0] = {
    ...snapshot.sessions[0],
    agentProfileId: oldProfile,
    metadata: { alias: '再接続後の元の会話' }
  };
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor(
    "document.querySelector('#session-title').textContent === '再接続後の元の会話' && document.querySelector('#prompt').value === '' && !document.querySelector('#refresh-files').disabled"
  );
  await evaluate("document.querySelector('#refresh-files').click()");
  await waitFor("document.querySelector('#files')?.textContent.includes('example.txt')");
  await evaluate("document.querySelector('#files button').click()");
  await waitFor("!document.querySelector('#editor').hidden && !document.querySelector('#recover-draft').hidden");
  assert.equal(await evaluate("document.querySelector('#editor-text').disabled"), true);
  snapshot.active = { ...snapshot.active, agentProfileId: 'reconnected-profile', epoch: 'reconnected-epoch' };
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor("document.querySelector('#prompt').value === '' && document.querySelector('#editor').hidden");
  snapshot.active = { ...snapshot.active, agentProfileId: oldProfile, epoch: oldEpoch };
  snapshot.sessions[0] = { ...snapshot.sessions[0], agentProfileId: oldProfile, metadata: { alias: '復旧元の会話' } };
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor("document.querySelector('#session-title').textContent === '復旧元の会話'");
  await evaluate("document.querySelector('#refresh-files').click()");
  await waitFor("document.querySelector('#files')?.textContent.includes('example.txt')");
  await evaluate(`window.syntheticFileResponses = 0; const originalJson = Response.prototype.json;
    Response.prototype.json = async function () {
      const value = await originalJson.call(this);
      if (this.url.endsWith('/api/files/list') || this.url.endsWith('/api/drafts/read') ||
          this.url.endsWith('/api/drafts/write') || this.url.endsWith('/api/goals/create')) window.syntheticFileResponses++;
      return value;
    };`);
  holdFileList = true;
  holdFileRead = true;
  await evaluate("document.querySelector('#refresh-files').click(); document.querySelector('#files button').click()");
  const fileDeadline = Date.now() + 10000;
  while ((!heldFileList || !heldFileRead) && Date.now() < fileDeadline) await sleep(50);
  assert.ok(heldFileList && heldFileRead, 'both old-target requests should be in flight');
  snapshot.active = { ...snapshot.active, rowId: 2 };
  snapshot.sessions = [
    {
      id: 2,
      agentProfileId: oldProfile,
      agentSessionId: snapshot.active.sessionId,
      workspace: '/synthetic',
      metadata: { alias: '新しい保存行' }
    }
  ];
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor("document.querySelector('#session-title').textContent === '新しい保存行'");
  heldFileList();
  heldFileRead();
  await waitFor('window.syntheticFileResponses === 2');
  assert.equal(
    await evaluate("document.querySelector('#editor').hidden"),
    true,
    'old-row editor response must be ignored'
  );
  assert.equal(
    await evaluate("document.querySelector('#files').children.length"),
    0,
    'old-row file list must be ignored'
  );
  holdFileList = false;
  holdFileRead = false;
  await evaluate("document.querySelector('#refresh-files').click()");
  await waitFor("document.querySelector('#files')?.textContent.includes('other.txt')");
  await evaluate(
    "[...document.querySelectorAll('#files button')].find(b => b.textContent.includes('other.txt')).click()"
  );
  await waitFor(
    "!document.querySelector('#editor').hidden && document.querySelector('#editor-title').textContent === 'other.txt'"
  );
  holdDraftWrite = true;
  await evaluate(`document.querySelector('#editor-text').value = '別ファイルの未保存内容';
    document.querySelector('#editor-text').dispatchEvent(new Event('input', {bubbles: true}));
    document.querySelector('#files button').click(); document.querySelector('#new-session').click();`);
  const draftDeadline = Date.now() + 10000;
  while (!heldDraftWrite && Date.now() < draftDeadline) await sleep(50);
  assert.ok(heldDraftWrite, 'opening a file should wait for the previous draft write');
  const readsBeforeSwitch = fileReads;
  snapshot.active = { ...snapshot.active, rowId: 1 };
  snapshot.sessions = [{ ...snapshot.sessions[0], id: 1, metadata: { alias: '以前の保存行' } }];
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor("document.querySelector('#session-title').textContent === '以前の保存行'");
  const responsesBeforeWrite = await evaluate('window.syntheticFileResponses');
  heldDraftWrite();
  await waitFor(`window.syntheticFileResponses === ${responsesBeforeWrite + 1}`);
  await sleep(100);
  assert.equal(fileReads, readsBeforeSwitch, 'an old file click must not start a read for the new target');
  assert.equal(
    openRequests.length,
    3,
    'an old session click must not start a session after the draft flush changes targets'
  );
  assert.equal(await evaluate("document.querySelector('#editor').hidden"), true);
  await evaluate(`document.querySelector('#goal-title').value = '保存待ちの Goal';
    document.querySelector('#goal-title').dispatchEvent(new Event('input', {bubbles: true}));
    document.querySelector('#goal-form').requestSubmit();`);
  const goalDeadline = Date.now() + 10000;
  while (heldGoalCreates.length < 1 && Date.now() < goalDeadline) await sleep(50);
  assert.equal(heldGoalCreates.length, 1, 'goal creation should be in flight');
  snapshot.active = { ...snapshot.active, epoch: 'goal-new-epoch' };
  snapshot.phase = 'running';
  for (const stream of streams) stream.write(`event: state\ndata: ${JSON.stringify(snapshot)}\n\n`);
  await waitFor("document.querySelector('#phase').textContent === '実行中'");
  let responsesBeforeGoal = await evaluate('window.syntheticFileResponses');
  heldGoalCreates[0]();
  await waitFor(`window.syntheticFileResponses === ${responsesBeforeGoal + 1}`);
  await waitFor("!document.querySelector('#goal-fields').disabled");
  assert.equal(
    await evaluate("document.querySelector('#goal-title').value"),
    '保存待ちの Goal',
    'old-epoch goal response must preserve the draft'
  );
  assert.match(await evaluate("document.querySelector('#goal-status').textContent"), /保存結果を確認/);
  await evaluate("document.querySelector('#goal-reset').click()");
  await waitFor("document.querySelector('#confirmation-dialog').open");
  await evaluate("document.querySelector('#confirmation-accept').click()");
  await waitFor(
    "document.querySelector('#goal-title').value === '' && !document.querySelector('#goal-fields').disabled"
  );
  await evaluate(`document.querySelector('#goal-title').value = '切替後の新しい下書き';
    document.querySelector('#goal-title').dispatchEvent(new Event('input', {bubbles: true}));
    document.querySelector('#goal-form').requestSubmit();`);
  const nextGoalDeadline = Date.now() + 10000;
  while (heldGoalCreates.length < 2 && Date.now() < nextGoalDeadline) await sleep(50);
  assert.equal(heldGoalCreates.length, 2);
  await evaluate("document.querySelector('#goal-reset').click()");
  await waitFor("document.querySelector('#confirmation-dialog').open");
  assert.match(await evaluate("document.querySelector('#confirmation-message').textContent"), /取り消されず/);
  await evaluate("document.querySelector('#confirmation-accept').click()");
  await waitFor(
    "document.querySelector('#goal-title').value === '' && !document.querySelector('#goal-fields').disabled"
  );
  await evaluate(`document.querySelector('#goal-title').value = '新しい保存操作';
    document.querySelector('#goal-title').dispatchEvent(new Event('input', {bubbles: true}));
    document.querySelector('#goal-form').requestSubmit();`);
  const finalGoalDeadline = Date.now() + 10000;
  while (heldGoalCreates.length < 3 && Date.now() < finalGoalDeadline) await sleep(50);
  assert.equal(heldGoalCreates.length, 3);
  responsesBeforeGoal = await evaluate('window.syntheticFileResponses');
  heldGoalCreates[1]();
  await waitFor(`window.syntheticFileResponses === ${responsesBeforeGoal + 1}`);
  assert.equal(
    await evaluate("document.querySelector('#goal-title').value"),
    '新しい保存操作',
    'old goal response must not erase a new draft'
  );
  assert.equal(
    await evaluate("document.querySelector('#goal-fields').disabled"),
    true,
    'old goal response must not unlock a newer save'
  );
  heldGoalCreates[2]();
  await waitFor(
    "document.querySelector('#goal-title').value === '' && !document.querySelector('#goal-fields').disabled"
  );
  console.log(
    'Isolated Chrome authentication, notification preferences, history, media, export, live identity, drafts and attachment limits succeeded.'
  );
} finally {
  ws?.close();
  if (chrome && chrome.exitCode === null) {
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
  for (const socket of sockets) socket.destroy();
  await new Promise((resolve) => server.close(resolve));
  await fs.rm(profile, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
}
