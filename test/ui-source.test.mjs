import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { filterButtonProps, iconPaths } from '../public/vendor/notelligent-ui/notelligent-ui.mjs';
import vm from 'node:vm';
const html = readFileSync(new URL('../public/index.html', import.meta.url), 'utf8');
const css = readFileSync(new URL('../public/style.css', import.meta.url), 'utf8');
const js = readFileSync(new URL('../public/app.mjs', import.meta.url), 'utf8');

test('Flat no-gap UI, centered transcript and composer and requested composer controls are present', () => {
  assert.match(css, /\.shell \{[^}]*gap: 0; padding: 0;/);
  assert.match(css, /\.panel \{[^}]*border-radius: 0;/);
  assert.match(css, /\.messages \{[^}]*width: 100%; max-width: 840px; margin: 0 auto;/);
  assert.match(css, /\.composer \{[^}]*width: 100%; max-width: 840px; margin-inline: auto;/);
  const userBody = css.match(/\.message\.user \.message-body \{([^}]*)\}/)?.[1];
  assert.ok(userBody);
  assert.match(userBody, /max-width: 80%; margin-inline-start: auto;/);
  assert.match(userBody, /background: var\(--surface-raised\)/);
  assert.doesNotMatch(userBody, /border:|box-shadow/);
  const assistantBody = css.match(/\.message\.assistant \.message-body \{([^}]*)\}/)?.[1];
  assert.ok(assistantBody);
  assert.doesNotMatch(assistantBody, /background|border|box-shadow|padding-left/);
  assert.doesNotMatch(html, /composer-hint/);
  assert.match(js, /composerKeyAction\(event, !\$\('commands'\)\.hidden, sendShortcut\.value\)/);
  assert.doesNotMatch(html, /id="(?:command-button|session-menu)"/);
  assert.doesNotMatch(js, /el\('button', 'session-more'\)/);
  assert.match(html, /id="attachment-input" type="file"/);
  assert.match(js, /addEventListener\(\s*'paste'/);
});

test('Conversation metadata is accessible and copy remains available with mouse, keyboard and touch', () => {
  const render = js.slice(js.indexOf('function makeMessage('), js.indexOf('function updateMessage('));
  assert.match(render, /el\('header', 'sr-only'\)/);
  assert.match(render, /head\.append\(el\('span', '', author\), ' ', el\('time', '', date\(item.at, true\)\)\)/);
  assert.doesNotMatch(render, /avatar/);
  assert.match(
    css,
    /@media \(hover: hover\) and \(pointer: fine\) \{\s*\.message:not\(:hover, :focus-within\) \.copy-button \{ opacity: 0;/
  );
  assert.match(
    css,
    /@media \(any-pointer: coarse\) \{\s*\.message:not\(:hover, :focus-within\) \.copy-button \{ opacity: 1;/
  );
});

test('A single header combines the conversation and workspace with on-demand usage details', () => {
  const header = html.match(/<header id="app-header"[^>]*>([\s\S]*?)<\/header>/)?.[1] ?? '';
  for (const id of [
    'session-title',
    'workspace-name',
    'usage-toggle',
    'palette-toggle',
    'notification-bell',
    'yolo-badge'
  ])
    assert.match(header, new RegExp('id="' + id + '"'));
  assert.doesNotMatch(html, /class="(?:topbar|app-brand|branch-tag)"|id="usage-(?:context|aic)-mini"/);
  assert.match(header, /id="usage-toggle"[^>]*aria-controls="usage-popover"/);
  assert.match(
    html,
    /id="usage-popover"[^>]*hidden[\s\S]*?id="export-current"[\s\S]*?id="aic-value"[\s\S]*?id="context-value"/
  );
  const inspector = html.split('<aside id="inspector"')[1].split('</aside>')[0];
  assert.doesNotMatch(inspector, /usage-panel|usage-tab/);
  assert.match(inspector, /id="diff-panel"/);
  assert.match(js, /closeUsagePopover/);
});

test('History separates the searchable title list from management and saved previews', () => {
  const sidebar = html.match(/<aside id="sidebar"[^>]*>([\s\S]*?)<\/aside>/)?.[1] ?? '';
  assert.match(sidebar, /id="history-heading"[\s\S]*id="sidebar-close"[\s\S]*id="search"[\s\S]*id="history"/);
  assert.doesNotMatch(sidebar, /<select|<details|type="checkbox"|sidebar-bottom|sidebar-toolbar/);
  const tools = html.match(/<dialog id="history-tools-dialog"[^>]*>[\s\S]*?<\/dialog>/)?.[0] ?? '';
  for (const id of ['refresh-sessions', 'add-workspace', 'all-logs', 'connect'])
    assert.match(tools, new RegExp('id="' + id + '"'));
  assert.match(html, /<dialog[^>]*id="manage-dialog"[^>]*>[\s\S]*?id="manage-preview"/);
  const render = js.slice(js.indexOf('async function renderHistory('), js.indexOf('async function searchRustHistory('));
  assert.match(render, /'session-name'/);
  assert.match(render, /'aria-description'/);
  assert.match(render, /session-manage-trigger/);
  assert.doesNotMatch(render, /session-date|session-status|history-group|branch-heading|rust-preview-history|snippet/);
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
  assert.match(js, /openNativeDialog\(panel, \{ trigger: null \}\)/);
});

test('Composer symmetric padding and immediate session loading feedback are present', () => {
  assert.match(css, /\.composer-area \{[^}]*padding: 12px;/);
  assert.match(
    html,
    /id="attach-image"[\s\S]*?<textarea id="prompt" rows="1"[\s\S]*?id="import-goal"[\s\S]*?id="send"/
  );
  assert.match(css, /#prompt \{[^}]*min-height: 32px;[^}]*field-sizing: content;/);
  assert.match(css, /\.composer-row \{[^}]*padding: 5px;/);
  assert.match(css, /\.composer:has\(#prompt:focus\)/);
  assert.doesNotMatch(css, /\.composer:focus-within/);
  assert.doesNotMatch(js, /Math\.max\(3, \$\('prompt'\)\.value/);
  assert.match(css, /\.composer-area \{ padding: 8px; \}/);
  assert.match(html, /id="session-loading"[^>]*role="status"[^>]*hidden/);
  assert.match(js, /function showSessionLoading\(/);
  assert.match(js, /const loading = showSessionLoading\(\);/);
  assert.match(js, /finally\s*\{\s*hideSessionLoading\(loading\);/);
});

test('New chat starts inline with a folder picker', () => {
  assert.doesNotMatch(html, /id="(?:welcome-new|new-dialog|new-form|new-cwd)"/);
  assert.match(html, /id="workspace-trigger"[^>]+popovertarget="workspace-menu"/);
  assert.match(html, /id="rail-workspace"[^>]+hidden/);
  assert.match(js, /const hideRailWorkspace = !online \|\| !trigger\.disabled;/);
  assert.match(html, /id="workspace-menu"[^>]*popover="auto"[\s\S]*?id="workspace-list"[\s\S]*?id="workspace-open"/);
});
test('Workspace and export dialogs are named by their existing localized headings', () => {
  for (const [dialogId, headingId, translationKey] of [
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

test('Local login names the product and retains labeled credentials, error feedback and submit', () => {
  const dialog = html.match(/<dialog id="login-dialog"[^>]*>[\s\S]*?<\/dialog>/)?.[0] ?? '';
  assert.match(dialog, /^<dialog[^>]*aria-labelledby="login-title"/);
  assert.match(dialog, /<h2 id="login-title">ACP Local IDE<span class="sr-only">\s+ログイン<\/span><\/h2>/);
  assert.match(dialog, /<form id="login-form" method="post" action="\/api\/auth\/login">/);
  assert.match(dialog, /<label for="login-id">ID<\/label>\s*<input id="login-id"[^>]*autocomplete="username"/);
  assert.match(dialog, /<label for="login-password">パスワード<\/label>\s*<input id="login-password" type="password"/);
  assert.match(dialog, /id="login-error" role="alert"/);
  assert.match(dialog, /<button id="login-submit" type="submit"[^>]*>ログイン<\/button>/);
});

test('Custom work surfaces use the neutral macOS palette with no decorative gradients', () => {
  for (const declaration of [
    '--paper: light-dark(#fafafa, #121212)',
    '--surface: var(--paper)',
    '--surface-raised: light-dark(#f1f1f1, #1b1b1b)',
    '--selected: light-dark(#e7e7e7, #272727)',
    '--ink: light-dark(#171717, #f2f2f2)',
    '--muted: light-dark(#626262, #a5a5a5)'
  ])
    assert.ok(css.includes(declaration), declaration);
  assert.doesNotMatch(css, /gradient\(/);
  for (const [, name] of css.matchAll(/var\((--[\w-]+)\)/g)) assert.ok(css.includes(name + ':'), name);
});

test('Only floating surfaces blur, while accessibility overrides restore opaque material', () => {
  const layers = [...css.matchAll(/([^{}]+)\{[^{}]*backdrop-filter:\s*var\(--glass-filter\)/g)];
  assert.deepEqual(
    layers.map((match) => match[1].trim()),
    ['.glass, .commands', 'select::picker(select)']
  );
  assert.doesNotMatch(css, /::backdrop\s*\{[^}]*backdrop-filter/);
  assert.match(css, /--glass-filter: blur\(9px\)/);
  for (const rule of [
    /:root\[data-reduce-transparency\], :root\[data-increase-contrast\] \{([^}]*)\}/,
    /@media \(prefers-reduced-transparency: reduce\), \(prefers-contrast: more\) \{\s*:root \{([^}]*)\}/
  ]) {
    const overrides = css.match(rule)?.[1] ?? '';
    assert.match(overrides, /--glass-fill: var\(--glass-surface\);/);
    assert.match(overrides, /--dialog-fill: var\(--glass-surface\);/);
    assert.match(overrides, /--glass-filter: none;/);
  }
});

test('both views limit workspace file access to chat references and retain Git review', () => {
  const development = readFileSync(new URL('../dev-web/app.mjs', import.meta.url), 'utf8');
  const gitReview = readFileSync(new URL('../public/git-review.mjs', import.meta.url), 'utf8');
  assert.match(js, /import.*createGitReview.*git-review\.mjs/);
  for (const source of [js + gitReview, development]) {
    const routes = [...new Set(source.match(/\/api\/(?:files|drafts)\/[a-z/]+/g))].sort();
    assert.deepEqual(routes, ['/api/files/read', '/api/files/search', '/api/files/search/cancel']);
    assert.match(source, /\/api\/git\/review/);
  }
});

test('Secondary dialog controls disclose details while permission and diagnostic choices stay reachable', () => {
  const details = (id) => html.match(new RegExp('<details id="' + id + '"[^>]*>([\\s\\S]*?)</details>'))?.[1] ?? '';
  assert.match(html, /id="new-settings"[^>]+popovertarget="new-options"/);
  assert.match(html, /id="new-options"[^>]*popover="auto"[\s\S]*?id="new-context"/);
  assert.match(js, /rust-request-yolo/);
  assert.match(details('manage-details'), /id="session-identity"[\s\S]*id="delete-session"/);
  assert.doesNotMatch(details('manage-details'), /id="(?:archive-session|manage-preview|manage-saved-replays)"/);
  assert.match(html, /<label[^>]*hidden>\s*<input id="export-cli"[^>]*disabled/);
  assert.match(html, /id="workspace-path"[^>]*required[\s\S]*id="workspace-picker"[^>]*aria-label=/);
  assert.match(html, /id="open-diagnostics"[\s\S]*id="diagnostics-dialog"[\s\S]*id="save-diagnostics"/);
});

test('Usage and Git details leave primary values, warnings and the diff outside disclosures', () => {
  const usage = html.split('id="usage-panel"')[1].split('</section>')[0];
  assert.match(
    usage,
    /id="context-value"[\s\S]*<details[^>]*>[\s\S]*id="aic-source"[\s\S]*id="context-detail"[\s\S]*id="metrics-raw"[\s\S]*<\/details>/
  );
  const diff = html.split('id="diff-panel"')[1].split('</section>')[0];
  assert.match(
    diff,
    /id="diff-note"[\s\S]*<details id="changed-files-section"(?![^>]*\bopen\b)[^>]*>[\s\S]*id="changed-files-list"[\s\S]*?<\/details>\s*<div id="diff-output"/
  );
});

test('Rail and list selections use one fill, retaining focus and forced color cues', () => {
  assert.doesNotMatch(css, /\.rail [^{}]*::before|#notification-bell[^{}]*::after/);
  for (const selector of [
    '.rail .icon[aria-expanded="true"]',
    '.session-entry:has(.session-row.active)',
    '.goal-row.selected',
    '.filter-tabs button[aria-pressed="true"]',
    '.command-item[aria-selected="true"]',
    '.config-category[aria-expanded="true"]'
  ]) {
    const rule = css.split(selector)[1]?.split('}')[0] ?? '';
    assert.match(rule, /background: var\(--selected\)/, selector);
    assert.doesNotMatch(rule, /outline:|font-weight:|border-color: var\(--line-strong\)/, selector);
  }
  assert.doesNotMatch(css, /\.config-choice\[aria-pressed="true"\][^{]*\{[^}]*background: var\(--selected\)/);
  assert.match(css, /:focus-visible \{ outline: 2px solid var\(--focus\)/);
  assert.match(css, /@media \(forced-colors: active\)[\s\S]*?Highlight/);
  assert.match(js, /\$\('notification-bell'\)\.setAttribute\('aria-description'/);
  assert.match(html, /id="notification-count"/);
});

test('the fixed Notelligent UI source is provided before application theme overrides', () => {
  const directory = new URL('../public/vendor/notelligent-ui/', import.meta.url);
  const checksums = readFileSync(new URL('SHA256SUMS', directory), 'utf8').trim().split('\n');
  assert.deepEqual(
    checksums.map((line) => line.split(/\s+/)[1]),
    ['notelligent-ui.css', 'notelligent-ui.mjs', 'notelligent-ui.d.mts']
  );
  for (const line of checksums) {
    const [expected, name] = line.split(/\s+/);
    assert.equal(
      createHash('sha256')
        .update(readFileSync(new URL(name, directory)))
        .digest('hex'),
      expected
    );
  }
  assert.match(html, /href="\/notelligent-ui\.css"[\s\S]*href="\/style\.css"/);
  assert.match(html, /id="send"[^>]*class="send nui-button nui-button--primary"/);
  assert.match(css, /--nui-action: var\(--action\)/);
  assert.match(css, /--nui-focus-color: var\(--focus\)/);
});

test('Git review initialization follows its guard dependency', () => {
  const guard = js.indexOf('const guard =');
  const review = js.indexOf('const gitReview = createGitReview(');
  assert.ok(guard >= 0 && review > guard);
});

// The shared rendering is opt-in at each native control, and button roles stay explicit.
test('shared icon controls have named supported icons and loading has a single announcement', () => {
  const buttons = [...html.matchAll(/<button\b[^>]*data-shared-icon="([^"]+)"[^>]*>/g)];
  assert.ok(buttons.length >= 18);
  for (const [tag, icon] of buttons) {
    assert.ok(iconPaths(icon).length);
    assert.match(tag, /aria-label="[^"]+"/);
    assert.match(tag, /nui-button--icon/);
  }
  assert.match(
    html,
    /id="session-loading"[^>]*role="status"[^>]*>[\s\S]*?<span class="nui-spinner" aria-hidden="true"><\/span>/
  );
});

test('both filter groups use native named buttons and synchronize pressed class and state', () => {
  for (const [id, kind, size] of [
    ['notification-filters', 'filter', 3],
    ['palette-filters', 'category', 4]
  ]) {
    const group = html.match(new RegExp(`<div id="${id}"[^>]*>[\\s\\S]*?<\\/div>`))?.[0];
    assert.ok(group);
    const buttons = [...group.matchAll(new RegExp(`<button[^>]*data-${kind}="[^"]+"[^>]*>`, 'g'))];
    assert.equal(buttons.length, size);
    for (const [tag] of buttons) {
      assert.match(tag, /type="button"/);
      assert.match(tag, /nui-filter-button/);
    }
    assert.equal(buttons.filter(([tag]) => tag.includes('aria-pressed="true"')).length, 1);
  }
  const source = js.slice(js.indexOf('function setFilterPressed('), js.indexOf('function updatePaletteCursor('));
  const setFilterPressed = vm.runInNewContext(`(${source})`, { filterButtonProps });
  for (const pressed of [true, false]) {
    const node = {
      disabled: true,
      attrs: {},
      setAttribute(key, value) {
        this.attrs[key] = value;
      }
    };
    setFilterPressed(node, pressed);
    assert.equal(node.type, 'button');
    assert.equal(node.disabled, true);
    assert.equal(node.attrs['aria-pressed'], String(pressed));
    assert.match(node.className, /nui-filter-button/);
  }
});
