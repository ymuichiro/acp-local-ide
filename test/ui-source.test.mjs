import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
const html = readFileSync(new URL('../public/index.html', import.meta.url), 'utf8');
const css = readFileSync(new URL('../public/style.css', import.meta.url), 'utf8');
const js = readFileSync(new URL('../public/app.mjs', import.meta.url), 'utf8');

test('Flat no-gap UI, full-width transcript/composer and requested composer controls are present', () => {
  assert.match(css, /\.shell \{[^}]*gap: 0; padding: 0;/);
  assert.match(css, /\.panel \{[^}]*border-radius: 0;/);
  assert.match(css, /\.messages \{[^}]*width: 100%; max-width: none;/);
  assert.match(css, /\.composer \{[^}]*width: 100%; max-width: none;/);
  assert.match(css, /\.message\.user \.message-body \{[^}]*border-radius: 8px;/);
  assert.doesNotMatch(html, /composer-hint/);
  assert.match(js, /composerKeyAction\(event, !\$\('commands'\)\.hidden\)/);
  assert.doesNotMatch(html, /id="(?:command-button|session-menu)"/);
  assert.doesNotMatch(js, /el\('button', 'session-more'\)/);
  assert.match(html, /id="attachment-input" type="file"/);
  assert.match(js, /addEventListener\(\s*'paste'/);
});

test('Usage is compact in the chat header and the diff inspector has no usage tab', () => {
  assert.match(html, /id="usage-aic-mini"/);
  assert.match(html, /id="usage-context-mini"/);
  assert.match(html, /id="usage-popover"[^>]*hidden/);
  assert.match(html, /id="yolo-badge"/);
  const inspector = html.split('<aside id="inspector"')[1].split('</aside>')[0];
  assert.doesNotMatch(inspector, /usage-panel|usage-tab/);
  assert.match(inspector, /id="diff-panel"/);
  assert.match(js, /closeUsagePopover/);
  assert.match(css, /\.usage-strip/);
});

test('Handoff palette, floating regions, neutral opaque work surfaces and reduced motion are present', () => {
  assert.match(html, /id="rail"/);
  for (const id of ['sidebar', 'notification-menu', 'usage-popover'])
    assert.match(html, new RegExp(`id="${id}"[^>]*hidden inert`));
  assert.match(html, /<dialog id="palette"/);
  assert.match(css, /color-scheme: light dark/);
  assert.match(css, /\.glass \{ background:/);
  assert.match(css, /@supports .*backdrop-filter/);
  assert.match(css, /\.glass, \.commands \{[^}]*backdrop-filter: var\(--glass-filter\)/s);
  assert.match(css, /prefers-reduced-motion: reduce/);
  assert.match(js, /openNotification/);
  assert.match(js, /palette\.showModal|panel\.showModal/);
});

test('Composer symmetric padding and immediate session loading feedback are present', () => {
  assert.match(css, /\.composer-area \{[^}]*padding: 12px;/);
  assert.match(css, /#prompt \{[^}]*padding: 12px;/);
  assert.match(css, /\.composer-area \{ padding: 8px; \}/);
  assert.match(html, /id="session-loading"[^>]*role="status"[^>]*hidden/);
  assert.match(js, /function showSessionLoading\(/);
  assert.match(js, /const loading = showSessionLoading\(\);/);
  assert.match(js, /finally\s*\{\s*hideSessionLoading\(loading\);/);
});

test('New chat, workspace and export dialogs are named by their existing localized headings', () => {
  for (const [dialogId, headingId, translationKey] of [
    ['new-dialog', 'new-dialog-title', 'newChat'],
    ['workspace-dialog', 'workspace-dialog-title', 'addWorkspace'],
    ['export-dialog', 'export-dialog-title', 'exportLogs']
  ]) {
    const dialog = html.match(new RegExp(`<dialog\\b[^>]*\\sid="${dialogId}"[^>]*>[\\s\\S]*?</dialog>`))?.[0] ?? '';
    assert.match(dialog, new RegExp(`^<dialog\\b[^>]*\\saria-labelledby="${headingId}"`));
    assert.match(dialog, new RegExp(`<h2\\b[^>]*\\sid="${headingId}"[^>]*\\sdata-t="${translationKey}"[^>]*>`));
    assert.equal([...html.matchAll(new RegExp(`\\sid="${headingId}"`, 'g'))].length, 1);
  }
});

test('Stop and conversation search use Japanese accessible names', () => {
  assert.match(html, /<button[^>]*\sid="stop"[^>]*\stitle="停止"[^>]*\saria-label="停止"/);
  assert.match(html, /<input[^>]*\sid="search"[^>]*\saria-label="会話を検索"/);
});
