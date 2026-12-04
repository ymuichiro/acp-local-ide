// Optional macOS browser test using only temporary legacy data and a local
// Rust server. No agent or model request is started.
import assert from 'node:assert/strict';
import { fixtureTrust, openFixture } from './browser-https.mjs';
import { spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';

const image = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScL1GQAAAABJRU5ErkJggg==',
  'base64'
);
const chromePath = process.env.ACP_TEST_CHROME || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';

async function stop(child, graceful) {
  if (!child || child.exitCode !== null || child.signalCode !== null) return;
  if (graceful) child.stdin?.end('\n');
  else child.kill('SIGTERM');
  for (let n = 0; n < 50 && child.exitCode === null && child.signalCode === null; n++) await sleep(100);
  if (child.exitCode === null && child.signalCode === null) {
    child.kill('SIGKILL');
    for (let n = 0; n < 20 && child.exitCode === null && child.signalCode === null; n++) await sleep(100);
  }
}

async function run(existing) {
  const temporary = await fs.mkdtemp(path.join(os.tmpdir(), 'acp-legacy-recovery-'));
  const profile = path.join(temporary, 'chrome');
  const good = path.join(temporary, 'image.png'),
    wrong = path.join(temporary, 'wrong.png');
  await fs.writeFile(good, image);
  const modified = Buffer.from(image);
  modified[modified.length - 1] ^= 1;
  await fs.writeFile(wrong, modified);
  const env = { ...process.env };
  delete env.ACP_TEST_BROWSER_EXISTING;
  if (existing) env.ACP_TEST_BROWSER_EXISTING = '1';
  const fixture = spawn(
    'cargo',
    [
      'test',
      '--test',
      'chrome_media_preview',
      'legacy_missing_image_browser_fixture',
      '--',
      '--ignored',
      '--exact',
      '--nocapture'
    ],
    { env, stdio: ['pipe', 'pipe', 'pipe'] }
  );
  let output = '',
    chrome,
    socket;
  fixture.stdout.setEncoding('utf8');
  fixture.stdout.on('data', (part) => {
    output += part;
  });
  fixture.stderr.resume();
  try {
    let setup;
    for (let n = 0; n < 1200; n++) {
      const match = /ACP_LEGACY_RECOVERY_FIXTURE=([^\r\n]+)/.exec(output);
      if (match) {
        setup = JSON.parse(match[1]);
        break;
      }
      if (output.length > 65536 || fixture.exitCode !== null || fixture.signalCode !== null)
        throw new Error('fixture did not start');
      await sleep(100);
    }
    assert.ok(setup, 'fixture setup timed out');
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
    for (let n = 0; n < 150; n++) {
      try {
        port = Number((await fs.readFile(path.join(profile, 'DevToolsActivePort'), 'utf8')).split('\n')[0]);
        break;
      } catch (error) {
        if (error.code !== 'ENOENT') throw error;
        await sleep(100);
      }
    }
    assert.ok(port, 'isolated Chrome did not start');
    const pages = await (await fetch(`http://127.0.0.1:${port}/json`)).json();
    const page = pages.find((item) => item.type === 'page');
    assert.ok(page?.webSocketDebuggerUrl);
    socket = new WebSocket(page.webSocketDebuggerUrl);
    await new Promise((resolve, reject) => {
      socket.addEventListener('open', resolve, { once: true });
      socket.addEventListener('error', reject, { once: true });
    });
    let next = 0;
    const pending = new Map();
    socket.addEventListener('message', ({ data }) => {
      const message = JSON.parse(data),
        callback = pending.get(message.id);
      if (callback) {
        pending.delete(message.id);
        message.error ? callback.reject(new Error('Chrome command failed')) : callback.resolve(message.result);
      }
    });
    const command = (method, params = {}) =>
      new Promise((resolve, reject) => {
        const id = ++next;
        pending.set(id, { resolve, reject });
        socket.send(JSON.stringify({ id, method, params }));
      });
    const evaluate = async (expression) => {
      const result = await command('Runtime.evaluate', {
        expression,
        returnByValue: true,
        awaitPromise: true,
        userGesture: true
      });
      if (result.exceptionDetails) throw new Error('Chrome evaluation failed');
      return result.result.value;
    };
    const waitFor = async (expression) => {
      for (let n = 0; n < 300; n++) {
        try {
          if (await evaluate(expression)) return;
        } catch (error) {
          if (error.message !== 'Chrome command failed') throw error;
        }
        await sleep(50);
      }
      throw new Error('Chrome did not reach the expected recovery state');
    };
    await command('Page.enable');
    await command('Page.addScriptToEvaluateOnNewDocument', {
      source: `
      window.restoreCalls = 0; const fetchOriginal = window.fetch;
      window.fetch = function(route, options) {
        if (new URL(typeof route === 'string' ? route : route.url, location.href).pathname === '/api/media/missing/restore') window.restoreCalls++;
        return fetchOriginal.apply(this, arguments);
      };`
    });
    await openFixture(command, evaluate, setup);
    const root = existing ? '#rust-media-recovery' : '#media-recovery';
    if (existing) {
      await waitFor("!!document.querySelector('#rust-media-audit')");
      await evaluate("document.querySelector('#rust-media-audit').open = true");
    }
    await waitFor(
      `document.querySelector('${root} .missing-list') && !document.querySelector('${root} .missing-list').disabled`
    );
    await evaluate(`document.querySelector('${root} .missing-list').click()`);
    await waitFor(
      `document.querySelector('${root} .missing-rows code')?.textContent === ${JSON.stringify(setup.mediaId)}`
    );
    assert.match(
      await evaluate(`document.querySelector('${root} .missing-media [role=status]').textContent`),
      /旧記録には確認できなかった範囲/
    );
    const select = async (filename) => {
      const { root: documentRoot } = await command('DOM.getDocument');
      const { nodeId } = await command('DOM.querySelector', {
        nodeId: documentRoot.nodeId,
        selector: `${root} .missing-rows input`
      });
      assert.ok(nodeId);
      await command('DOM.setFileInputFiles', { nodeId, files: [filename] });
      await waitFor(`!document.querySelector('${root} .missing-rows button').disabled`);
    };
    const trigger = async (accept) => {
      if (existing) await evaluate(`window.confirm = () => ${accept}`);
      await evaluate(`document.querySelector('${root} .missing-rows button').click()`);
      if (!existing) {
        await waitFor("document.querySelector('#confirmation-dialog')?.open");
        await evaluate(`document.querySelector('#confirmation-${accept ? 'accept' : 'cancel'}').click()`);
      }
    };
    const target = path.join(setup.data, 'media', setup.mediaId);
    await select(good);
    await trigger(false);
    await waitFor(`!document.querySelector('${root} .missing-rows button').disabled`);
    assert.equal(await evaluate('window.restoreCalls'), 0);
    await assert.rejects(fs.stat(target), { code: 'ENOENT' });
    await select(wrong);
    await trigger(true);
    await waitFor(
      `document.querySelector('${root} .missing-media [role=status]').textContent.includes('復旧結果を確認できません')`
    );
    assert.equal(await evaluate('window.restoreCalls'), 1);
    await assert.rejects(fs.stat(target), { code: 'ENOENT' });
    await select(good);
    await trigger(true);
    await waitFor(
      `document.querySelector('${root} .missing-media [role=status]').textContent === '画像を復旧しました。'`
    );
    assert.equal(await evaluate('window.restoreCalls'), 2);
    assert.deepEqual(await fs.readFile(target), image);
    assert.deepEqual(await fs.readFile(good), image);
    assert.equal(await evaluate(`document.querySelector('${root} .missing-rows button').disabled`), true);
    console.log(`Legacy missing-image recovery passed in isolated ${existing ? 'existing' : 'development'} UI.`);
  } finally {
    socket?.close();
    await stop(chrome, false);
    await stop(fixture, true);
    await fs.rm(temporary, { recursive: true, force: true });
  }
}

await run(false);
await run(true);
