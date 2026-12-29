import { sessionIdentity } from './activity.mjs';
import { fileReferenceLabels, gitFilePresentation } from './model.mjs';

// A review owns its requests and rendered rows. Session changes invalidate all of them.
export function createGitReview({ context, activeTarget, api, $, el, document, guard, noSession, noChanges }) {
  let diffRequest = 0;
  let untrackedRequest = 0;
  let diffController;
  let currentDiff = '';
  let diffFiles = [];

  function invalidateDiff() {
    diffRequest++;
    untrackedRequest++;
    diffController?.abort();
    currentDiff = '';
    diffFiles = [];
    $('diff-output').replaceChildren();
    $('diff-output').hidden = true;
    $('diff-note').textContent = '';
    $('copy-diff').disabled = true;
    $('changed-files-list').replaceChildren();
    $('changed-files-count').textContent = '';
    $('changed-files-section').hidden = true;
    $('untracked-list').replaceChildren();
    $('untracked-preview').textContent = '';
    $('untracked-section').hidden = true;
  }

  async function loadDiff() {
    invalidateDiff();
    const { active, workspaces, previewSession, composingNew } = context();
    if (composingNew || !active || previewSession) {
      $('diff-note').textContent = previewSession ? '\u5c65\u6b74\u3092\u95b2\u89a7\u4e2d' : noSession;
      return;
    }
    const request = diffRequest,
      target = activeTarget(active),
      identity = sessionIdentity(active);
    const cwd = active.cwd,
      workspace = workspaces.find((row) => row.path === cwd);
    const scope = $('diff-scope').value,
      base = scope === 'branch' ? $('diff-base').value : null;
    $('base-label').hidden = scope !== 'branch';
    $('git-refs').replaceChildren();
    if (!workspace) {
      $('diff-note').textContent = 'この会話の作業場所を確認できません。';
      return;
    }
    diffController = new AbortController();
    const signal = diffController.signal;
    const current = () => {
      const state = context();
      return (
        request === diffRequest &&
        !signal.aborted &&
        !state.previewSession &&
        !state.composingNew &&
        sessionIdentity(state.active) === identity &&
        state.active?.epoch === target.epoch &&
        state.active?.cwd === cwd &&
        state.workspaces.some((row) => row.id === workspace.id && row.path === cwd) &&
        $('diff-scope').value === scope &&
        (scope !== 'branch' || $('diff-base').value === base)
      );
    };
    const review = (selectedScope, path = null, oldPath = null, pinned = null) =>
      api(
        '/api/git/review',
        {
          target,
          workspaceId: workspace.id,
          scope: selectedScope,
          base: selectedScope === 'branch' ? (pinned?.baseCommit ?? base) : null,
          path,
          oldPath,
          expectedHead: selectedScope === 'branch' ? (pinned?.headCommit ?? null) : null
        },
        { signal }
      );
    $('diff-note').textContent = '差分を確認中…';
    let list;
    try {
      list = await review(scope);
    } catch (error) {
      if (!current() || error.name === 'AbortError') return;
      $('diff-note').textContent = `差分一覧を取得できません: ${error.message}`;
      return;
    }
    if (!current()) return;
    if (
      !list ||
      !Array.isArray(list.files) ||
      typeof list.incomplete !== 'boolean' ||
      (scope === 'branch' && !list.reason && (!list.baseCommit || !list.headCommit))
    ) {
      $('diff-note').textContent = '差分一覧を確認できません。';
      return;
    }
    if (list.reason) {
      $('diff-note').textContent = list.reason;
      return;
    }
    const notes = scope === 'branch' ? [`比較元 ${list.baseCommit} / HEAD ${list.headCommit}`] : [];
    if (list.incomplete) notes.push('一覧の一部を表示できません。');
    const entries = list.files
      .map((file) => ({ file, presentation: gitFilePresentation(file) }))
      .filter(({ presentation }) => presentation);
    $('changed-files-count').textContent = `${entries.length} 件${list.incomplete ? '（一部未確認）' : ''}`;
    $('changed-files-section').hidden = !entries.length;
    const fileRows = document.createDocumentFragment();
    for (const entry of entries) {
      const { presentation } = entry;
      const button = el('button', 'changed-file');
      button.type = 'button';
      button.disabled = true;
      const detail = el('span', 'changed-file-unavailable', '差分を確認中…');
      button.append(
        el('span', `change-status change-${presentation.kind}`, presentation.status),
        el('span', 'changed-file-path', presentation.path),
        detail
      );
      entry.button = button;
      entry.detail = detail;
      fileRows.append(button);
    }
    $('changed-files-list').replaceChildren(fileRows);
    const entriesByFile = new Map(entries.map((entry) => [entry.file, entry]));
    const markUnavailable = (entry) => {
      if (entry) entry.detail.textContent = '差分を表示できません';
    };
    const showFileDiff = ({ file, presentation, text }) => {
      const entry = entriesByFile.get(file);
      const fragment = document.createDocumentFragment();
      const header = el('div', 'diff-line file');
      header.append(
        el('span', `change-status change-${presentation.kind}`, presentation.status),
        document.createTextNode(` ${presentation.path}`)
      );
      fragment.append(header);
      for (const line of text.split('\n')) {
        const kind = line.startsWith('@@')
          ? 'hunk'
          : line.startsWith('+')
            ? 'add'
            : line.startsWith('-')
              ? 'remove'
              : '';
        fragment.append(el('div', `diff-line ${kind}`, line));
      }
      $('diff-output').append(fragment);
      $('diff-output').hidden = false;
      diffFiles.push({ name: file.path, node: header });
      if (entry) {
        entry.button.disabled = false;
        entry.detail.remove();
        entry.button.addEventListener('click', () => {
          if (current() && header.isConnected) header.scrollIntoView({ block: 'start' });
        });
      }
    };
    const chunks = [];
    let size = 0,
      lines = 0,
      omitted = 0;
    for (const [index, file] of list.files.entries()) {
      if (!current()) return;
      if (index >= 50 || size >= 2 * 1024 * 1024) {
        omitted += list.files.length - index;
        break;
      }
      const presentation = gitFilePresentation(file);
      if (!presentation) {
        omitted++;
        continue;
      }
      try {
        const part = await review(scope, file.path, file.oldPath, list);
        if (!current()) return;
        if (typeof part.text !== 'string' || part.incomplete || part.reason) {
          omitted++;
          markUnavailable(entriesByFile.get(file));
          notes.push(`${presentation.path}: ${part.reason || '内容を表示できません。'}`);
          continue;
        }
        const bytes = new TextEncoder().encode(part.text).length;
        const lineCount = part.text.split('\n').length;
        if (size + bytes > 2 * 1024 * 1024 || lines + lineCount > 20000) {
          omitted++;
          markUnavailable(entriesByFile.get(file));
          continue;
        }
        size += bytes;
        lines += lineCount;
        const chunk = { file, presentation, text: part.text };
        chunks.push(chunk);
        showFileDiff(chunk);
      } catch (error) {
        if (!current() || error.name === 'AbortError') return;
        omitted++;
        markUnavailable(entriesByFile.get(file));
        notes.push(`${presentation.path}: ${error.message}`);
      }
    }
    if (!current()) return;
    for (const entry of entries) if (entry.button.disabled) markUnavailable(entry);
    if (omitted) notes.push(`${omitted} 件の差分を表示できません（件数・サイズ制限を含む）。`);
    currentDiff = chunks
      .map(({ file, text }) => `--- ${file.oldPath ? `${file.oldPath} → ` : ''}${file.path} ---\n${text}`)
      .join('\n');
    $('copy-diff').disabled = !currentDiff;
    if (!list.files.length && !list.incomplete) notes.unshift(noChanges);
    $('diff-note').textContent = notes.join(' ');
    let untracked;
    try {
      untracked = await review('untracked');
    } catch (error) {
      if (!current() || error.name === 'AbortError') return;
      $('diff-note').textContent += ` 未追跡ファイルを取得できません: ${error.message}`;
      return;
    }
    if (!current()) return;
    if (!Array.isArray(untracked?.files) || typeof untracked.incomplete !== 'boolean') {
      $('diff-note').textContent += ' 未追跡ファイル一覧を確認できません。';
      return;
    }
    if (untracked.reason) {
      $('diff-note').textContent += ` ${untracked.reason}`;
      return;
    }
    if (untracked.incomplete) $('diff-note').textContent += ' 未追跡ファイル一覧の一部を表示できません。';
    $('untracked-section').hidden = !untracked.files.length;
    for (const file of untracked.files) {
      if (typeof file?.path !== 'string' || !file.path) {
        $('diff-note').textContent += ' 不正な未追跡ファイルを省略しました。';
        continue;
      }
      const button = el('button', 'untracked-file', fileReferenceLabels([{ path: file.path }])[0]);
      button.addEventListener(
        'click',
        guard(async () => {
          const fileRequest = ++untrackedRequest;
          $('untracked-preview').textContent = '読み込み中…';
          try {
            const selected = await review('untracked', file.path);
            if (!current() || fileRequest !== untrackedRequest) return;
            $('untracked-preview').textContent =
              selected.reason ?? (typeof selected.text === 'string' ? selected.text : '内容を表示できません。');
          } catch (error) {
            if (!current() || fileRequest !== untrackedRequest || error.name === 'AbortError') return;
            $('untracked-preview').textContent = `内容を表示できません: ${error.message}`;
          }
        })
      );
      $('untracked-list').append(button);
      diffFiles.push({ name: file.path, untracked: true, node: button });
    }
  }

  return {
    load: loadDiff,
    invalidate: invalidateDiff,
    get files() {
      return diffFiles;
    },
    get text() {
      return currentDiff;
    }
  };
}
