import {
  openDialog,
  closeDialog,
  createButton,
  buttonProps,
  statusProps
} from './vendor/notelligent-ui/notelligent-ui.mjs';
import { createReplayViewer } from './replay-viewer.mjs';
import { fetchSavedReplay } from './history.mjs';

const MAX_BYTES = 65 * 1024 * 1024;
const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
let libraryNumber = 0;
let confirmationNumber = 0;
const saveWarning =
  '今回の再開で受け取ったエージェントの通知を SQLite に保存します。会話本文、画像、コードやツール出力などを含み、SQLite は自動的には暗号化されません。ローカル会話履歴とは別に保持し、自動で統合・送信しません。会話あたり 16 件、全体で 4096 件・512 MiB が上限です。続けますか？';

export function createReplayConfirmation({ document }) {
  const make = (tag, text = '') => {
    const node = document.createElement(tag);
    node.textContent = text;
    return node;
  };
  const dialog = make('dialog');
  dialog.className = 'glass form-dialog nui-dialog';
  const title = make('h2', '操作の確認');
  title.id = `replay-confirmation-title-${++confirmationNumber}`;
  dialog.setAttribute('aria-labelledby', title.id);
  const message = make('p');
  const cancel = createButton(document, 'キャンセル', { variant: 'quiet', className: 'subtle' });
  const accept = createButton(document, '続ける', { variant: 'primary', className: 'primary' });
  dialog.append(title, message, cancel, accept);
  document.body.append(dialog);
  let pending = null;
  cancel.addEventListener('click', () => closeDialog(dialog, 'cancel'));
  accept.addEventListener('click', () => closeDialog(dialog, 'accept'));
  dialog.addEventListener('close', () => {
    const resolve = pending;
    pending = null;
    if (resolve) resolve(dialog.returnValue === 'accept');
  });
  return {
    dialog,
    ask(text) {
      if (pending || dialog.open) return Promise.resolve(false);
      message.textContent = text;
      return new Promise((resolve, reject) => {
        pending = resolve;
        try {
          openDialog(dialog, { initialFocus: cancel });
        } catch (error) {
          pending = null;
          reject(error);
        }
      });
    }
  };
}

export function validateSavedReplays(value) {
  if (!value || !Array.isArray(value.snapshots) || value.snapshots.length > 16)
    throw new Error('保存した再生の一覧を確認できません。');
  const ids = new Set();
  return value.snapshots.map((item) => {
    if (
      !item ||
      typeof item.id !== 'string' ||
      !uuid.test(item.id) ||
      ids.has(item.id) ||
      typeof item.capturedAt !== 'string' ||
      item.capturedAt.length > 64 ||
      !Number.isFinite(Date.parse(item.capturedAt)) ||
      !Number.isSafeInteger(item.entryCount) ||
      item.entryCount < 1 ||
      item.entryCount > 8192 ||
      !Number.isSafeInteger(item.byteCount) ||
      item.byteCount < 1 ||
      item.byteCount > MAX_BYTES
    ) {
      throw new Error('保存した再生の一覧を確認できません。');
    }
    ids.add(item.id);
    return { id: item.id, capturedAt: item.capturedAt, entryCount: item.entryCount, byteCount: item.byteCount };
  });
}

export async function saveReplayCapture({ request, target, credential, current, confirm }) {
  if (!current()) throw new Error('会話または認証が変わりました。');
  if (!(await confirm(saveWarning))) return { cancelled: true };
  if (!current()) throw new Error('会話または認証が変わったため保存を中止しました。');
  let result;
  try {
    result = await request('/api/history/save-agent-replay', { target }, credential);
  } catch (error) {
    if (error?.status === 409 && error.details?.kind === 'replay_snapshot_limit') {
      throw new Error('保存した再生が上限に達しています。保存済みの再生を確認し、不要なものを削除してください。');
    }
    throw new Error(
      '保存結果を確認できません。自動再試行していません。元の会話の「保存した再生」一覧を確認してください。'
    );
  }
  try {
    const [snapshot] = validateSavedReplays({ snapshots: [result?.snapshot] });
    if (typeof result.alreadySaved !== 'boolean') throw new Error();
    if (!current()) throw new Error();
    return { cancelled: false, alreadySaved: result.alreadySaved, snapshot };
  } catch {
    throw new Error('保存結果を確認できません。元の会話の「保存した再生」一覧を確認してください。');
  }
}

// Review before writing. The server repeats the complete prefix check within
// the write transaction; a lost response is never retried automatically.
export async function recoverReplaySuffix({ request, target, credential, current, confirm }) {
  if (!current()) throw new Error('会話または認証が変わりました。');
  const plan = await request('/api/history/plan-replay-recovery', { target }, credential);
  if (!current()) throw new Error('会話または認証が変わったため復旧を中止しました。');
  if (
    !plan ||
    !Number.isSafeInteger(plan.matched) ||
    plan.matched < 1 ||
    !Number.isSafeInteger(plan.remaining) ||
    plan.remaining < 0 ||
    plan.matched + plan.remaining > 8192 ||
    typeof plan.digest !== 'string' ||
    !/^[a-f0-9]{64}$/.test(plan.digest)
  )
    throw new Error('復旧対象を確認できませんでした。');
  if (plan.remaining === 0) return { added: 0, cancelled: false };
  const accepted = await confirm(
    `ローカルに保存した再生通知 ${plan.matched} 件が、今回の再生の先頭と一致しました。続く ${plan.remaining} 件をこの会話のローカル履歴へ追加します。既存の記録は残り、エージェントに再送しません。今回の再生にエージェント側の全履歴が含まれるとは限りません。続けますか？`
  );
  if (!accepted) return { added: 0, cancelled: true };
  if (!current()) throw new Error('会話または認証が変わったため復旧を中止しました。');
  let result;
  try {
    result = await request('/api/history/recover-replay-suffix', { target, plan }, credential);
  } catch (error) {
    if (error?.status === 409 && error.details?.kind === 'replay_recovery_conflict') {
      throw new Error('会話または履歴が変わったため追加しませんでした。一覧を確認してください。');
    }
    throw new Error('復旧結果を確認できません。自動再試行せず、元の会話の履歴を確認してください。');
  }
  if (!current() || result?.added !== plan.remaining) {
    throw new Error('復旧結果を確認できません。自動再試行せず、元の会話の履歴を確認してください。');
  }
  return { added: result.added, cancelled: false };
}

export function createReplayLibrary({ document, request, confirm, download = defaultDownload }) {
  const make = (tag, text = '') => {
    const node = document.createElement(tag);
    node.textContent = text;
    return node;
  };
  const dialog = make('dialog');
  dialog.className = 'replay-viewer glass form-dialog nui-dialog';
  const title = make('h2', '保存したエージェント再生');
  title.id = `replay-library-title-${++libraryNumber}`;
  dialog.setAttribute('aria-labelledby', title.id);
  const session = make('p');
  session.id = `replay-library-session-${libraryNumber}`;
  session.className = 'muted replay-library-session';
  dialog.setAttribute('aria-describedby', session.id);
  const status = make('p');
  status.setAttribute('role', 'status');
  status.className = statusProps({ className: status.className || '' }).className;
  const entries = make('div');
  entries.className = 'replay-library-entries';
  const refresh = make('button', '一覧を更新');
  refresh.type = 'button';
  refresh.className = buttonProps({ variant: 'quiet', className: 'subtle' }).className;
  const close = make('button', '閉じる');
  close.type = 'button';
  close.className = buttonProps({ variant: 'quiet', className: 'subtle' }).className;
  const actions = make('div');
  actions.className = 'dialog-actions nui-dialog__actions';
  actions.append(refresh, close);
  dialog.append(title, session, status, entries, actions);
  document.body.append(dialog);
  let view = null,
    serial = 0;
  const viewer = createReplayViewer({
    document,
    titleText: '保存したエージェント再生',
    request: ({ target, start, credential, signal }) =>
      request(
        '/api/history/saved-replay-page',
        {
          rowId: target.rowId,
          agentProfileId: target.agentProfileId,
          agentSessionId: target.sessionId,
          snapshotId: target.snapshotId,
          start
        },
        credential,
        signal
      )
  });
  const active = (candidate, generation) =>
    view === candidate && serial === generation && dialog.open && candidate.current();
  const clear = () => {
    serial++;
    view?.controller?.abort();
    view = null;
    viewer.close();
    entries.replaceChildren();
    session.textContent = '';
    status.textContent = '';
  };
  const dismiss = () => {
    clear();
    closeDialog(dialog);
  };
  const setButtons = (candidate) => {
    refresh.disabled = candidate.busy;
    for (const button of candidate.buttons) button.disabled = candidate.busy || candidate.uncertain;
  };
  const targetFor = (candidate, snapshot) => ({ ...candidate.identity, snapshotId: snapshot.id });

  async function load(candidate) {
    if (candidate.busy || !candidate.current()) return;
    const generation = serial,
      controller = new AbortController();
    candidate.controller = controller;
    candidate.busy = true;
    setButtons(candidate);
    status.textContent = '読み込み中…';
    try {
      const result = await request(
        '/api/history/saved-replays',
        candidate.identity,
        candidate.credential,
        controller.signal
      );
      if (!active(candidate, generation)) return;
      candidate.snapshots = validateSavedReplays(result);
      candidate.uncertain = false;
      render(candidate);
      status.textContent = candidate.snapshots.length
        ? `${candidate.snapshots.length} 件の保存済み再生`
        : '保存した再生はありません。';
    } catch (error) {
      if (active(candidate, generation)) status.textContent = error?.message || '一覧を読み込めませんでした。';
    } finally {
      if (active(candidate, generation)) {
        candidate.controller = null;
        candidate.busy = false;
        setButtons(candidate);
      }
    }
  }

  async function remove(candidate, snapshot) {
    if (candidate.busy || candidate.uncertain || !candidate.current()) return;
    const generation = serial;
    candidate.busy = true;
    setButtons(candidate);
    try {
      const approved = await confirm(
        `${snapshot.capturedAt} に保存した再生（通知 ${snapshot.entryCount} 件、${snapshot.byteCount} バイト）をこのアプリの SQLite から削除します。会話本体やエージェント側の履歴、バックアップは削除しません。SQLite や OS のコピーの完全消去は保証されません。削除しますか？`
      );
      if (!approved || !active(candidate, generation)) return;
      let result;
      try {
        result = await request(
          '/api/history/delete-saved-replay',
          targetFor(candidate, snapshot),
          candidate.credential
        );
      } catch {
        candidate.uncertain = true;
        throw new Error('削除結果を確認できません。自動再試行せず、一覧を更新して確認してください。');
      }
      if (!active(candidate, generation)) return;
      if (result?.deleted !== true) {
        candidate.uncertain = true;
        throw new Error('削除結果を確認できません。一覧を更新して確認してください。');
      }
      candidate.snapshots = candidate.snapshots.filter((item) => item.id !== snapshot.id);
      render(candidate);
      status.textContent = '保存した再生を削除しました。バックアップは残っています。';
    } catch (error) {
      if (active(candidate, generation)) status.textContent = error?.message || '削除結果を確認できません。';
    } finally {
      if (active(candidate, generation)) {
        candidate.busy = false;
        setButtons(candidate);
      }
    }
  }

  async function exportSnapshot(candidate, snapshot) {
    if (candidate.busy || candidate.uncertain || !candidate.current()) return;
    const generation = serial;
    candidate.busy = true;
    setButtons(candidate);
    try {
      const approved = await confirm(
        '保存した再生を JSONL で書き出します。会話本文、画像、コード、ツール出力などの機密情報を含む場合があります。続けますか？'
      );
      if (!approved || !active(candidate, generation)) return;
      const current = () => active(candidate, generation);
      const blob = await fetchSavedReplay({
        credential: candidate.credential,
        identity: candidate.identity,
        snapshotId: snapshot.id,
        current
      });
      if (!current()) return;
      download(document, blob, 'acp-local-ide-saved-agent-replay.jsonl');
      status.textContent = '書き出しました。';
    } catch (error) {
      if (active(candidate, generation)) status.textContent = error?.message || '書き出せませんでした。';
    } finally {
      if (active(candidate, generation)) {
        candidate.busy = false;
        setButtons(candidate);
      }
    }
  }

  function render(candidate) {
    candidate.buttons = [];
    const nodes = candidate.snapshots.map((snapshot) => {
      const item = make('section');
      const info = make('p', `${snapshot.capturedAt} / 通知 ${snapshot.entryCount} 件 / ${snapshot.byteCount} バイト`);
      const show = make('button', '表示');
      show.type = 'button';
      show.className = buttonProps({ variant: 'quiet', className: 'subtle' }).className;
      show.addEventListener('click', () => {
        if (!candidate.busy && !candidate.uncertain && candidate.current())
          viewer.open({
            target: {
              ...candidate.identity,
              sessionId: candidate.identity.agentSessionId,
              epoch: 'saved',
              snapshotId: snapshot.id
            },
            credential: candidate.credential,
            current: () => active(candidate, serial) && candidate.snapshots.some((item) => item.id === snapshot.id)
          });
      });
      const save = make('button', 'JSONL に書き出す');
      save.type = 'button';
      save.className = buttonProps({ variant: 'quiet', className: 'subtle' }).className;
      save.addEventListener('click', () => {
        void exportSnapshot(candidate, snapshot);
      });
      const del = make('button', '削除');
      del.type = 'button';
      del.className = buttonProps({ variant: 'destructive', className: 'danger' }).className;
      del.addEventListener('click', () => {
        void remove(candidate, snapshot);
      });
      candidate.buttons.push(show, save, del);
      const itemActions = make('div');
      itemActions.className = 'replay-actions';
      itemActions.append(show, save, del);
      item.append(info, itemActions);
      return item;
    });
    entries.replaceChildren(...nodes);
  }
  refresh.addEventListener('click', () => {
    if (view) void load(view);
  });
  close.addEventListener('click', dismiss);
  dialog.addEventListener('close', () => {
    if (!dialog.open) clear();
  });
  return {
    dialog,
    open({ identity, credential, current, sessionTitle = '' }) {
      if (
        dialog.open ||
        typeof current !== 'function' ||
        !current() ||
        !credential ||
        !Number.isSafeInteger(identity?.rowId) ||
        identity.rowId <= 0 ||
        typeof identity.agentProfileId !== 'string' ||
        !identity.agentProfileId.trim() ||
        typeof identity.agentSessionId !== 'string' ||
        !identity.agentSessionId.trim()
      )
        return;
      clear();
      view = {
        identity: { ...identity },
        credential,
        current,
        busy: false,
        uncertain: false,
        snapshots: [],
        buttons: [],
        controller: null
      };
      session.textContent = sessionTitle;
      session.hidden = !sessionTitle;
      openDialog(dialog);
      close.focus();
      void load(view);
    },
    refresh() {
      if (view && !view.current()) dismiss();
      else viewer.refresh();
    },
    close: dismiss
  };
}

function defaultDownload(document, blob, filename) {
  const uri = URL.createObjectURL(blob),
    link = document.createElement('a');
  link.href = uri;
  link.download = filename;
  document.body.append(link);
  link.click();
  link.remove();
  setTimeout(() => URL.revokeObjectURL(uri), 10000);
}
