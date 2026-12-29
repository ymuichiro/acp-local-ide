import { openDialog, closeDialog, buttonProps, statusProps } from './vendor/notelligent-ui/notelligent-ui.mjs';
// A bounded, read-only view of the current agent replay. It never reconciles
// or modifies the application's saved history.
const MAX_RECORDS = 8192,
  MAX_PAGE = 32,
  MAX_ARCHIVE_BYTES = 65 * 1024 * 1024;
const MAX_DISPLAY_CHARS = 65536;
let viewerNumber = 0;

export function validateReplayPage(page, target, start, expectedTotal = null) {
  const invalid = () => {
    throw new Error('再生履歴の対象または順序を確認できません。');
  };
  if (
    !target ||
    typeof target.sessionId !== 'string' ||
    !target.sessionId ||
    typeof target.epoch !== 'string' ||
    !target.epoch ||
    !Number.isSafeInteger(start) ||
    start < 0 ||
    !page ||
    typeof page !== 'object' ||
    Array.isArray(page) ||
    page.start !== start ||
    !Number.isSafeInteger(page.total) ||
    page.total < 0 ||
    page.total > MAX_RECORDS ||
    (expectedTotal !== null && page.total !== expectedTotal) ||
    start > page.total ||
    !Array.isArray(page.entries) ||
    page.entries.length > MAX_PAGE ||
    (start < page.total && !page.entries.length) ||
    start + page.entries.length > page.total
  )
    invalid();
  for (let offset = 0; offset < page.entries.length; offset++) {
    const entry = page.entries[offset];
    if (!entry || typeof entry !== 'object' || Array.isArray(entry) || entry.index !== start + offset) invalid();
    const hasParams = Object.hasOwn(entry, 'params'),
      hasOmission = Object.hasOwn(entry, 'omittedBytes');
    if (hasParams === hasOmission) invalid();
    if (
      hasParams &&
      (!entry.params ||
        typeof entry.params !== 'object' ||
        Array.isArray(entry.params) ||
        entry.params.sessionId !== target.sessionId ||
        !entry.params.update ||
        typeof entry.params.update !== 'object' ||
        Array.isArray(entry.params.update))
    )
      invalid();
    if (
      hasOmission &&
      (!Number.isSafeInteger(entry.omittedBytes) ||
        entry.omittedBytes <= 256 * 1024 ||
        entry.omittedBytes > MAX_ARCHIVE_BYTES)
    )
      invalid();
  }
  const after = start + page.entries.length;
  if (page.next !== (after < page.total ? after : null)) invalid();
  return page;
}

export function replayEntryText(entry) {
  if (entry.omittedBytes !== undefined)
    return {
      label: '大きな通知',
      text: `${entry.omittedBytes} バイトの通知は画面に表示していません。必要な場合は再生履歴を書き出して確認してください。`
    };
  const update = entry.params.update;
  const labels = {
    user_message_chunk: 'ユーザーのメッセージ断片',
    agent_message_chunk: 'エージェントのメッセージ断片',
    agent_thought_chunk: 'エージェントの思考断片',
    tool_call: 'ツール呼び出し',
    tool_call_update: 'ツール更新',
    plan: 'プラン'
  };
  const label =
    typeof update.sessionUpdate === 'string' && Object.hasOwn(labels, update.sessionUpdate)
      ? labels[update.sessionUpdate]
      : 'その他の通知';
  let text;
  if (
    ['user_message_chunk', 'agent_message_chunk', 'agent_thought_chunk'].includes(update.sessionUpdate) &&
    update.content?.type === 'text' &&
    typeof update.content.text === 'string'
  ) {
    text = update.content.text;
  } else {
    text = JSON.stringify(
      entry.params,
      function (key, value) {
        if (
          typeof value === 'string' &&
          ((key === 'data' && ['image', 'audio'].includes(this?.type)) || key === 'blob')
        ) {
          return `[バイナリは画面表示を省略: ${value.length} 文字]`;
        }
        return value;
      },
      2
    );
  }
  if (text.length > MAX_DISPLAY_CHARS)
    text = `${text.slice(0, MAX_DISPLAY_CHARS)}\n…画面表示を省略しました。再生履歴の書き出しで確認できます。`;
  return { label, text };
}

export function createReplayViewer({ document, request, titleText = 'エージェント側の再生履歴' }) {
  const make = (tag, className, text) => {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined) node.textContent = text;
    return node;
  };
  const dialog = make('dialog', 'replay-viewer glass form-dialog nui-dialog');
  const title = make('h2', '', titleText);
  title.id = `replay-viewer-title-${++viewerNumber}`;
  dialog.setAttribute('aria-labelledby', title.id);
  const status = make('p', 'muted');
  status.setAttribute('role', 'status');
  status.className = statusProps({ className: status.className || '' }).className;
  const records = make('div', 'replay-viewer-records');
  records.setAttribute('role', 'region');
  records.setAttribute('aria-label', 'エージェントからの再生通知');
  records.tabIndex = 0;
  const actions = make('div', 'replay-viewer-actions');
  const previous = make('button', 'subtle', '前の通知');
  previous.type = 'button';
  previous.className = buttonProps({ variant: 'quiet', className: 'subtle' }).className;
  const next = make('button', 'subtle', '次の通知');
  next.type = 'button';
  next.className = buttonProps({ variant: 'quiet', className: 'subtle' }).className;
  const latest = make('button', 'subtle', '最後の通知付近');
  latest.type = 'button';
  latest.className = buttonProps({ variant: 'quiet', className: 'subtle' }).className;
  const close = make('button', 'subtle', '閉じる');
  close.type = 'button';
  close.className = buttonProps({ variant: 'quiet', className: 'subtle' }).className;
  actions.append(previous, next, latest, close);
  dialog.append(title, status, records, actions);
  document.body.append(dialog);
  let view = null,
    serial = 0;

  const clear = () => {
    serial++;
    view?.controller?.abort();
    view = null;
    records.replaceChildren();
    status.textContent = '';
    previous.disabled = true;
    next.disabled = true;
    latest.disabled = true;
  };
  const dismiss = () => {
    clear();
    closeDialog(dialog);
  };
  const current = (candidate, generation) =>
    view === candidate && serial === generation && dialog.open && candidate.current();
  const buttons = () => {
    previous.disabled = !view || view.busy || view.position <= 0;
    next.disabled = !view || view.busy || view.page?.next == null;
    latest.disabled =
      !view ||
      view.busy ||
      !view.page ||
      view.page.next == null ||
      Math.max(0, view.page.total - MAX_PAGE) <= view.page.start;
  };
  async function load(candidate, start, destination) {
    if (view !== candidate || candidate.busy || !candidate.current()) {
      if (view === candidate && !candidate.current()) dismiss();
      return;
    }
    const generation = serial,
      controller = new AbortController();
    candidate.controller = controller;
    candidate.busy = true;
    buttons();
    status.textContent = '読み込み中…';
    try {
      const result = await request({
        target: candidate.target,
        start,
        credential: candidate.credential,
        signal: controller.signal
      });
      if (!current(candidate, generation)) return;
      const page = validateReplayPage(result, candidate.target, start, candidate.total);
      const nodes = page.entries.map((entry) => {
        const item = make('article', 'replay-viewer-entry');
        const { label, text } = replayEntryText(entry);
        item.append(make('h3', '', `${entry.index + 1}. ${label}`), make('pre', '', text));
        return item;
      });
      if (destination === 'next' || destination === 'latest') {
        candidate.starts = candidate.starts.slice(0, candidate.position + 1);
        candidate.starts.push(start);
        candidate.position++;
      }
      if (destination === 'previous') candidate.position--;
      candidate.page = page;
      candidate.total = page.total;
      records.replaceChildren(...nodes);
      status.textContent = page.entries.length
        ? `${page.start + 1}–${page.start + page.entries.length} / ${page.total} 件の通知`
        : '表示できる通知はありません。';
    } catch (error) {
      if (current(candidate, generation)) status.textContent = error?.message || '再生履歴を読み込めませんでした。';
    } finally {
      if (view === candidate && serial === generation) {
        candidate.busy = false;
        candidate.controller = null;
        buttons();
      }
    }
  }
  previous.addEventListener('click', () => {
    if (view && !previous.disabled) void load(view, view.starts[view.position - 1], 'previous');
  });
  next.addEventListener('click', () => {
    if (view && !next.disabled) void load(view, view.page.next, 'next');
  });
  latest.addEventListener('click', () => {
    if (view && !latest.disabled) void load(view, Math.max(0, view.page.total - MAX_PAGE), 'latest');
  });
  close.addEventListener('click', dismiss);
  dialog.addEventListener('close', () => {
    if (!dialog.open) clear();
  });
  return {
    dialog,
    open({ target, credential, current: isCurrent }) {
      if (typeof isCurrent !== 'function' || !isCurrent() || !credential || dialog.open) return;
      clear();
      view = {
        target,
        credential,
        current: isCurrent,
        starts: [0],
        position: 0,
        page: null,
        total: null,
        busy: false,
        controller: null
      };
      openDialog(dialog);
      close.focus();
      void load(view, 0, 'first');
    },
    refresh() {
      if (view && !view.current()) dismiss();
    },
    close: dismiss
  };
}
