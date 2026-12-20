import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

const css = readFileSync(new URL('../public/style.css', import.meta.url), 'utf8');
const html = readFileSync(new URL('../public/index.html', import.meta.url), 'utf8');
const app = readFileSync(new URL('../public/app.mjs', import.meta.url), 'utf8');

test('single-choice pickers retain native fallback and share the accessible glass material', () => {
  const guard = '@supports (appearance: base-select) and selector(select::picker(select))';
  const [fallback, enhanced] = css.split(guard);
  assert.doesNotMatch(fallback, /appearance: base-select/);
  assert.match(enhanced, /select:not\(\[multiple\]\):not\(\[size\]\)::picker\(select\)\s*\{\s*appearance: base-select/);
  assert.match(enhanced, /select::picker\(select\)\s*\{[^}]*background: var\(--glass-surface\)/);
  assert.match(enhanced, /select::picker\(select\)\s*\{[^}]*background: var\(--dialog-fill\)/);
  assert.doesNotMatch(enhanced, /select option:checked\s*\{[^}]*(?:background: var\(--selected\)|font-weight: 600)/);
  assert.match(enhanced, /select option:not\(:checked\)::checkmark\s*\{[^}]*visibility: hidden/);
  assert.match(enhanced, /select option::checkmark/);
  assert.match(enhanced, /select option:focus-visible/);
});

test('configuration menus retain descriptions without browser tooltips covering choices', () => {
  assert.doesNotMatch(html, /<label class="config-control[^"]*"[^>]*title=|<select[^>]*title=/);
  const config = app.slice(
    app.indexOf('function updateRustConfigControls('),
    app.indexOf('function clearRustDiscovery(')
  );
  assert.doesNotMatch(config, /(?:node|control)\.title\s*=/);
  assert.match(config, /setAttribute\('aria-description', description\)/);
  assert.match(config, /setAttribute\('aria-describedby', 'model-note'\)/);
});

test('Escape leaves an open native picker in charge before dismissing a floating panel', () => {
  const handler = app.slice(app.indexOf("document.addEventListener('keydown'"));
  const guard = handler.indexOf("document.querySelector('select:open')");
  assert.ok(guard >= 0 && guard < handler.indexOf('closeFloating()'));
  assert.match(
    handler,
    /CSS\.supports\('selector\(select:open\)'\) && document\.querySelector\('select:open'\)\) return;/
  );
});

test('conversation settings retain one summary trigger and isolate the source controls', () => {
  const footer = html.match(/<footer class="composer-area">([\s\S]*?)<\/footer>/)?.[1] ?? '';
  const [composer, settings] = footer.split('<div class="config-bar">');
  assert.match(composer, /id="prompt"/);
  assert.doesNotMatch(composer, /class="config-control|id="config-toggle"/);
  assert.match(settings, /<button id="config-toggle"[^>]*aria-controls="config-panel"[^>]*><\/button>/);
  assert.match(settings, /id="config-panel"[^>]*role="dialog"[^>]*hidden inert/);
  assert.doesNotMatch(settings, /id="config-close"/);
  const sources = settings.match(/<div id="config-sources"([\s\S]*?)<\/div>/)?.[1] ?? '';
  assert.match(sources, /^[^>]*\bhidden\b/);
  for (const id of ['model-select', 'effort-select', 'context-select'])
    assert.match(sources, new RegExp('<select id="' + id + '"'));
  assert.match(app, /config: 'config-panel'/);
  assert.match(app, /config: 'config-toggle'/);
  assert.match(app, /select\.selectedOptions\[0\]\?\.textContent/);
});

test('the parent and child settings menus each own one glass surface', () => {
  const panel = html.match(/<section id="config-panel"[^>]*>/)?.[0] ?? '';
  assert.match(panel, /aria-label="会話の設定"/);
  assert.doesNotMatch(panel, /\bglass\b/);
  for (const id of ['config-categories', 'config-options']) {
    const tag = html.match(new RegExp('<[^>]+id="' + id + '"[^>]*>'))?.[0] ?? '';
    assert.match(tag, /class="[^"]*\bglass\b/);
  }
  assert.match(html, /<button id="config-back"/);
  assert.match(html, /<input id="config-search"[^>]*type="search"/);
  assert.match(html, /id="config-choices"/);
  assert.match(html, /id="config-empty"/);
});

test('settings preview is limited to idle mouse hover in a two-pane menu', () => {
  const hover = app.match(/function queueConfigHover\([\s\S]*?\n\}/)?.[0] ?? '';
  assert.match(app, /button\.addEventListener\('pointerenter', .*queueConfigHover/);
  assert.match(app, /button\.addEventListener\('pointerleave', cancelConfigHover\)/);
  assert.match(hover, /event\.pointerType !== 'mouse' \|\| event\.buttons/);
  assert.match(hover, /classList\.contains\('compact'\)/);
  assert.match(hover, /document\.activeElement === \$\('config-search'\) && \$\('config-search'\)\.value/);
  assert.match(hover, /showConfigCategory\(select, false\)/);
});
