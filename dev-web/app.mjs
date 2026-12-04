import { itemText, planEntryPresentation, requestedStartupModel } from '/model.mjs';
import { mentionAtCaret, removeSelectedMention } from '/mentions.mjs';
import { createConnectionCoordinator, prepareOlderPage } from '/reconnect.mjs';
import { EventFrames } from '/event-frames.mjs';
import { createSubmissionGuard, discardPendingSubmission } from '/submission.mjs';
import { mountLogin, requestApi } from '/login.mjs';
import {
  historyIdentity,
  historyUrl,
  initialSavedHistory,
  prependSavedHistory,
  timelineFromRecords,
  validateHistoryPage,
  validateHistoryTarget,
  prepareRustHistory,
  sameActive,
  validatePermissions,
  permissionActions,
  permissionSummary,
  permissionDetailsJson,
  visiblePermissionText,
  rustStateNeedsHistory,
  appendRustLiveRecord,
  fetchAgentReplay,
  fetchRawHistoryRecord,
  downloadRawHistoryRecord
} from '/history.mjs';
import { createMarkdown } from '/markdown.mjs';
import { createMessageContent } from '/message-content.mjs';
import { draftKey, otherAttachmentBytes } from '/draft-keys.mjs';
import {
  selectSavedSession,
  selectSavedHistory,
  selectNotificationSession,
  savedSessionForActive,
  savedSessionsToUi,
  historySearchPageToUi,
  workspacesToUi,
  runLocalDeletion,
  LocalDeletionOutcomeUnknown,
  formatMediaAudit
} from '/session-selection.mjs';
import { searchLineOffset, positionSearchLine } from '/file-navigation.mjs';
import { notificationPage } from '/notifications.mjs';
import { installCompositionFormGuard } from '/form-composition.mjs';
import { createElicitationManager, createSetupElicitationManager } from '/elicitation.mjs';
import { compareReplayText } from '/replay-comparison.mjs';
import { createMediaRecovery } from '/media-recovery.mjs';
import { createReplayViewer } from '/replay-viewer.mjs';
import { createReplayLibrary, recoverReplaySuffix, saveReplayCapture } from '/replay-library.mjs';
import { rustCommandAllowed, rustCommandInsertion, rustCommandLabel } from '/commands.mjs';

installCompositionFormGuard(document);

const $ = (id) => document.getElementById(id);
function clearSavedInputStorage() {
  for (let index = sessionStorage.length - 1; index >= 0; index--) {
    const key = sessionStorage.key(index);
    if (typeof key !== 'string') continue;
    if (key.startsWith('acp-preview-prompt:') || key.startsWith('acp-preview-references:')) {
      sessionStorage.removeItem(key);
      continue;
    }
    if (key.startsWith('acp-preview-v2:')) {
      try {
        const [kind] = JSON.parse(key.slice('acp-preview-v2:'.length));
        if (kind === 'prompt' || kind === 'references') sessionStorage.removeItem(key);
      } catch {
        /* Ignore unrelated or malformed storage keys. */
      }
    }
  }
}
try {
  clearSavedInputStorage();
} catch {
  /* Saved inputs are never read. */
}
try {
  sessionStorage.removeItem('acp-local-ide-preview-token');
} catch {
  /* Storage may be disabled. */
}
let token = '';
let state = { phase: 'offline', active: null, workspaces: [], sessions: [], permissions: [], elicitations: [] };
const elicitationManager = createElicitationManager({
  document,
  container: $('elicitations'),
  answer: (body) => api('/api/elicitation', body)
});
const setupElicitationManager = createSetupElicitationManager({
  document,
  dialog: $('setup-elicitation-dialog'),
  container: $('setup-elicitation-tray'),
  answer: (body) => api('/api/setup-elicitation', body)
});
let activeGeneration = 0;
let online = false,
  activeStream = null,
  seenSeq = 0,
  timelineRows = [],
  historyBefore = null,
  historyThrough = null;
let preview = null,
  editor = null,
  editorTimer = null,
  directory = '',
  pendingSubmission = null,
  selectedWorkspaceValue = '';
let editorOpenGeneration = 0;
let activeSearch = null,
  searchMore = null,
  reviewGeneration = 0,
  references = [];
const promptDrafts = new Map(),
  referenceDrafts = new Map();
let searchCount = 0,
  searchIncomplete = false,
  searchSkipped = 0;
let mentionJob = null,
  mentionTimer = null,
  mentionGeneration = 0,
  composing = false;
let goalContext = '',
  goalGeneration = 0,
  goalDraftRevision = 0,
  goalSaving = null;
let goalEditing = null,
  goalCreateId = null,
  goalDirty = false,
  goalBlocked = false;
let historySearchJob = null,
  historySearchCursor = null,
  historySearchGeneration = 0,
  historySearchPartial = false,
  historySearchTruncated = false;
let sessionEdit = null,
  listRefreshGeneration = 0;
let mediaAuditJob = null;
let mediaRecoveryConnection = null;
const mediaRecovery = createMediaRecovery({
  document,
  root: $('media-recovery'),
  context: () => (online && activeStream && token ? { credential: token, stream: activeStream } : null),
  sameContext: (ctx) => online && token === ctx.credential && activeStream === ctx.stream,
  list: (ctx) => api('/api/media/unconfirmed', {}, ctx.credential),
  listMissing: (ctx) => api('/api/media/missing', {}, ctx.credential),
  confirm: askConfirmation
});
let agentReplayBusy = false,
  agentReplayCompareBusy = false,
  agentReplayStoreBusy = false,
  agentReplayRecoverBusy = false;
const replayViewer = createReplayViewer({
  document,
  request: ({ target, start, credential, signal }) =>
    api('/api/history/agent-replay-page', { target, start }, credential, signal)
});
const replayLibrary = createReplayLibrary({
  document,
  request: (path, body, credential, signal) => api(path, body, credential, signal),
  confirm: askConfirmation
});
let savedHistory = null;
let discoveryCursor = null,
  discoveryContext = 0,
  discoveryRequest = 0;
let notificationCursor = null,
  notificationGeneration = 0,
  notificationsReady = false,
  desktopEnabled = false;
let notificationPreferences = null,
  notificationPreferencesReady = false,
  notificationStoredPreferences = null;
let notificationRows = [],
  notificationViewGeneration = 0;
const submissionGuard = createSubmissionGuard(() => render());
let attachments = [],
  attachmentSession = null,
  attachmentReadGeneration = 0,
  attachmentReading = false;
const attachmentDrafts = new Map(),
  displayedImages = new Map();
const knownNotifications = new Set(),
  shownNotifications = new Set();
const pendingNotifications = new Map();
function rememberNotice(set, id) {
  set.add(id);
  if (set.size > 5000) set.delete(set.values().next().value);
}
let notificationChannel = null;
try {
  notificationChannel = new BroadcastChannel('acp-local-ide-notifications');
  notificationChannel.onmessage = (event) => {
    if (typeof event.data === 'string') rememberNotice(shownNotifications, event.data);
  };
} catch {
  /* Desktop notifications remain optional. */
}
try {
  pendingSubmission = JSON.parse(sessionStorage.getItem('acp-preview-pending') || 'null');
} catch {
  pendingSubmission = { invalid: true };
}
function rememberPending() {
  if (pendingSubmission?.invalid) {
    $('clear-pending').hidden = false;
    return;
  }
  if (pendingSubmission) sessionStorage.setItem('acp-preview-pending', JSON.stringify(pendingSubmission));
  else sessionStorage.removeItem('acp-preview-pending');
  $('clear-pending').hidden = !pendingSubmission;
}
function activeDraftIdentity(active) {
  return active ? JSON.stringify([active.agentProfileId, active.sessionId]) : null;
}
function rememberReferences(active = state.active) {
  const identity = activeDraftIdentity(active);
  if (identity) {
    if (references.length) referenceDrafts.set(identity, references);
    else referenceDrafts.delete(identity);
  }
}
function renderReferences() {
  $('prompt-references').replaceChildren();
  for (const reference of references) {
    const button = element('button', `参照を外す: ${reference.path}`);
    button.type = 'button';
    button.addEventListener('click', () => {
      references = references.filter((item) => item !== reference);
      rememberReferences();
      renderReferences();
    });
    $('prompt-references').append(button);
  }
  renderCommands();
}
function addReference(workspaceId, path, version) {
  const reference = { workspaceId, path, version };
  const index = references.findIndex((candidate) => candidate.workspaceId === workspaceId && candidate.path === path);
  if (index >= 0) references[index] = reference;
  else {
    if (references.length >= 8) throw new Error('ファイル参照は 8 件までです。');
    references.push(reference);
  }
  rememberReferences();
  renderReferences();
}
function restoreReferences(active) {
  references = referenceDrafts.get(activeDraftIdentity(active)) || [];
  renderReferences();
}

function clearDisplayedImages() {
  for (const url of displayedImages.values()) URL.revokeObjectURL(url);
  displayedImages.clear();
}
function switchAttachments(sessionId) {
  attachmentReadGeneration++;
  attachmentReading = false;
  clearDisplayedImages();
  attachmentSession = sessionId || null;
  attachments = attachmentDrafts.get(attachmentSession) || [];
  renderAttachments();
}
function setAttachments(next) {
  attachments = next;
  if (attachmentSession) {
    if (next.length) attachmentDrafts.set(attachmentSession, next);
    else attachmentDrafts.delete(attachmentSession);
  }
  renderAttachments();
}
function renderAttachments() {
  $('attachments').replaceChildren();
  for (const image of attachments) {
    const row = element('div', undefined, 'attachment');
    const thumbnail = element('img');
    thumbnail.alt = `選択した画像: ${image.name}`;
    thumbnail.src = `data:${image.mimeType};base64,${image.data}`;
    const remove = element('button', `添付を外す: ${image.name}`);
    remove.type = 'button';
    remove.disabled = attachmentReading;
    remove.addEventListener('click', () => {
      setAttachments(attachments.filter((candidate) => candidate !== image));
      render();
    });
    row.append(thumbnail, remove);
    $('attachments').append(row);
  }
  $('attachment-status').textContent = attachmentReading ? '画像を読み込み中…' : `${attachments.length} 枚を選択中`;
}
function attachmentIdentity(list) {
  return list.map(({ mimeType, sha256, size }) => ({ mimeType, sha256, size }));
}
async function addAttachments(files) {
  const session = target(),
    selected = Array.from(files);
  if (!selected.length) return;
  if (
    !session ||
    !online ||
    state.phase !== 'idle' ||
    attachmentReading ||
    state.capabilities?.promptCapabilities?.image !== true
  )
    throw new Error('この会話では画像を添付できません。');
  if (attachments.length + selected.length > 4) throw new Error('画像は 4 枚までです。');
  const allowed = new Set(['image/png', 'image/jpeg', 'image/gif', 'image/webp']);
  if (selected.some((file) => !allowed.has(file.type) || !file.size || file.size > 5 * 1024 * 1024))
    throw new Error('PNG・JPEG・GIF・WebP の 5 MiB 以下の画像を選んでください。');
  const nextBytes =
    attachments.reduce((sum, image) => sum + image.size, 0) + selected.reduce((sum, file) => sum + file.size, 0);
  if (nextBytes > 6 * 1024 * 1024) throw new Error('画像は合計 6 MiB までです。');
  const otherBytes = otherAttachmentBytes(attachmentDrafts, attachmentSession);
  if (otherBytes + nextBytes > 24 * 1024 * 1024)
    throw new Error('このタブに保持できる画像の上限です。ほかの会話の添付を外してください。');
  const generation = ++attachmentReadGeneration,
    previous = attachments;
  attachmentReading = true;
  renderAttachments();
  render();
  try {
    const staged = [];
    for (const file of selected) {
      const dataUrl = await new Promise((resolve, reject) => {
        const reader = new FileReader();
        reader.onload = () => resolve(reader.result);
        reader.onerror = () => reject(new Error('画像を読み取れませんでした。'));
        reader.readAsDataURL(file);
      });
      const prefix = `data:${file.type};base64,`;
      if (typeof dataUrl !== 'string' || !dataUrl.startsWith(prefix)) throw new Error('画像の形式を確認できません。');
      const hash = await crypto.subtle.digest('SHA-256', await file.arrayBuffer());
      const sha256 = [...new Uint8Array(hash)].map((byte) => byte.toString(16).padStart(2, '0')).join('');
      staged.push({
        name: file.name,
        mimeType: file.type,
        size: file.size,
        data: dataUrl.slice(prefix.length),
        sha256
      });
    }
    if (
      generation !== attachmentReadGeneration ||
      target()?.sessionId !== session.sessionId ||
      target()?.epoch !== session.epoch ||
      attachments !== previous
    )
      throw new Error('会話が変わったため、読み込み中の画像は添付されませんでした。');
    setAttachments([...previous, ...staged]);
  } finally {
    if (generation === attachmentReadGeneration) {
      attachmentReading = false;
      renderAttachments();
      render();
    }
  }
}

function showError(error) {
  $('error').textContent = error?.message || String(error);
  $('error').hidden = false;
}
function clearError() {
  $('error').hidden = true;
  $('error').textContent = '';
}
function target() {
  return state.active ? { sessionId: state.active.sessionId, epoch: state.active.epoch } : null;
}
function element(tag, text, className) {
  const node = document.createElement(tag);
  if (text !== undefined) node.textContent = text;
  if (className) node.className = className;
  return node;
}
const guard = (fn) => (event) => {
  try {
    Promise.resolve(fn(event)).catch(showError);
  } catch (error) {
    showError(error);
  }
};
const markdown = createMarkdown({
  el: (tag, className, text) => element(tag, text, className),
  copyButton: (text) => {
    const button = element('button', 'コピー', 'copy-button');
    button.type = 'button';
    button.addEventListener(
      'click',
      guard(() => navigator.clipboard.writeText(text))
    );
    return button;
  }
});
const messageContent = createMessageContent({ document });

let pendingConfirmation = null;
function askConfirmation(message) {
  if (pendingConfirmation) return Promise.resolve(false);
  const dialog = $('confirmation-dialog');
  $('confirmation-message').textContent = message;
  dialog.returnValue = 'cancel';
  return new Promise((resolve, reject) => {
    pendingConfirmation = resolve;
    try {
      dialog.showModal();
      $('confirmation-cancel').focus();
    } catch (error) {
      pendingConfirmation = null;
      reject(error);
    }
  });
}
$('confirmation-cancel').addEventListener('click', () => $('confirmation-dialog').close('cancel'));
$('confirmation-accept').addEventListener('click', () => $('confirmation-dialog').close('accept'));
$('confirmation-dialog').addEventListener('close', () => {
  const resolve = pendingConfirmation;
  pendingConfirmation = null;
  if (resolve) resolve($('confirmation-dialog').returnValue === 'accept');
});

async function api(path, body, credential = token, signal) {
  const response = await requestApi(path, {
    method: body === undefined ? 'GET' : 'POST',
    cache: 'no-store',
    headers: {
      'X-Copilot-Local-Token': credential,
      ...(body === undefined ? {} : { 'Content-Type': 'application/json' })
    },
    ...(signal ? { signal } : {}),
    ...(body === undefined ? {} : { body: JSON.stringify(body) })
  });
  const value = await response.json().catch(() => ({}));
  if (!response.ok)
    throw Object.assign(new Error(value.error || `HTTP ${response.status}`), {
      status: response.status,
      details: value.details
    });
  return value;
}

function renderHistoryRecords(messages, rows, active, images, current, rerender) {
  const items = timelineFromRecords(rows);
  const nearBottom = messages.scrollHeight - messages.scrollTop - messages.clientHeight < 80;
  const appendContent = messageContent.beforeRender(messages, () => {
    const credential = token,
      stream = activeStream;
    return {
      active,
      credential,
      valid: () => online && !!credential && !!stream && token === credential && activeStream === stream && current()
    };
  });
  messages.replaceChildren();
  const labels = {
    user: 'あなた',
    assistant: 'エージェント',
    thought: '思考',
    tool: 'ツール',
    plan: 'プラン',
    notice: '状態'
  };
  for (const item of items) {
    const wrapper = element('article', undefined, 'message');
    wrapper.append(element('h3', labels[item.kind] || item.kind || '記録'));
    let text;
    try {
      text = itemText(item) ?? '';
    } catch {
      text = '表示できない記録です。';
    }
    if (item.kind === 'assistant' && Array.isArray(item.blocks)) appendContent(wrapper, item.id, item.blocks, markdown);
    else if (item.kind === 'assistant') wrapper.append(markdown(text));
    else wrapper.append(element('pre', text));
    if (item.kind === 'tool' && Array.isArray(item.content)) {
      for (const [index, block] of item.content.entries()) {
        if (block?.type === 'content' && block.content?.type !== 'text') {
          appendContent(wrapper, [item.id, index], [block.content], (value) => element('pre', value));
        }
      }
    }
    if (item.rawRecordCursor) {
      const save = element('button', 'この記録を元のまま保存');
      save.type = 'button';
      save.disabled = !online;
      save.addEventListener(
        'click',
        guard(async () => {
          if (save.disabled || !online || !current()) return;
          const credential = token,
            cursor = { ...item.rawRecordCursor };
          const valid = () => wrapper.isConnected && online && token === credential && current();
          save.disabled = true;
          try {
            if (
              !(await askConfirmation(
                'この記録 1 件の保存されたバイトをそのまま保存します。会話やコードなどの機密情報を含む場合があります。画像などの参照先や他の履歴は含みません。1 件 64 MiB までです。続けますか？'
              )) ||
              !valid()
            )
              return;
            const blob = await fetchRawHistoryRecord({ credential, active, cursor, current: valid });
            if (valid()) downloadRawHistoryRecord(document, blob);
          } finally {
            save.disabled = !online;
          }
        })
      );
      wrapper.append(save);
    }
    for (const [index, image] of (item.images || []).entries()) {
      const asset = /^([a-f0-9]{64})\.(png|jpg|gif|webp)$/.test(image?.assetId || '') ? image.assetId : null;
      const legacy =
        image?.legacyImage &&
        Number.isSafeInteger(image.legacyImage.position) &&
        image.legacyImage.position > 0 &&
        typeof image.legacyImage.pointer === 'string' &&
        image.legacyImage.pointer.startsWith('/') &&
        image.legacyImage.pointer.length <= 2048 &&
        /^[a-f0-9]{64}$/.test(image.legacyImage.contentHash || '')
          ? image.legacyImage
          : null;
      if ((!asset && !legacy) || !['image/png', 'image/jpeg', 'image/gif', 'image/webp'].includes(image.mimeType))
        continue;
      const imageKey = asset || `legacy:${legacy.position}:${legacy.pointer}:${legacy.contentHash}`;
      const cached = images.get(imageKey);
      if (cached) {
        const preview = element('img');
        preview.alt = `会話に添付された画像 ${index + 1}`;
        preview.src = cached;
        preview.className = 'history-image';
        wrapper.append(preview);
      } else {
        const show = element('button', `画像 ${index + 1} を表示`);
        show.type = 'button';
        show.addEventListener(
          'click',
          guard(async () => {
            if (!current()) return;
            const identity = historyIdentity(active);
            show.disabled = true;
            try {
              const params = new URLSearchParams(
                asset
                  ? { ...identity, rowId: String(identity.rowId), id: asset }
                  : {
                      ...identity,
                      rowId: String(identity.rowId),
                      position: String(legacy.position),
                      pointer: legacy.pointer,
                      contentHash: legacy.contentHash
                    }
              );
              const response = await requestApi(`${asset ? '/api/media' : '/api/media/legacy'}?${params}`, {
                cache: 'no-store',
                headers: { 'X-Copilot-Local-Token': token }
              });
              if (!response.ok || response.headers.get('Content-Type') !== image.mimeType)
                throw new Error(
                  '画像を取得できません。旧記録では、この会話との対応を確認できない場合があります。元の記録は保持されています。'
                );
              const blob = await response.blob();
              if (blob.size > 12 * 1024 * 1024) throw new Error('画像が表示上限を超えています。');
              if (!current()) return;
              if (!images.has(imageKey)) {
                if (images.size >= 8) {
                  const first = images.keys().next().value;
                  URL.revokeObjectURL(images.get(first));
                  images.delete(first);
                }
                images.set(imageKey, URL.createObjectURL(blob));
              }
              rerender();
            } catch (error) {
              if (current()) throw error;
            } finally {
              show.disabled = false;
            }
          })
        );
        wrapper.append(show);
      }
    }
    messages.append(wrapper);
  }
  messageContent.prune();
  if (nearBottom) messages.scrollTop = messages.scrollHeight;
}

function renderMessages() {
  const active = state.active;
  renderHistoryRecords(
    $('messages'),
    timelineRows,
    active,
    displayedImages,
    () => active != null && sameActive(active, state.active),
    renderMessages
  );
  $('load-older').hidden = !historyBefore;
}

function closeSavedHistory(message = '') {
  const view = savedHistory;
  savedHistory = null;
  if (view) for (const url of view.images.values()) URL.revokeObjectURL(url);
  $('saved-history').hidden = true;
  $('saved-history-replays').disabled = true;
  $('saved-history-messages').replaceChildren();
  messageContent.prune();
  if (message) $('session-list-status').textContent = message;
}

function savedHistoryCurrent(view) {
  return (
    savedHistory === view &&
    state.sessions.some(
      (row) =>
        row.id === view.target.rowId &&
        row.agentProfileId === view.target.agentProfileId &&
        row.agentSessionId === view.target.sessionId
    )
  );
}

function renderSavedHistory(view) {
  if (!savedHistoryCurrent(view)) return;
  $('saved-history-replays').disabled = !online;
  renderHistoryRecords(
    $('saved-history-messages'),
    view.records,
    view.target,
    view.images,
    () => savedHistoryCurrent(view),
    () => renderSavedHistory(view)
  );
  $('saved-history-older').hidden = !view.before;
  $('saved-history-status').textContent = view.records.length
    ? `${view.records.length} 件の記録を表示中`
    : '保存された記録はありません。';
}

async function showSavedHistory(selection) {
  if (!online) throw new Error('接続を確認してから履歴を選択してください。');
  closeSavedHistory();
  const target = selection.target;
  historyIdentity(target);
  const view = { target, records: [], before: null, through: null, images: new Map(), loading: true };
  savedHistory = view;
  if (!savedHistoryCurrent(view)) {
    closeSavedHistory('会話の一覧が変わりました。もう一度選択してください。');
    return;
  }
  $('saved-history-title').textContent = `${selection.name} の保存履歴`;
  $('saved-history-status').textContent = '履歴を読み込み中…';
  $('saved-history-older').hidden = true;
  $('saved-history-older').disabled = false;
  $('saved-history').hidden = false;
  try {
    const page = await api(historyUrl(target, null, null));
    if (!savedHistoryCurrent(view)) return;
    Object.assign(view, initialSavedHistory(page));
    renderSavedHistory(view);
  } catch (error) {
    if (savedHistoryCurrent(view)) {
      closeSavedHistory();
      throw error;
    }
  } finally {
    view.loading = false;
  }
}

$('saved-history-close').addEventListener('click', () => closeSavedHistory());
$('saved-history-older').addEventListener(
  'click',
  guard(async () => {
    const view = savedHistory;
    if (!view || view.loading || !view.before || !savedHistoryCurrent(view)) return;
    const before = view.before,
      through = view.through;
    view.loading = true;
    $('saved-history-older').disabled = true;
    try {
      const page = await api(historyUrl(view.target, before, through));
      if (!savedHistoryCurrent(view)) return;
      Object.assign(view, prependSavedHistory(view, page));
      renderSavedHistory(view);
    } catch (error) {
      if (savedHistoryCurrent(view)) throw error;
    } finally {
      view.loading = false;
      if (savedHistory === view) $('saved-history-older').disabled = false;
    }
  })
);

async function hydrate(snapshot, current = () => true) {
  validateHistoryTarget(snapshot.active);
  const history = await prepareRustHistory(
    snapshot,
    (_rowId, through) => api(historyUrl(snapshot.active, null, through)),
    current
  );
  if (!history) return false;
  applySnapshot(snapshot, history);
  return true;
}

function applySnapshot(snapshot, history) {
  const previous = state.active;
  const changed = !sameActive(previous, snapshot.active);
  timelineRows = history.records;
  historyBefore = history.before;
  historyThrough = history.through;
  seenSeq = snapshot.seq || 0;
  if (changed) {
    activeGeneration++;
    $('replay-comparison-status').textContent = '';
    clearSearch();
    clearReview();
    clearMentions();
    clearDiscovery();
    clearTimeout(editorTimer);
    editor = null;
    $('editor').hidden = true;
    directory = '';
    $('files').replaceChildren();
    $('file-directory').textContent = '';
    $('parent-directory').disabled = true;
    switchAttachments(activeDraftIdentity(snapshot.active));
  }
  state = { ...state, ...snapshot };
  if (changed) {
    $('prompt').value = promptDrafts.get(activeDraftIdentity(snapshot.active)) || '';
    restoreReferences(snapshot.active);
  }
  render();
  renderMessages();
  if (snapshot.active) void refreshGoals().catch(showError);
  void refreshNotifications().catch(showError);
}

async function applyState(next, current = () => true) {
  const changed = rustStateNeedsHistory(state.active, next.active, timelineRows);
  if (changed) {
    if (!(await hydrate(next, current))) return;
  } else {
    state = { ...state, ...next };
    render();
  }
}

function render() {
  const nextRecoveryConnection = online && activeStream && token ? { credential: token, stream: activeStream } : null;
  if (
    mediaRecoveryConnection?.credential !== nextRecoveryConnection?.credential ||
    mediaRecoveryConnection?.stream !== nextRecoveryConnection?.stream
  ) {
    mediaRecoveryConnection = nextRecoveryConnection;
    mediaRecovery.invalidate();
    messageContent.prune();
  }
  mediaRecovery.update();
  if (mediaAuditJob && (!online || activeStream !== mediaAuditJob.stream || token !== mediaAuditJob.credential)) {
    mediaAuditJob = null;
    $('media-inspect-status').textContent = '接続が変わったため検査結果を破棄しました。';
  }
  $('media-inspect').disabled = !online || !!mediaAuditJob;
  replayViewer.refresh();
  replayLibrary.refresh();
  const plan = state.active?.plan,
    planInvalid = state.active?.planInvalid === true || (plan != null && !Array.isArray(plan));
  $('agent-plan').hidden = !planInvalid && (!Array.isArray(plan) || !plan.length);
  $('agent-plan-invalid').hidden = !planInvalid;
  $('agent-plan-entries').replaceChildren();
  if (!planInvalid && Array.isArray(plan))
    for (const entry of plan) {
      const value = planEntryPresentation(entry);
      $('agent-plan-entries').append(element('li', `${value.content}（${value.status}・優先度 ${value.priority}）`));
    }
  let questionCount = 0;
  try {
    setupElicitationManager.update({
      requests: state.setupElicitations ?? [],
      online: online && ['loading', 'listing'].includes(state.phase),
      bootId: state.bootId,
      phase: state.phase,
      active: state.active
    });
    elicitationManager.update({
      requests: state.elicitations ?? [],
      active: state.active,
      agent: state.agent,
      online: online && ['running', 'idle'].includes(state.phase)
    });
    questionCount = state.elicitations?.length ?? 0;
  } catch (error) {
    showError(error);
  }
  if (savedHistory && !savedHistoryCurrent(savedHistory))
    closeSavedHistory('会話の一覧が変わったため、保存履歴を閉じました。');
  let eligiblePermissions = [],
    invalidPermissions = false;
  try {
    eligiblePermissions = validatePermissions(state.permissions, state.active).map(({ permission, target }) => ({
      permission,
      permissionTarget: target
    }));
  } catch (error) {
    invalidPermissions = true;
    showError(error);
  }
  $('connection').textContent = online ? '接続中' : '切断中';
  $('agent-error').textContent = state.error || '';
  $('agent-error').hidden = !state.error;
  $('phase').textContent =
    state.phase === 'running' && !invalidPermissions && eligiblePermissions.length
      ? '承認待ち'
      : state.phase === 'running' && questionCount
        ? '質問への回答待ち'
        : {
            offline: '未接続',
            closing: '会話を終了中',
            loading: '準備中',
            idle: '待機中',
            preparing: '送信準備中',
            running: '実行中',
            stopping: '停止要求中',
            configuring: '設定を確認中',
            listing: '既存会話を検索中',
            deleting: 'エージェント側の削除を確認中'
          }[state.phase] || state.phase;
  const outcomeText = {
    completed: '前回の応答は終了しました。',
    stopped: '前回の停止応答を確認しました。実行済みの変更は戻りません。',
    limit_reached: '前回の応答は上限に達して終了しました。',
    refused: 'エージェントが前回の応答を拒否しました。拒否された入力とそれ以降の内容は次の指示の文脈に含まれません。',
    unknown: '前回の結果は未確認です。履歴や変更を確認してから次の操作を選んでください。'
  }[state.active?.lastOutcome];
  $('turn-outcome').hidden = !outcomeText || ['preparing', 'running', 'stopping'].includes(state.phase);
  $('turn-outcome').textContent = outcomeText || '';
  const activeRow = savedSessionForActive(state.active, state.sessions || []);
  $('session-title').textContent = state.active ? sessionDisplayName(activeRow) : '会話を選択';
  $('session-path').textContent = state.active?.cwd || '';
  $('requested-context').closest('details').hidden = !state.active;
  $('requested-context').textContent = state.active
    ? `CLI 起動時のコンテキスト要求: ${state.active.requestedContext ?? '不明'}（実際の適用状態は未確認）`
    : '';
  $('history-warning').hidden = !state.active?.agentReplayNotMerged;
  $('history-warning').textContent = state.active?.agentReplayNotMerged
    ? 'エージェント側の再生履歴とローカル履歴の照合は未完了です。'
    : '';
  $('save-agent-replay').hidden = !state.active?.agentReplayNotMerged;
  $('save-agent-replay').disabled = !online || agentReplayBusy;
  $('store-agent-replay').hidden = !state.active?.agentReplayNotMerged;
  $('store-agent-replay').disabled = !online || agentReplayStoreBusy;
  $('saved-history-replays').disabled = !online || !savedHistory || !savedHistoryCurrent(savedHistory);
  $('compare-agent-replay').hidden = !state.active?.agentReplayNotMerged;
  $('compare-agent-replay').disabled = !online || agentReplayCompareBusy;
  $('recover-agent-replay').hidden = !state.active?.agentReplayNotMerged;
  $('recover-agent-replay').disabled = !online || agentReplayRecoverBusy || state.phase !== 'idle';
  $('view-agent-replay').hidden = !state.active?.agentReplayNotMerged;
  $('view-agent-replay').disabled = !online;
  $('replay-comparison-status').hidden = !state.active?.agentReplayNotMerged;
  $('yolo-warning').hidden = !state.active?.yoloRequested;
  const cleanupPending = state.mediaCleanupPending;
  $('media-cleanup-status').hidden =
    cleanupPending === undefined || (Number.isInteger(cleanupPending) && cleanupPending === 0);
  $('media-cleanup-status').textContent = Number.isInteger(cleanupPending)
    ? `以前に削除した会話の画像 ${cleanupPending} 件は削除を完了できていません。移行済み記録がある場合は共有状態を確認できるまで保留します。`
    : '以前に依頼した画像削除の状態を確認できません。';
  $('media-cleanup-retry').hidden =
    cleanupPending === undefined || (Number.isInteger(cleanupPending) && cleanupPending === 0);
  $('media-cleanup-retry').disabled = !online;
  renderConfigOptions();
  const usage = state.active?.usage,
    integer = (value) =>
      Number.isSafeInteger(value) && value >= 0 ? new Intl.NumberFormat('ja-JP').format(value) : '未取得';
  const cost =
    usage?.cost &&
    Number.isFinite(usage.cost.amount) &&
    usage.cost.amount >= 0 &&
    typeof usage.cost.currency === 'string'
      ? `${usage.cost.amount} ${usage.cost.currency}`
      : '未取得';
  $('usage').textContent =
    `コンテキスト: ${integer(usage?.used)} / ${integer(usage?.size)} トークン。セッション累計: ${cost}。契約枠: 未取得。${usage ? '出典: ACP' : ''}`;
  const canSend = online && state.phase === 'idle' && !!state.active;
  $('prompt').disabled = !canSend;
  $('send').disabled = !canSend || attachmentReading || submissionGuard.isBusy();
  $('cancel').disabled = !online || state.phase !== 'running';
  $('clear-pending').disabled = submissionGuard.isBusy();
  $('attachment-input').disabled =
    !canSend || attachmentReading || state.capabilities?.promptCapabilities?.image !== true;
  renderCommands();
  $('new-session').disabled = !online || !['idle', 'offline'].includes(state.phase) || !state.workspaces?.length;
  $('export-history').disabled = !online || !state.active?.rowId;
  $('refresh-files').disabled = !state.active;
  $('parent-directory').disabled = !state.active || !directory;
  const previous = $('workspaces').value;
  $('workspaces').replaceChildren();
  for (const workspace of state.workspaces || []) {
    const option = element('option', workspace.path);
    option.value = String(workspace.id);
    $('workspaces').append(option);
  }
  if ([...$('workspaces').options].some((option) => option.value === previous)) $('workspaces').value = previous;
  selectedWorkspaceValue = $('workspaces').value;
  const listCapability = state.capabilities?.sessionCapabilities?.list;
  const canDiscover = listCapability !== null && typeof listCapability === 'object' && !Array.isArray(listCapability);
  $('discover-sessions').disabled =
    !online || state.phase !== 'idle' || !state.active || !selectedWorkspace() || !canDiscover;
  $('discovery-more').disabled = $('discover-sessions').disabled;
  syncGoalContext();
  $('sessions').replaceChildren();
  for (const row of state.sessions || []) {
    if (row.metadata?.archived === true && !$('session-show-archived').checked) continue;
    const wrapper = element('div', undefined, 'session-row');
    const selection = selectSavedSession(row);
    const button = element(
      'button',
      `${sessionDisplayName(row)}${row.metadata?.archived === true ? '（アーカイブ）' : ''}`
    );
    button.type = 'button';
    button.title = row.workspace || '';
    button.disabled = !selection || !online || !['idle', 'offline'].includes(state.phase);
    button.addEventListener(
      'click',
      guard(() => openSession({ saved: selection }))
    );
    const manage = element('button', '管理');
    manage.type = 'button';
    manage.disabled = !online || !!sessionEdit?.saving;
    manage.setAttribute('aria-label', `${sessionDisplayName(row)} を管理`);
    manage.addEventListener(
      'click',
      guard(() => beginSessionEdit(row))
    );
    const historySelection = selectSavedHistory(row);
    const history = element('button', '履歴');
    history.type = 'button';
    history.disabled = !historySelection || !online;
    history.setAttribute('aria-label', `${sessionDisplayName(row)} の保存履歴を閲覧`);
    history.addEventListener(
      'click',
      guard(() => showSavedHistory(historySelection))
    );
    wrapper.append(button, history, manage);
    $('sessions').append(wrapper);
  }
  const currentEdit = currentSessionEdit();
  $('manage-saved-replays').disabled = !online || !currentEdit;
  $('session-manage-delete').disabled =
    !online ||
    !currentEdit ||
    !!sessionEdit?.saving ||
    !!sessionEdit?.deletionUncertain ||
    currentEdit.id === state.active?.rowId ||
    !['idle', 'offline'].includes(state.phase);
  const agentDelete = currentEdit?.metadata?._acpLocalAgentDeletion;
  const deleteSupported =
    state.capabilities?.sessionCapabilities?.delete &&
    typeof state.capabilities.sessionCapabilities.delete === 'object' &&
    !Array.isArray(state.capabilities.sessionCapabilities.delete);
  $('agent-manage-delete').disabled =
    !online ||
    !currentEdit ||
    !!sessionEdit?.saving ||
    state.phase !== 'idle' ||
    !deleteSupported ||
    currentEdit.id === state.active?.rowId ||
    currentEdit.workspace !== state.active?.cwd ||
    currentEdit.agentProfileId !== activeRow?.agentProfileId ||
    (!!agentDelete && agentDelete.status !== 'reviewed_unknown');
  const agentDeleteNeedsReview = ['pending', 'unknown'].includes(agentDelete?.status);
  $('agent-delete-review').hidden = !agentDeleteNeedsReview;
  $('agent-delete-review').disabled = !online || !!sessionEdit?.saving || !['idle', 'offline'].includes(state.phase);
  $('agent-delete-status').textContent =
    agentDelete?.status === 'removed_from_list'
      ? 'エージェントは一覧からの削除に成功したと応答しました。保存データの消去範囲は不明です。'
      : agentDelete?.status === 'reviewed_unknown'
        ? '以前の削除結果は不明のままです。確認した記録があり、必要なら改めて削除を依頼できます。'
        : agentDelete
          ? '以前のエージェント側削除は結果未確認です。自動再試行せず、エージェント側の一覧を確認してください。'
          : !deleteSupported
            ? '現在のエージェントは会話削除への対応を通知していません。'
            : '同じ作業場所で開いていない会話を対象にできます。';
  if (sessionEdit && (!currentEdit || sessionRevision(currentEdit) !== sessionEdit.revision)) {
    $('session-manage-status').textContent =
      '別の操作で会話の管理情報が変更されました。最新の状態を確認してください。入力内容は残っています。';
    $('session-manage-rebase').hidden = !currentEdit || sessionRevision(currentEdit) === null;
    $('session-manage-save').disabled = true;
  }
  $('permissions').replaceChildren();
  for (const { permission, permissionTarget } of invalidPermissions ? [] : eligiblePermissions) {
    const wrapper = element('div', undefined, 'permission');
    wrapper.append(element('strong', '操作の確認'));
    const cwd = typeof state.active.cwd === 'string' ? visiblePermissionText(state.active.cwd) : '不明';
    wrapper.append(element('p', `対象会話: ${visiblePermissionText(state.active.sessionId)} / 作業場所: ${cwd}`));
    for (const row of permissionSummary(permission.toolCall)) {
      const item = element('div', undefined, 'permission-summary');
      item.append(element('strong', row.label), element('pre', row.value));
      wrapper.append(item);
    }
    const details = element('details');
    details.open = true;
    details.append(
      element('summary', 'エージェントが提示した全詳細'),
      element('pre', permissionDetailsJson(permission.toolCall)),
      element('strong', '選択肢の詳細'),
      element('pre', permissionDetailsJson(permission.choices))
    );
    wrapper.append(details);
    const choices = permissionActions(permission.choices || []).filter((choice) => choice.kind !== 'cancel');
    for (const choice of choices) {
      const button = element('button', choice.label);
      button.type = 'button';
      button.disabled = !online;
      button.addEventListener(
        'click',
        guard(async () => {
          await api('/api/permission', { target: permissionTarget, id: permission.id, optionId: choice.optionId });
        })
      );
      wrapper.append(button);
    }
    const cancel = element('button', 'キャンセル');
    cancel.type = 'button';
    cancel.disabled = !online;
    cancel.addEventListener(
      'click',
      guard(async () => {
        await api('/api/permission', { target: permissionTarget, id: permission.id, optionId: null });
      })
    );
    wrapper.append(cancel);
    $('permissions').append(wrapper);
  }
}

function renderCommands() {
  const container = $('available-commands');
  container.replaceChildren();
  const advertised = Array.isArray(state.active?.commands) ? state.active.commands : [];
  const allowed = ['usage', 'context', 'rename', 'help', 'plan', 'review', 'session'].filter(
    (name) => rustCommandAllowed(name) && advertised.some((item) => item?.name === name)
  );
  if (state.agent?.name === 'Copilot') allowed.push('question');
  if (!allowed.length) return;
  for (const name of allowed) {
    const button = element('button', `/${rustCommandLabel(name)}`);
    button.type = 'button';
    button.disabled =
      !online ||
      state.phase !== 'idle' ||
      !$('prompt') ||
      !!$('prompt').value.trim() ||
      references.length > 0 ||
      attachments.length > 0;
    button.addEventListener(
      'click',
      guard(() => {
        if (!state.active || $('prompt').value.trim() || references.length) return;
        $('prompt').value = rustCommandInsertion(name, ['rename', 'plan', 'review', 'question'].includes(name));
        const identity = activeDraftIdentity(state.active);
        if (identity) promptDrafts.set(identity, $('prompt').value);
        $('prompt').focus();
        renderCommands();
      })
    );
    container.append(button);
  }
}

function sessionDisplayName(row) {
  return (
    (typeof row?.metadata?.alias === 'string' && row.metadata.alias) ||
    (typeof row?.metadata?.title === 'string' && row.metadata.title) ||
    row?.agentSessionId ||
    '会話'
  );
}

function clearDiscovery() {
  discoveryContext++;
  discoveryRequest++;
  discoveryCursor = null;
  $('discovery-results').replaceChildren();
  $('discovery-status').textContent = '';
  $('discovery-more').hidden = true;
}
async function discoverSessions(more = false) {
  const session = target(),
    workspace = selectedWorkspace(),
    cursor = more ? discoveryCursor : null;
  if (!session || !workspace || (more && !cursor)) return;
  if (!more) {
    discoveryContext++;
    $('discovery-results').replaceChildren();
    discoveryCursor = null;
  }
  const context = discoveryContext,
    request = ++discoveryRequest;
  $('discovery-status').textContent = 'エージェントの会話を確認中…';
  $('discovery-more').hidden = true;
  const page = await api('/api/agent/sessions/list', { target: session, workspaceId: workspace.id, cursor });
  if (
    context !== discoveryContext ||
    request !== discoveryRequest ||
    target()?.sessionId !== session.sessionId ||
    target()?.epoch !== session.epoch ||
    selectedWorkspace()?.id !== workspace.id
  )
    return;
  for (const candidate of page.sessions) {
    const card = element('article', undefined, 'goal-card');
    card.append(element('strong', candidate.title || candidate.sessionId));
    card.append(element('p', `${candidate.cwd}${candidate.updatedAt ? ` / ${candidate.updatedAt}` : ''}`));
    if (candidate.imported) card.append(element('p', '登録済み'));
    else if (candidate.deletedLocally) card.append(element('p', 'このアプリから削除済み'));
    else if (!page.canLoad) card.append(element('p', 'このエージェントは再開に対応していません'));
    else if (candidate.token) {
      const add = element('button', 'この会話をアプリに登録');
      add.type = 'button';
      add.addEventListener(
        'click',
        guard(async () => {
          add.disabled = true;
          try {
            await api('/api/agent/sessions/import', {
              target: session,
              workspaceId: workspace.id,
              token: candidate.token
            });
            if (
              context !== discoveryContext ||
              target()?.sessionId !== session.sessionId ||
              target()?.epoch !== session.epoch ||
              selectedWorkspace()?.id !== workspace.id
            )
              return;
            add.replaceWith(element('p', '登録済み'));
            await refreshState();
          } catch (error) {
            add.disabled = false;
            throw error;
          }
        })
      );
      card.append(add);
    }
    $('discovery-results').append(card);
  }
  discoveryCursor = page.nextCursor;
  $('discovery-more').hidden = !discoveryCursor;
  $('discovery-status').textContent =
    `${page.sessions.length} 件を表示。${page.incomplete ? '一部の候補は作業場所または形式を確認できず除外しました。' : ''}${page.canLoad ? '' : '再開機能は通知されていません。'}`;
  render();
}
$('discover-sessions').addEventListener(
  'click',
  guard(() => discoverSessions(false))
);
$('discovery-more').addEventListener(
  'click',
  guard(() => discoverSessions(true))
);

function sessionRevision(row) {
  const value = row?.metadata?._acpLocalLabelsRevision;
  if (value === undefined) return 0;
  return Number.isSafeInteger(value) && value >= 0 && value < Number.MAX_SAFE_INTEGER ? value : null;
}
function currentSessionEdit() {
  return (
    sessionEdit &&
    (state.sessions || []).find(
      (row) =>
        row.id === sessionEdit.rowId &&
        row.agentProfileId === sessionEdit.agentProfileId &&
        row.agentSessionId === sessionEdit.agentSessionId
    )
  );
}
async function beginSessionEdit(row) {
  const previous = sessionEdit;
  if (previous?.dirty && !(await askConfirmation('入力中の会話名とアーカイブ状態を破棄しますか？'))) return;
  if (sessionEdit !== previous) return;
  row = (state.sessions || []).find(
    (item) =>
      item.id === row.id && item.agentProfileId === row.agentProfileId && item.agentSessionId === row.agentSessionId
  );
  if (!row) throw new Error('会話が見つかりません。');
  const revision = sessionRevision(row);
  sessionEdit = {
    rowId: row.id,
    agentProfileId: row.agentProfileId,
    agentSessionId: row.agentSessionId,
    revision,
    dirty: false
  };
  $('session-manage-identity').textContent = `${row.workspace || '作業場所不明'} / ${row.agentSessionId}`;
  $('session-alias').value = typeof row.metadata?.alias === 'string' ? row.metadata.alias : '';
  $('session-archived').checked = row.metadata?.archived === true;
  $('session-manage-status').textContent = revision === null ? '保存された管理情報を読み取れません。' : '';
  $('session-manage-rebase').hidden = true;
  $('session-manage-save').disabled = revision === null;
  $('session-manage').hidden = false;
  render();
  $('session-alias').focus();
}

$('session-show-archived').addEventListener('change', render);
for (const field of ['session-alias', 'session-archived'])
  $(field).addEventListener('input', () => {
    if (sessionEdit) sessionEdit.dirty = true;
  });
$('session-manage-cancel').addEventListener(
  'click',
  guard(async () => {
    const editing = sessionEdit;
    if (editing?.dirty && !(await askConfirmation('入力中の会話名とアーカイブ状態を破棄しますか？'))) return;
    if (sessionEdit !== editing) return;
    sessionEdit = null;
    $('session-manage').hidden = true;
  })
);
$('session-manage-rebase').addEventListener('click', () => {
  const row = currentSessionEdit(),
    revision = row && sessionRevision(row);
  if (!row || revision === null) return;
  sessionEdit.revision = revision;
  $('session-manage-status').textContent =
    `最新の表示名: ${sessionDisplayName(row)} / ${row.metadata?.archived === true ? 'アーカイブ済み' : '通常'}。保存すると、入力中の内容がこの状態に反映されます。`;
  $('session-manage-rebase').hidden = true;
  $('session-manage-save').disabled = false;
});
$('session-manage').addEventListener(
  'submit',
  guard(async (event) => {
    event.preventDefault();
    const editing = sessionEdit;
    if (!editing || editing.revision === null || $('session-manage-save').disabled) return;
    const body = {
      rowId: editing.rowId,
      agentProfileId: editing.agentProfileId,
      agentSessionId: editing.agentSessionId,
      revision: editing.revision,
      alias: $('session-alias').value,
      archived: $('session-archived').checked
    };
    editing.saving = true;
    for (const id of [
      'session-manage-save',
      'session-alias',
      'session-archived',
      'session-manage-cancel',
      'session-manage-rebase',
      'session-manage-delete',
      'agent-manage-delete'
    ])
      $(id).disabled = true;
    render();
    try {
      await api('/api/sessions/labels', body);
      await refreshState();
      if (sessionEdit === editing) {
        sessionEdit = null;
        $('session-manage').hidden = true;
      }
    } catch (error) {
      if (sessionEdit === editing) {
        if (error.details?.kind === 'session_labels_changed') {
          await refreshState();
          $('session-manage-status').textContent =
            '別の操作で会話の管理情報が変更されました。最新の状態を確認してください。入力内容は残っています。';
          $('session-manage-rebase').hidden = !currentSessionEdit() || sessionRevision(currentSessionEdit()) === null;
          return;
        }
        $('session-manage-save').disabled = false;
      }
      throw error;
    } finally {
      editing.saving = false;
      if (sessionEdit === editing) {
        for (const id of ['session-alias', 'session-archived', 'session-manage-cancel', 'session-manage-rebase'])
          $(id).disabled = false;
      }
      render();
    }
  })
);

$('agent-delete-review').addEventListener(
  'click',
  guard(async () => {
    const editing = sessionEdit,
      row = currentSessionEdit(),
      attempt = row?.metadata?._acpLocalAgentDeletion;
    if (!editing || !row || !attempt || $('agent-delete-review').disabled) return;
    if (
      !(await askConfirmation(
        `会話 ${sessionDisplayName(row)} の以前の削除結果は不明です。エージェント側の一覧を確認し、結果が不明のままであることを理解した記録を残しますか？ この操作自体は削除を再試行しません。`
      )) ||
      sessionEdit !== editing
    )
      return;
    if (
      currentSessionEdit()?.id !== row.id ||
      currentSessionEdit()?.metadata?._acpLocalAgentDeletion?.attemptId !== attempt.attemptId
    )
      throw new Error('対象が変わったため確認を中止しました。');
    editing.saving = true;
    render();
    try {
      await api('/api/agent/sessions/delete/review', {
        rowId: row.id,
        agentProfileId: row.agentProfileId,
        agentSessionId: row.agentSessionId,
        attemptId: attempt.attemptId,
        acknowledgement: 'agent-state-reviewed'
      });
      await refreshState();
    } finally {
      editing.saving = false;
      render();
    }
  })
);

$('agent-manage-delete').addEventListener(
  'click',
  guard(async () => {
    const editing = sessionEdit,
      row = currentSessionEdit(),
      current = target(),
      active = state.active,
      generation = activeGeneration;
    if (!editing || !row || !current || editing.saving || $('agent-manage-delete').disabled) return;
    const message = `エージェント側の会話: ${sessionDisplayName(row)}\n会話 ID: ${row.agentSessionId}\n作業場所: ${row.workspace || '不明'}\n\nエージェントに、この会話を一覧から削除するよう依頼します。エージェントによって非表示または実データの削除になる場合があり、元に戻せない可能性があります。アプリ内の履歴や添付は残ります。GitHub やバックアップ上の保存状態は確認できません。実行しますか？`;
    if (!(await askConfirmation(message)) || sessionEdit !== editing) return;
    if (generation !== activeGeneration || !sameActive(active, state.active) || currentSessionEdit()?.id !== row.id)
      throw new Error('会話が切り替わったため削除を中止しました。');
    editing.saving = true;
    for (const id of [
      'session-manage-save',
      'session-alias',
      'session-archived',
      'session-manage-cancel',
      'session-manage-rebase',
      'session-manage-delete',
      'agent-manage-delete'
    ])
      $(id).disabled = true;
    render();
    try {
      await api('/api/agent/sessions/delete', {
        target: current,
        session: {
          rowId: row.id,
          agentProfileId: row.agentProfileId,
          agentSessionId: row.agentSessionId,
          confirmSessionId: row.agentSessionId
        }
      });
      await refreshState();
      $('session-list-status').textContent =
        'エージェントは一覧からの削除に成功したと応答しました。アプリ内の記録は残っています。';
    } catch (error) {
      await refreshState().catch(() => {});
      throw error;
    } finally {
      editing.saving = false;
      if (sessionEdit === editing) {
        for (const id of ['session-alias', 'session-archived', 'session-manage-cancel', 'session-manage-rebase'])
          $(id).disabled = false;
        $('session-manage-save').disabled = sessionRevision(currentSessionEdit()) !== editing.revision;
      }
      render();
    }
  })
);

$('session-manage-delete').addEventListener(
  'click',
  guard(async () => {
    const editing = sessionEdit,
      row = currentSessionEdit();
    if (!editing || !row || editing.saving || $('session-manage-delete').disabled) return;
    const target = { rowId: row.id, agentProfileId: row.agentProfileId, agentSessionId: row.agentSessionId };
    const active = state.active ? { ...state.active } : null,
      generation = activeGeneration,
      credential = token;
    const displayName = sessionDisplayName(row),
      workspace = row.workspace;
    const current = () => {
      const selected = currentSessionEdit();
      return (
        sessionEdit === editing &&
        online &&
        token === credential &&
        generation === activeGeneration &&
        sameActive(active, state.active) &&
        !!selected &&
        selected.id === target.rowId &&
        selected.agentProfileId === target.agentProfileId &&
        selected.agentSessionId === target.agentSessionId &&
        selected.workspace === workspace &&
        sessionDisplayName(selected) === displayName &&
        selected.id !== state.active?.rowId &&
        ['idle', 'offline'].includes(state.phase)
      );
    };
    editing.saving = true;
    for (const id of [
      'session-manage-save',
      'session-alias',
      'session-archived',
      'session-manage-cancel',
      'session-manage-rebase',
      'session-manage-delete',
      'agent-manage-delete'
    ])
      $(id).disabled = true;
    render();
    try {
      const outcome = await runLocalDeletion({
        target,
        current,
        preview: (identity) => api('/api/sessions/delete/preview', identity, credential),
        confirm: (preview, mediaSummary) =>
          askConfirmation(
            `会話: ${displayName}\n作業場所: ${workspace || '不明'}\n\nこのアプリの会話記録 ${preview.eventCount} 件、移行済みの旧記録 ${preview.legacyRecordCount} 件、ファイル・入力欄の下書き ${preview.draftCount} 件、通知 ${preview.notificationCount} 件を削除します。${mediaSummary}会話に結び付けられなかった旧記録や他の Goal なども保持します。${editing.dirty ? '編集中の会話名も破棄されます。' : ''}\n\n保存済みファイル、Copilot CLI や GitHub 側の会話、ほかのタブ、移行元とバックアップは削除しません。再作成防止のため会話 ID のハッシュが残ります。SQLite や OS 上のコピーの完全消去は保証されません。削除しますか？`
          ),
        remove: (preview) => api('/api/sessions/delete', { preview }, credential)
      });
      if (outcome.cancelled) return;
      const deleted = outcome.result;
      if (sessionEdit === editing) {
        sessionEdit = null;
        $('session-manage').hidden = true;
      }
      $('session-list-status').textContent =
        deleted.pendingMediaCleanup === 0
          ? outcome.preview.legacyMediaRetained
            ? `「${displayName}」の会話データを削除しました。画像ファイルは保持しています。Copilot CLI 側やバックアップは残っています。`
            : `「${displayName}」のアプリ内会話データを削除しました。Copilot CLI 側やバックアップは残っています。`
          : `「${displayName}」の会話データは削除しましたが、画像の削除は未完了または未確認です。`;
      clearError();
      try {
        await refreshState();
      } catch (error) {
        throw new Error(`会話データは削除されましたが、一覧を更新できません: ${error.message}`);
      }
    } catch (error) {
      if (error instanceof LocalDeletionOutcomeUnknown) {
        editing.deletionUncertain = true;
        if (sessionEdit === editing) $('session-manage-status').textContent = error.message;
        await refreshState().catch(() => {});
      }
      throw error;
    } finally {
      editing.saving = false;
      if (sessionEdit === editing) {
        for (const id of ['session-alias', 'session-archived', 'session-manage-cancel', 'session-manage-rebase'])
          $(id).disabled = false;
        $('session-manage-save').disabled = sessionRevision(currentSessionEdit()) !== editing.revision;
      }
      render();
    }
  })
);
$('media-cleanup-retry').addEventListener(
  'click',
  guard(async () => {
    await api('/api/media/cleanup', {});
    await refreshState();
  })
);
$('media-inspect').addEventListener(
  'click',
  guard(async () => {
    const button = $('media-inspect');
    const status = $('media-inspect-status');
    if (!online || mediaAuditJob) return;
    const job = { stream: activeStream, credential: token };
    const current = () => mediaAuditJob === job && online && activeStream === job.stream && token === job.credential;
    mediaAuditJob = job;
    button.disabled = true;
    status.textContent = '検査中…';
    try {
      const result = await api('/api/media/inspect', {}, job.credential);
      if (current()) status.textContent = formatMediaAudit(result);
    } catch (error) {
      if (!current()) return;
      status.textContent = '検査に失敗しました。結果はありません。';
      throw error;
    } finally {
      if (current()) {
        mediaAuditJob = null;
        render();
      }
    }
  })
);

function renderConfigOptions() {
  const root = $('config-options');
  root.replaceChildren();
  const allowed = new Set([
    'model',
    'reasoning_effort',
    'reasoningEffort',
    'contextTier',
    'context_tier',
    'context_size',
    'context',
    'fusionTier',
    'fusion_tier',
    'fusion-tier'
  ]);
  const flatten = (items, depth = 0) =>
    !Array.isArray(items) || depth > 8
      ? []
      : items.flatMap((item) =>
          item && Array.isArray(item.options)
            ? flatten(item.options, depth + 1)
            : item && typeof item === 'object'
              ? [item]
              : []
        );
  for (const config of state.active?.configOptions || []) {
    if (!allowed.has(config.id) || config.type !== 'select') continue;
    const wrap = element('div');
    const label = element('label', config.name || config.id);
    const select = document.createElement('select');
    select.setAttribute('aria-label', label.textContent);
    for (const choice of flatten(config.options)) {
      if (typeof choice.value !== 'string') continue;
      const option = element('option', choice.name || choice.value);
      option.value = choice.value;
      select.append(option);
    }
    if (![...select.options].some((option) => option.value === config.currentValue)) {
      const unknown = element('option', '現在値を確認できません');
      unknown.value = '';
      unknown.disabled = true;
      select.prepend(unknown);
      select.value = '';
    } else select.value = config.currentValue;
    const requestedModel = state.active.requestedModel;
    if (config.id === 'model' && typeof requestedModel === 'string' && requestedModel !== select.value) {
      select.title = `開始時の指定: ${requestedModel}${select.value ? ` / 現在: ${select.value}` : ''}`;
      label.title = select.title;
    }
    const session = target(),
      revision = state.active.configRevision;
    select.disabled = !online || state.phase !== 'idle' || !session;
    select.addEventListener(
      'change',
      guard(async () => {
        try {
          await api('/api/config', { target: session, configId: config.id, value: select.value, revision });
        } catch (error) {
          render();
          throw error;
        }
      })
    );
    wrap.append(label, select);
    root.append(wrap);
  }
}

async function refreshState(current = () => true) {
  const generation = ++listRefreshGeneration,
    next = await api('/api/state');
  if (generation !== listRefreshGeneration || !current()) return;
  savedSessionsToUi(next.sessions);
  const workspaces = workspacesToUi(next.workspaces);
  state = { ...state, workspaces, sessions: next.sessions, mediaCleanupPending: next.mediaCleanupPending };
  render();
  if (savedHistory && !savedHistoryCurrent(savedHistory))
    closeSavedHistory('会話の一覧が変わったため、保存履歴を閉じました。');
}

function validateStateLists(snapshot) {
  if (Object.hasOwn(snapshot, 'sessions')) savedSessionsToUi(snapshot.sessions);
  if (Object.hasOwn(snapshot, 'workspaces')) return { ...snapshot, workspaces: workspacesToUi(snapshot.workspaces) };
  return snapshot;
}

async function stream(candidate, shouldActivate = () => true) {
  const controller = new AbortController();
  const connectTimeout = setTimeout(() => controller.abort(), 10000);
  let response;
  try {
    response = await requestApi('/api/events', {
      headers: { 'X-Copilot-Local-Token': candidate },
      signal: controller.signal,
      cache: 'no-store'
    });
  } catch (error) {
    if (controller.signal.aborted) throw new Error('イベント接続がタイムアウトしました。');
    throw error;
  } finally {
    clearTimeout(connectTimeout);
  }
  if (!response.ok || !response.body) {
    controller.abort();
    throw Object.assign(new Error(`イベント接続に失敗しました (${response.status})`), { status: response.status });
  }
  const current = { controller };
  let readyResolve, readyReject;
  const ready = new Promise((resolve, reject) => {
    readyResolve = resolve;
    readyReject = reject;
  });
  let readyDone = false;
  void (async () => {
    const reader = response.body.getReader(),
      decoder = new TextDecoder(),
      frames = new EventFrames();
    try {
      while (true) {
        const { value, done } = await reader.read();
        if (done) break;
        for (const block of frames.push(decoder.decode(value, { stream: true }))) {
          const name = /^event: ?([^\r\n]+)\r?$/m.exec(block)?.[1];
          const raw = /^data: ?([^\r\n]*)\r?$/m.exec(block)?.[1];
          if (!name || !raw) continue;
          let payload = JSON.parse(raw);
          if (name === 'snapshot' || name === 'state') payload = validateStateLists(payload);
          if (!readyDone) {
            if (name !== 'snapshot') throw new Error('初期状態を取得できませんでした。');
            const valid = () => shouldActivate() && !controller.signal.aborted;
            const history = await prepareRustHistory(
              payload,
              (_rowId, through) =>
                api(historyUrl(payload.active, null, through), undefined, candidate, controller.signal),
              valid
            );
            if (!history || !valid()) throw new DOMException('接続が置き換えられました。', 'AbortError');
            const previous = activeStream;
            activeStream = current;
            notificationStoredPreferences = null;
            notificationPreferencesReady = false;
            previous?.controller.abort();
            online = true;
            applySnapshot(payload, history);
            readyDone = true;
            readyResolve();
            continue;
          }
          if (activeStream !== current) continue;
          if (name === 'state') await applyState(payload, () => activeStream === current);
          else if (name === 'auth_expiring') {
            connection.expiring(candidate);
          } else if (
            name === 'goals_changed' &&
            payload.sessionId === state.active?.sessionId &&
            payload.epoch === state.active?.epoch &&
            payload.workspaceId === selectedWorkspace()?.id
          ) {
            void refreshGoals().catch(showError);
          } else if (name === 'notifications_changed') {
            void refreshNotifications(false, true).catch(showError);
          } else if (name === 'sessions_changed') {
            if (savedHistory) closeSavedHistory('会話の一覧が変わったため、保存履歴を閉じました。');
            void refreshState(() => activeStream === current).catch(showError);
          } else if (name === 'record' && payload.bootId === state.bootId && payload.seq > seenSeq) {
            seenSeq = payload.seq;
            if (appendRustLiveRecord(timelineRows, payload, state.active)) renderMessages();
          } else if (name === 'resync') throw new Error('イベントの遅延を検出したため再同期します。');
        }
      }
      if (!readyDone) throw new Error('初期状態の取得前に接続が閉じられました。');
    } catch (error) {
      if (!readyDone) readyReject(error);
      else if (activeStream === current && error.name !== 'AbortError') showError(error);
    } finally {
      controller.abort();
      if (activeStream === current) {
        online = false;
        render();
        notificationGeneration++;
        notificationViewGeneration++;
        notificationsReady = false;
        notificationPreferencesReady = false;
        notificationStoredPreferences = null;
        for (const timer of pendingNotifications.values()) clearTimeout(timer);
        pendingNotifications.clear();
        connection.disconnected(candidate);
      }
    }
  })();
  const timeout = setTimeout(() => {
    if (!readyDone) {
      controller.abort();
      readyReject(new Error('イベント接続がタイムアウトしました。'));
    }
  }, 10000);
  try {
    await ready;
  } finally {
    clearTimeout(timeout);
  }
}

const connection = createConnectionCoordinator({
  getToken: () => token,
  setToken: (value) => {
    token = value;
    messageContent.prune();
  },
  connect: async (credential, current) => {
    await stream(credential, current);
    void refreshState(current).catch(showError);
  },
  rotate: async (credential) => {
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), 10000);
    try {
      const result = await api('/api/auth/renew', {}, credential, controller.signal);
      if (typeof result.token !== 'string' || !result.token) throw new Error('認証更新の応答を確認できませんでした。');
      return result.token;
    } finally {
      clearTimeout(timeout);
    }
  },
  onError: showError,
  onAuthError: () => {
    activeStream?.controller.abort();
    activeStream = null;
    online = false;
    render();
    login.show();
  }
});

async function openSession(params) {
  if (attachmentReading) throw new Error('画像の読み込みが終わってから会話を切り替えてください。');
  const previousEditor = editor,
    active = state.active,
    generation = activeGeneration,
    expectedTarget = target(),
    yoloRequested = $('request-yolo').checked,
    context = $('open-context').value;
  const modelInput = $('open-model').value;
  const requestedModel = requestedStartupModel(modelInput);
  const saved = params.saved;
  const selected = saved?.session;
  if (
    online &&
    state.phase === 'idle' &&
    state.connected &&
    selected &&
    active &&
    !yoloRequested &&
    context === 'inherit' &&
    requestedModel === null &&
    active.rowId === selected.rowId &&
    active.agentProfileId === selected.agentProfileId &&
    active.sessionId === selected.agentSessionId &&
    active.cwd === selected.workspace
  ) {
    if (savedHistory) closeSavedHistory();
    $('prompt').focus({ preventScroll: true });
    return;
  }
  const checkTarget = () => {
    if (generation !== activeGeneration || !sameActive(active, state.active))
      throw new Error('会話が切り替わったため、開始を中止しました。');
    if ($('open-model').value !== modelInput) throw new Error('モデルの入力が変わったため、開始を中止しました。');
  };
  $('editor-text').disabled = true;
  try {
    await flushEditor();
    clearError();
    checkTarget();
    const destination = params.cwd || saved?.workspace || '作業場所不明';
    if (
      yoloRequested &&
      !(await askConfirmation(
        `対象: ${saved ? saved.name : '新しい会話'}\n作業場所: ${destination}\n\nこの会話の Copilot CLI に --yolo を指定します。ファイルの変更、コマンドの実行、通信などが確認なしで行われる可能性があります。組織ポリシー等による承認は残る場合があります。この会話で要求しますか？`
      ))
    )
      return;
    checkTarget();
    $('request-yolo').checked = false;
    const body = {
      target: expectedTarget,
      ...(saved ? { session: saved.session } : { cwd: params.cwd }),
      context,
      yoloRequested,
      ...(requestedModel ? { model: requestedModel } : {}),
      ...(yoloRequested ? { yoloConsent: 'request-cli-yolo' } : {})
    };
    for (let attempt = 0; attempt < 5; attempt++) {
      checkTarget();
      try {
        await api('/api/open', body);
      } catch (error) {
        if (!error.status)
          throw new Error('会話の開始結果を確認できません。再試行する前に会話一覧と現在の状態を確認してください。');
        // The previous active session may have closed before a terminal
        // failure response. Recheck the old target only for a confirmation
        // that can lead to a new request.
        if (!saved || !['directory_changed', 'agent_deletion_review', 'branch_changed'].includes(error.details?.kind))
          throw error;
        checkTarget();
        if (error.details?.kind === 'directory_changed') {
          if (
            !(await askConfirmation(
              `保存済みの作業場所を確認してください。\n${error.details.path}\nこのフォルダーで会話を再開しますか？`
            ))
          )
            return;
          body.confirmedDirectory = error.details.current;
        } else if (error.details?.kind === 'agent_deletion_review') {
          const status =
            error.details.status === 'removed_from_list'
              ? 'エージェントは以前、一覧から削除したと応答しています。'
              : '以前の削除結果は未確認です。';
          if (
            !(await askConfirmation(
              `${status}\n再開すると、エージェントによって会話が再表示されたり、再開が拒否されたりする可能性があります。アプリ側の履歴は保持されています。再開しますか？`
            ))
          )
            return;
          body.confirmedAgentDeletionAttempt = error.details.attemptId;
        } else if (error.details?.kind === 'branch_changed') {
          if (
            !(await askConfirmation(
              `ブランチが変更されています。\n${error.details.recorded ?? '不明'} → ${error.details.current ?? '不明'}\n続行しますか？`
            ))
          )
            return;
          body.confirmedBranch = error.details.current;
        } else throw error;
        continue;
      }
      directory = '';
      if ($('open-model').value === modelInput) $('open-model').value = '';
      try {
        await refreshState();
      } catch {
        throw new Error('会話の開始後の状態を確認できません。再試行する前に会話一覧と現在の状態を確認してください。');
      }
      return;
    }
    throw new Error('作業場所を再確認してください。');
  } finally {
    if (editor === previousEditor) $('editor-text').disabled = !!editor?.blocked;
  }
}

$('workspace-form').addEventListener(
  'submit',
  guard(async (event) => {
    event.preventDefault();
    clearError();
    preview = await api('/api/workspaces/preview', { path: $('workspace-path').value });
    $('workspace-resolved').textContent = preview.canonicalPath;
    $('workspace-confirmation').hidden = false;
  })
);
$('workspace-path').addEventListener('input', () => {
  preview = null;
  $('workspace-confirmation').hidden = true;
});
$('workspace-approve').addEventListener(
  'click',
  guard(async () => {
    if (!preview) return;
    await api('/api/workspaces', { path: $('workspace-path').value, confirmation: preview });
    preview = null;
    $('workspace-confirmation').hidden = true;
    await refreshState();
  })
);
$('new-session').addEventListener(
  'click',
  guard(async () => {
    const workspace = state.workspaces.find((item) => String(item.id) === $('workspaces').value);
    if (workspace) await openSession({ cwd: workspace.path });
  })
);
$('load-older').addEventListener(
  'click',
  guard(async () => {
    if (!historyBefore || !state.active?.rowId) return;
    const session = target(),
      historyTarget = { ...state.active },
      rowId = state.active.rowId,
      before = historyBefore,
      through = historyThrough;
    const page = await prepareOlderPage(
      () => api(historyUrl(historyTarget, before, through)),
      () =>
        target()?.sessionId === session.sessionId &&
        target()?.epoch === session.epoch &&
        state.active?.rowId === rowId &&
        state.active?.agentProfileId === historyTarget.agentProfileId &&
        historyBefore === before &&
        historyThrough === through
    );
    if (!page) return;
    validateHistoryPage(page, { before, through });
    if (timelineRows.length + page.records.length > 5000) throw new Error('一度に表示できる履歴は 5000 件までです。');
    timelineRows = [...page.records, ...timelineRows];
    historyBefore = page.nextBefore;
    renderMessages();
  })
);
$('export-history').addEventListener(
  'click',
  guard(async () => {
    const session = target(),
      active = { ...state.active };
    if (!session) return;
    const identity = historyIdentity(active),
      credential = token;
    const current = () => online && token === credential && sameActive(active, state.active);
    if (
      !(await askConfirmation(
        'この会話のアプリ側記録と、対応形式の参照画像を書き出します。内容に機密情報が含まれる場合があります。Copilot CLI 側のデータ、移行元、バックアップは含まれません。旧形式の未対応の参照は含まれない場合があります。容量上限を超える場合や画像を確認できない場合は中止します。'
      ))
    )
      return;
    if (!current()) throw new Error('会話が切り替わったため、書き出しを中止しました。');
    const response = await requestApi('/api/history/export', {
      method: 'POST',
      cache: 'no-store',
      headers: { 'X-Copilot-Local-Token': credential, 'Content-Type': 'application/json' },
      body: JSON.stringify(identity)
    });
    if (!response.ok) {
      const value = await response.json().catch(() => ({}));
      throw new Error(value.error || `HTTP ${response.status}`);
    }
    const rawLength = response.headers.get('content-length');
    const expected = rawLength && /^\d+$/.test(rawLength) ? Number(rawLength) : NaN;
    if (
      !response.body ||
      !/^application\/x-ndjson(?:\s*;|$)/i.test(response.headers.get('content-type') ?? '') ||
      !Number.isSafeInteger(expected) ||
      expected < 1 ||
      expected > 32 * 1024 * 1024
    ) {
      await response.body?.cancel().catch(() => {});
      throw new Error(
        'この画面では 32 MiB を超える履歴を書き出せません。既存画面の通常 JSONL 形式を使用してください。'
      );
    }
    const reader = response.body.getReader(),
      chunks = [];
    let total = 0,
      lastByte = null;
    try {
      while (true) {
        const { value, done } = await reader.read();
        if (!current()) throw new Error('会話が切り替わったため、書き出しを中止しました。');
        if (done) break;
        total += value.length;
        if (total > expected) throw new Error('書き出しの容量が一致しません。');
        if (value.length) lastByte = value[value.length - 1];
        chunks.push(value);
      }
      if (total !== expected || lastByte !== 10) throw new Error('書き出しが途中で終了しました。');
    } catch (error) {
      await reader.cancel().catch(() => {});
      throw error;
    }
    const blob = new Blob(chunks, { type: 'application/x-ndjson' });
    const url = URL.createObjectURL(blob),
      link = document.createElement('a');
    link.href = url;
    link.download = 'acp-local-ide-history.jsonl';
    link.click();
    setTimeout(() => URL.revokeObjectURL(url), 60000);
  })
);
$('save-agent-replay').addEventListener(
  'click',
  guard(async () => {
    if (agentReplayBusy || !online || !state.active?.agentReplayNotMerged) return;
    const active = { ...state.active },
      session = target(),
      credential = token;
    const current = () =>
      online && token === credential && sameActive(active, state.active) && !!state.active?.agentReplayNotMerged;
    if (
      !(await askConfirmation(
        'エージェントが今回の再開時に返した通知を JSONL で保存します。ローカル履歴との照合や統合は行っていません。会話本文、画像、ツール出力などの機密情報を含む場合があります。会話の切替・終了後はこの一時データを再取得できません。続けますか?'
      ))
    )
      return;
    if (!current()) throw new Error('会話または認証が変わったため、書き出しを中止しました。');
    agentReplayBusy = true;
    render();
    try {
      const blob = await fetchAgentReplay({ credential, target: session, current });
      if (!current()) throw new Error('会話または認証が変わったため、書き出しを中止しました。');
      const url = URL.createObjectURL(blob),
        link = document.createElement('a');
      link.href = url;
      link.download = 'acp-local-ide-agent-replay.jsonl';
      link.click();
      setTimeout(() => URL.revokeObjectURL(url), 60000);
    } finally {
      agentReplayBusy = false;
      render();
    }
  })
);
$('store-agent-replay').addEventListener(
  'click',
  guard(async () => {
    if (agentReplayStoreBusy || !online || !state.active?.agentReplayNotMerged) return;
    const active = { ...state.active },
      session = target(),
      credential = token;
    const current = () =>
      online && token === credential && sameActive(active, state.active) && !!state.active?.agentReplayNotMerged;
    agentReplayStoreBusy = true;
    render();
    try {
      const result = await saveReplayCapture({
        target: session,
        credential,
        current,
        confirm: askConfirmation,
        request: (path, body, secret) => api(path, body, secret)
      });
      if (!result.cancelled)
        $('replay-comparison-status').textContent = result.alreadySaved
          ? '同じ再生は既に SQLite に保存されています。'
          : '再生を SQLite に保存しました。';
    } finally {
      agentReplayStoreBusy = false;
      render();
    }
  })
);
$('manage-saved-replays').addEventListener(
  'click',
  guard(() => {
    const edit = sessionEdit,
      row = currentSessionEdit(),
      credential = token;
    if (!online || !row) return;
    const current = () => online && token === credential && sessionEdit === edit && !!currentSessionEdit();
    const identity = historyIdentity({
      rowId: row.id,
      agentProfileId: row.agentProfileId,
      sessionId: row.agentSessionId
    });
    replayLibrary.open({ identity, credential, current });
  })
);
$('saved-history-replays').addEventListener(
  'click',
  guard(() => {
    const view = savedHistory,
      credential = token;
    if (!online || !view || !savedHistoryCurrent(view)) return;
    const current = () => online && token === credential && savedHistoryCurrent(view);
    replayLibrary.open({ identity: historyIdentity(view.target), credential, current });
  })
);
$('compare-agent-replay').addEventListener(
  'click',
  guard(async () => {
    if (agentReplayCompareBusy || !online || !state.active?.agentReplayNotMerged) return;
    const active = { ...state.active },
      session = target(),
      credential = token;
    const current = () =>
      online && token === credential && sameActive(active, state.active) && !!state.active?.agentReplayNotMerged;
    agentReplayCompareBusy = true;
    $('replay-comparison-status').textContent = '比較中…';
    render();
    try {
      const message = await compareReplayText({
        request: (body) => api('/api/history/compare-agent-replay', body, credential),
        target: session,
        current
      });
      if (current()) $('replay-comparison-status').textContent = message;
    } catch (error) {
      if (current()) $('replay-comparison-status').textContent = error?.message || '履歴を比較できませんでした。';
    } finally {
      if ($('replay-comparison-status').textContent === '比較中…') $('replay-comparison-status').textContent = '';
      agentReplayCompareBusy = false;
      render();
    }
  })
);
$('recover-agent-replay').addEventListener(
  'click',
  guard(async () => {
    if (agentReplayRecoverBusy || !online || state.phase !== 'idle' || !state.active?.agentReplayNotMerged) return;
    const active = { ...state.active },
      session = target(),
      credential = token;
    const current = () =>
      online &&
      token === credential &&
      state.phase === 'idle' &&
      sameActive(active, state.active) &&
      !!state.active?.agentReplayNotMerged;
    agentReplayRecoverBusy = true;
    $('replay-comparison-status').textContent = '復旧可能か確認中…';
    render();
    try {
      const result = await recoverReplaySuffix({
        target: session,
        credential,
        current,
        confirm: askConfirmation,
        request: (path, body, authorization) => api(path, body, authorization)
      });
      if (current())
        $('replay-comparison-status').textContent = result.cancelled
          ? '復旧を取り消しました。'
          : result.added
            ? `${result.added} 件の通知を履歴に追加しました。`
            : '今回の再生に追加できる通知はありません。';
    } catch (error) {
      if (current()) $('replay-comparison-status').textContent = error?.message || '復旧できませんでした。';
    } finally {
      if ($('replay-comparison-status').textContent === '復旧可能か確認中…')
        $('replay-comparison-status').textContent = '';
      agentReplayRecoverBusy = false;
      render();
    }
  })
);
$('view-agent-replay').addEventListener(
  'click',
  guard(() => {
    if (!online || !state.active?.agentReplayNotMerged) return;
    const active = { ...state.active },
      session = target(),
      credential = token;
    const current = () =>
      online && token === credential && sameActive(active, state.active) && !!state.active?.agentReplayNotMerged;
    replayViewer.open({ target: session, credential, current });
  })
);
async function sendPrompt() {
  const text = $('prompt').value,
    session = target(),
    active = state.active,
    submittedAttachments = attachments;
  if (!text.trim() && !submittedAttachments.length && !references.length) return;
  const selectedReferences = references.map(({ workspaceId, path, version }) => ({ workspaceId, path, version }));
  const selectedImages = attachmentIdentity(submittedAttachments);
  const same =
    pendingSubmission?.text === text &&
    pendingSubmission?.sessionId === session.sessionId &&
    pendingSubmission?.epoch === session.epoch &&
    JSON.stringify(pendingSubmission?.references || []) === JSON.stringify(selectedReferences) &&
    JSON.stringify(pendingSubmission?.images || []) === JSON.stringify(selectedImages);
  if (pendingSubmission && !same)
    throw new Error('前の送信結果が未確認です。元の内容で再確認するか、会話状態を確認してください。');
  const submission = pendingSubmission || {
    text,
    sessionId: session.sessionId,
    epoch: session.epoch,
    operationId: crypto.randomUUID(),
    references: selectedReferences,
    images: selectedImages
  };
  pendingSubmission = submission;
  rememberPending();
  const body = {
    target: session,
    text,
    operationId: submission.operationId,
    references: submission.references || [],
    images: submittedAttachments.map(({ mimeType, data }) => ({ mimeType, data })),
    ...(submission.confirmedBranch ? { confirmedBranch: submission.confirmedBranch } : {})
  };
  try {
    let result;
    try {
      result = await api('/api/prompt', body);
    } catch (error) {
      if (error.details?.kind !== 'branch_changed') throw error;
      const confirmed = await askConfirmation(
        `ブランチが変更されています。\n${error.details.recorded ?? '不明'} → ${error.details.current ?? '不明'}\n送信しますか？`
      );
      if (pendingSubmission !== submission) return;
      if (!confirmed) {
        pendingSubmission = null;
        rememberPending();
        return;
      }
      submission.confirmedBranch = error.details.current;
      rememberPending();
      result = await api('/api/prompt', { ...body, confirmedBranch: submission.confirmedBranch });
    }
    if (result.alreadyRecorded)
      showError(new Error('同じ操作は既に記録されています。実行結果を会話で確認してください。'));
    const stillCurrent =
      target()?.sessionId === session.sessionId &&
      target()?.epoch === session.epoch &&
      state.active?.agentProfileId === active.agentProfileId;
    if (stillCurrent && $('prompt').value === text) {
      $('prompt').value = '';
      promptDrafts.delete(activeDraftIdentity(state.active));
      clearMentions();
    }
    if (stillCurrent && JSON.stringify(references) === JSON.stringify(submission.references || [])) {
      references = [];
      rememberReferences();
      renderReferences();
    }
    if (stillCurrent && attachments === submittedAttachments) setAttachments([]);
    pendingSubmission = null;
    rememberPending();
  } catch (error) {
    if (['reference_changed', 'command_rejected'].includes(error.details?.kind)) {
      pendingSubmission = null;
      rememberPending();
      throw error;
    }
    $('clear-pending').hidden = false;
    throw new Error(`${error.message} 同じ内容で再送すると同じ操作 ID で確認します。`);
  }
}
$('prompt-form').addEventListener(
  'submit',
  guard(async (event) => {
    event.preventDefault();
    if (composing || attachmentReading || !state.active || !online || state.phase !== 'idle') return;
    await submissionGuard.run(sendPrompt);
  })
);
$('attachment-input').addEventListener(
  'change',
  guard(async (event) => {
    const files = [...event.target.files];
    event.target.value = '';
    await addAttachments(files);
  })
);
$('prompt').addEventListener(
  'paste',
  guard(async (event) => {
    const files = [...(event.clipboardData?.items || [])]
      .filter((item) => item.kind === 'file' && item.type.startsWith('image/'))
      .map((item) => item.getAsFile())
      .filter(Boolean);
    if (files.length) {
      event.preventDefault();
      await addAttachments(files);
    }
  })
);
$('prompt-form').addEventListener('dragover', (event) => {
  if ([...(event.dataTransfer?.types || [])].includes('Files')) event.preventDefault();
});
$('prompt-form').addEventListener(
  'drop',
  guard(async (event) => {
    const files = [...(event.dataTransfer?.files || [])];
    if (files.length) {
      event.preventDefault();
      await addAttachments(files);
    }
  })
);
$('cancel').addEventListener(
  'click',
  guard(() => api('/api/cancel', { target: target() }))
);
$('clear-pending').addEventListener(
  'click',
  guard(async () => {
    await discardPendingSubmission({
      guard: submissionGuard,
      current: () => pendingSubmission,
      confirm: () => askConfirmation('前の送信は既に実行された可能性があります。未確認の操作 ID を破棄しますか？'),
      discard: () => {
        pendingSubmission = null;
        rememberPending();
      }
    });
  })
);
$('prompt').addEventListener('compositionstart', () => {
  composing = true;
  clearMentions();
});
$('prompt').addEventListener('compositionend', () => {
  composing = false;
  scheduleMentions();
});
$('prompt').addEventListener('input', (event) => {
  const identity = activeDraftIdentity(state.active);
  if (identity) {
    if ($('prompt').value) promptDrafts.set(identity, $('prompt').value);
    else promptDrafts.delete(identity);
  }
  renderCommands();
  if (!composing && !event.isComposing) scheduleMentions();
});

function selectedWorkspace() {
  return state.workspaces.find((item) => String(item.id) === $('workspaces').value);
}
function editorBody(item = editor) {
  return { target: item.session, workspaceId: item.workspaceId, path: item.path };
}
function editorKey(item) {
  return draftKey('file', item.active, item.workspaceId, item.path);
}
function localBackup(item) {
  try {
    sessionStorage.setItem(
      editorKey(item),
      JSON.stringify({ text: $('editor-text').value, revision: item.revision, baseVersion: item.baseVersion })
    );
  } catch {
    $('draft-status').textContent = 'このタブの一時保存に失敗しました。下書きの保存結果を確認してください。';
  }
}
function showDiskConflict(item, file) {
  if (editor !== item) return;
  item.reviewedDiskVersion = file.version;
  $('disk-content').textContent = file.text;
  $('disk-conflict').hidden = false;
  $('draft-status').textContent = 'ディスク上の内容が変わりました。内容を確認してください。下書きは保持されています。';
}

async function flushEditor() {
  clearTimeout(editorTimer);
  const item = editor;
  if (!item) return;
  if (item.blocked) throw new Error('未保存内容の復元を確認してください。');
  if (item.writing) {
    await item.writing;
    return flushEditor();
  }
  const text = $('editor-text').value;
  if (item.persistedText === text && item.revision !== null) return;
  if (item.persistedText === text && !item.isNew) return;
  $('draft-status').textContent = '下書きを保存中…';
  item.writing = api('/api/drafts/write', {
    ...editorBody(item),
    text,
    baseVersion: item.baseVersion,
    expectedRevision: item.revision
  });
  try {
    const draft = await item.writing;
    item.revision = draft.revision;
    item.persistedText = text;
    if (editor === item) {
      if ($('editor-text').value === text) {
        sessionStorage.removeItem(editorKey(item));
        $('draft-status').textContent = '下書きを保存しました。';
      } else localBackup(item);
    }
  } catch (error) {
    if (editor === item) {
      item.blocked = true;
      item.recovery = { text: $('editor-text').value, revision: item.revision, baseVersion: item.baseVersion };
      $('recover-draft').hidden = false;
      $('editor-text').disabled = true;
      $('draft-status').textContent = '下書きが競合したか保存に失敗しました。このタブの内容は保持されています。';
    }
    throw error;
  } finally {
    item.writing = null;
  }
  if (editor === item && $('editor-text').value !== item.persistedText) await flushEditor();
}

async function openEditor(path, isNew = false, searchLocation = null) {
  const request = ++editorOpenGeneration;
  const workspace = selectedWorkspace(),
    session = target(),
    active = state.active;
  if (!workspace || !session || !path) throw new Error('会話と作業場所を選択してください。');
  const current = () =>
    request === editorOpenGeneration &&
    sameActive(active, state.active) &&
    selectedWorkspace()?.id === workspace.id &&
    (!searchLocation || searchLocation.current());
  await flushEditor();
  if (!current()) return;
  const body = { target: session, workspaceId: workspace.id, path };
  const file = isNew ? null : await api('/api/files/read', body);
  const { draft } = await api('/api/drafts/read', body);
  if (!current()) return;
  const item = {
    session,
    active,
    workspaceId: workspace.id,
    path,
    isNew: isNew && !file,
    baseVersion: draft ? draft.baseVersion : (file?.version ?? null),
    revision: draft?.revision ?? null,
    persistedText: draft?.text ?? file?.text ?? null,
    blocked: false,
    writing: null,
    recovery: null,
    reviewedDiskVersion: null
  };
  let text = item.persistedText ?? '';
  try {
    const local = JSON.parse(sessionStorage.getItem(editorKey(item)) || 'null');
    if (local && typeof local.text === 'string' && local.text !== text) {
      item.recovery = local;
      item.blocked = true;
      $('recover-draft').hidden = false;
    } else $('recover-draft').hidden = true;
  } catch {
    $('recover-draft').hidden = true;
  }
  editor = item;
  $('editor').hidden = false;
  $('editor-text').disabled = item.blocked;
  $('editor-title').textContent = path;
  $('editor-text').value = text;
  $('disk-conflict').hidden = true;
  $('disk-content').textContent = '';
  $('draft-status').textContent = item.blocked
    ? 'このタブに未保存内容があります。復元するか内容を確認してください。'
    : 'ファイルを開きました。';
  if (draft && file && draft.baseVersion !== file.version) showDiskConflict(item, file);
  if (searchLocation && file && current()) {
    const position = searchLineOffset({
      diskText: file.text,
      displayedText: $('editor-text').value,
      actualVersion: file.version,
      expectedVersion: searchLocation.fileVersion,
      line: searchLocation.line
    });
    if (position.status === 'ready' && !item.blocked && !item.reviewedDiskVersion) {
      positionSearchLine($('editor-text'), searchLocation.line, position.offset, searchLocation.shouldFocus());
      $('draft-status').textContent = `検索結果の ${searchLocation.line} 行目にカーソルを移しました。`;
    } else {
      $('draft-status').textContent +=
        position.status === 'changed'
          ? ' 検索後にファイルが変わったため行へ移動していません。再検索してください。'
          : ' 検索結果は保存済みファイルの行です。下書きの確認が必要なため行へ移動していません。';
    }
  }
  if (isNew && !draft) await flushEditor();
}

$('recover-draft').addEventListener(
  'click',
  guard(async () => {
    const item = editor;
    if (!item?.recovery) return;
    if (!(await askConfirmation('このタブの内容で現在の保存済み下書きを置き換えますか？')) || editor !== item) return;
    const latest = await api('/api/drafts/read', editorBody(item));
    if (editor !== item) return;
    const recovery = item.recovery;
    item.revision = latest.draft?.revision ?? null;
    item.baseVersion = recovery.baseVersion ?? null;
    item.persistedText = latest.draft?.text ?? null;
    $('editor-text').value = recovery.text;
    item.recovery = null;
    item.blocked = false;
    $('recover-draft').hidden = true;
    $('editor-text').disabled = false;
    localBackup(item);
    await flushEditor();
  })
);
$('rebase-draft').addEventListener(
  'click',
  guard(async () => {
    const item = editor;
    if (!item?.reviewedDiskVersion || item.blocked) return;
    const confirmationVersion = item.reviewedDiskVersion;
    if (
      !(await askConfirmation(
        '表示したディスク版に、現在の下書き全体を適用する準備をします。実際の保存は次の操作です。続けますか？'
      )) ||
      editor !== item ||
      item.reviewedDiskVersion !== confirmationVersion
    )
      return;
    $('editor-text').disabled = true;
    try {
      await flushEditor();
      const reviewedVersion = item.reviewedDiskVersion;
      const file = await api('/api/files/read', editorBody(item));
      if (editor !== item) return;
      if (file.version !== reviewedVersion) {
        showDiskConflict(item, file);
        throw new Error('確認後にディスク上の内容が再び変更されました。もう一度確認してください。');
      }
      const text = $('editor-text').value;
      const draft = await api('/api/drafts/write', {
        ...editorBody(item),
        text,
        baseVersion: file.version,
        expectedRevision: item.revision
      });
      if (editor !== item) return;
      item.baseVersion = file.version;
      item.revision = draft.revision;
      item.persistedText = text;
      item.isNew = false;
      item.reviewedDiskVersion = null;
      $('disk-conflict').hidden = true;
      $('disk-content').textContent = '';
      clearError();
      $('draft-status').textContent =
        '下書きの対象を確認したディスク版に更新しました。ファイルに反映するには保存してください。';
    } finally {
      if (editor === item) $('editor-text').disabled = item.blocked;
    }
  })
);
$('editor-text').addEventListener('input', () => {
  if (!editor) return;
  localBackup(editor);
  $('draft-status').textContent = '未保存の変更があります。';
  clearTimeout(editorTimer);
  editorTimer = setTimeout(() => flushEditor().catch(showError), 400);
});
$('save-file').addEventListener(
  'click',
  guard(async () => {
    const item = editor;
    if (!item) return;
    await flushEditor();
    if (editor !== item || item.revision === null) throw new Error('先に下書きを保存してください。');
    const text = $('editor-text').value,
      revision = item.revision;
    let result;
    try {
      result = await api('/api/files/save', { ...editorBody(item), revision });
    } catch (error) {
      if (['file_changed', 'file_exists'].includes(error.details?.kind)) {
        try {
          showDiskConflict(item, await api('/api/files/read', editorBody(item)));
        } catch {
          /* Keep the original conflict and draft. */
        }
      }
      throw error;
    }
    if (editor !== item) return;
    if (item.revision !== revision || $('editor-text').value !== text) {
      $('draft-status').textContent =
        '以前の内容を保存しました。新しい編集内容は下書きに残っています。ファイルを再確認してください。';
      return;
    }
    const updated = await api('/api/drafts/write', {
      ...editorBody(item),
      text,
      baseVersion: result.version,
      expectedRevision: revision
    });
    if (editor !== item) return;
    item.baseVersion = result.version;
    item.revision = updated.revision;
    item.persistedText = text;
    item.isNew = false;
    clearError();
    $('draft-status').textContent = 'ファイルを保存しました。下書きも保持しています。';
  })
);
$('reference-file').addEventListener(
  'click',
  guard(async () => {
    const item = editor;
    if (!item) return;
    const file = await api('/api/files/read', editorBody(item));
    if (editor !== item) return;
    addReference(item.workspaceId, item.path, file.version);
    $('draft-status').textContent = '保存済みファイルへの参照を追加しました。未保存の下書き本文は含まれません。';
  })
);
$('delete-draft').addEventListener(
  'click',
  guard(async () => {
    const item = editor;
    if (!item) return;
    if (item.blocked) throw new Error('競合した下書きを確認してから削除してください。');
    $('editor-text').disabled = true;
    $('delete-draft').disabled = true;
    try {
      await flushEditor();
      if (editor !== item) return;
      const revision = item.revision;
      if (revision === null) {
        $('draft-status').textContent = '保存された下書きはありません。';
        return;
      }
      if (
        !(await askConfirmation(
          `「${item.path}」のアプリ内下書きを削除します。このタブの一時コピーも削除します。保存済みファイル、ほかのタブ、移行元とバックアップは残ります。SQLite や OS 上のコピーの完全消去は保証されません。`
        ))
      )
        return;
      if (editor !== item || item.revision !== revision) return;
      await api('/api/drafts/delete', { ...editorBody(item), revision });
      if (editor !== item) return;
      let cleared = true;
      try {
        sessionStorage.removeItem(editorKey(item));
      } catch {
        cleared = false;
      }
      editor = null;
      $('editor').hidden = true;
      clearError();
      if (!cleared) throw new Error('下書きはアプリから削除されましたが、このタブの一時コピーを消去できませんでした。');
    } finally {
      $('delete-draft').disabled = false;
      if (editor === item) $('editor-text').disabled = item.blocked;
    }
  })
);

async function listFiles(after = null) {
  const workspace = selectedWorkspace(),
    session = target(),
    active = state.active;
  if (!workspace || !session) throw new Error('会話と作業場所を選択してください。');
  const path = directory;
  const page = await api('/api/files/list', { target: session, workspaceId: workspace.id, path, after, limit: 100 });
  if (!sameActive(active, state.active) || selectedWorkspace()?.id !== workspace.id || directory !== path) return;
  if (!after) $('files').replaceChildren();
  for (const entry of page.entries) {
    const button = element(
      'button',
      `${entry.kind === 'directory' ? '📁' : entry.kind === 'file' ? '📄' : '↪'} ${entry.name}`
    );
    button.type = 'button';
    button.disabled = !['directory', 'file'].includes(entry.kind);
    const next = path ? `${path}/${entry.name}` : entry.name;
    if (entry.kind === 'directory')
      button.addEventListener(
        'click',
        guard(async () => {
          directory = next;
          await listFiles();
        })
      );
    if (entry.kind === 'file')
      button.addEventListener(
        'click',
        guard(() => openEditor(next))
      );
    $('files').append(button);
  }
  if (page.nextAfter) {
    const more = element('button', 'さらに表示');
    more.type = 'button';
    more.addEventListener(
      'click',
      guard(async () => {
        more.remove();
        await listFiles(page.nextAfter);
      })
    );
    $('files').append(more);
  }
  if (page.unsupportedNames)
    $('files').append(element('p', `表示できないファイル名: ${page.unsupportedNames} 件`, 'muted'));
  $('file-directory').textContent = path || '/';
  $('parent-directory').disabled = !path;
}
$('refresh-files').addEventListener(
  'click',
  guard(() => listFiles())
);
$('parent-directory').addEventListener(
  'click',
  guard(async () => {
    directory = directory.split('/').slice(0, -1).join('/');
    await listFiles();
  })
);
$('workspaces').addEventListener(
  'change',
  guard(async () => {
    const next = $('workspaces').value,
      previous = editor ? String(editor.workspaceId) : selectedWorkspaceValue;
    try {
      await flushEditor();
    } catch (error) {
      $('workspaces').value = previous;
      throw error;
    }
    selectedWorkspaceValue = next;
    editor = null;
    $('editor').hidden = true;
    directory = '';
    $('files').replaceChildren();
    clearSearch();
    clearReview();
    clearMentions();
    clearDiscovery();
    syncGoalContext();
    render();
  })
);
$('new-file-form').addEventListener(
  'submit',
  guard(async (event) => {
    event.preventDefault();
    await openEditor($('new-file-path').value, true);
  })
);

function cancelFileSearch() {
  const job = activeSearch;
  activeSearch = null;
  $('search-cancel').hidden = true;
  if (!job) return;
  job.controller.abort();
  void api('/api/files/search/cancel', { target: job.target, searchId: job.id }).catch(() => {});
}
function clearSearch() {
  cancelFileSearch();
  searchMore = null;
  $('search-more').hidden = true;
  searchCount = 0;
  searchIncomplete = false;
  searchSkipped = 0;
  $('search-results').replaceChildren();
  $('search-status').textContent = '';
}
async function searchFiles(append = false) {
  const workspace = selectedWorkspace(),
    session = target();
  if (!workspace || !session) throw new Error('会話と作業場所を選択してください。');
  const query = $('search-query').value,
    mode = $('search-mode').value;
  if (!query.trim()) throw new Error('検索語を入力してください。');
  const after = append ? searchMore : null;
  cancelFileSearch();
  if (!append) {
    $('search-results').replaceChildren();
    searchMore = null;
    $('search-more').hidden = true;
    searchCount = 0;
    searchIncomplete = false;
    searchSkipped = 0;
  }
  const job = { id: crypto.randomUUID(), target: session, controller: new AbortController() };
  const credential = token;
  const current = () =>
    activeSearch === job &&
    token === credential &&
    target()?.sessionId === session.sessionId &&
    target()?.epoch === session.epoch &&
    selectedWorkspace()?.id === workspace.id &&
    $('search-query').value === query &&
    $('search-mode').value === mode;
  activeSearch = job;
  $('search-cancel').hidden = false;
  $('search-status').textContent = '検索中…';
  try {
    const page = await api(
      '/api/files/search',
      { target: session, workspaceId: workspace.id, searchId: job.id, query, mode, after, limit: 50 },
      credential,
      job.controller.signal
    );
    if (!current()) return;
    if (
      !page ||
      !Array.isArray(page.results) ||
      page.results.length > 50 ||
      page.results.some(
        (result) =>
          !result ||
          typeof result.path !== 'string' ||
          (mode === 'content' &&
            (!Number.isSafeInteger(result.line) ||
              result.line < 1 ||
              result.line > 1024 * 1024 ||
              typeof result.snippet !== 'string' ||
              typeof result.fileVersion !== 'string' ||
              !/^[a-f0-9]{64}$/.test(result.fileVersion))) ||
          (mode === 'name' && (result.line !== null || result.snippet !== null || result.fileVersion != null))
      )
    ) {
      throw new Error('ファイル検索の結果を確認できません。');
    }
    for (const result of page.results) {
      const path = visiblePermissionText(result.path).replace(/\n/g, '\\n').replace(/\t/g, '\\t');
      const label = result.line ? `${path}:${result.line}\n${visiblePermissionText(result.snippet)}` : path;
      const button = element('button', label);
      button.type = 'button';
      const location =
        result.line === null
          ? null
          : {
              line: result.line,
              fileVersion: result.fileVersion,
              current: () =>
                button.isConnected &&
                target()?.sessionId === session.sessionId &&
                target()?.epoch === session.epoch &&
                selectedWorkspace()?.id === workspace.id &&
                $('search-query').value === query &&
                $('search-mode').value === mode,
              shouldFocus: () => document.activeElement === button
            };
      button.addEventListener(
        'click',
        guard(() => openEditor(result.path, false, location))
      );
      $('search-results').append(button);
    }
    searchMore = page.nextAfter;
    $('search-more').hidden = !searchMore;
    searchCount += page.results.length;
    searchIncomplete ||= page.incomplete;
    searchSkipped += page.skippedFiles;
    $('search-status').textContent =
      `${searchCount} 件を表示。${searchIncomplete ? '制限または読み取れない場所があり、検索は一部のみです。' : ''}${searchSkipped ? ` 各ページで延べ ${searchSkipped} 件を確認できませんでした。` : ''}`;
  } catch (error) {
    if (!current()) return;
    if (error.details?.kind === 'search_cursor_changed') {
      searchMore = null;
      $('search-more').hidden = true;
      $('search-status').textContent = error.message;
    }
    if (error.name !== 'AbortError') throw error;
  } finally {
    if (activeSearch === job) {
      activeSearch = null;
      $('search-cancel').hidden = true;
      if (token !== credential) {
        searchMore = null;
        $('search-more').hidden = true;
        $('search-status').textContent = '認証が更新されました。検索し直してください。';
      }
    }
  }
}
$('search-form').addEventListener(
  'submit',
  guard(async (event) => {
    event.preventDefault();
    await searchFiles();
  })
);
$('search-more').addEventListener(
  'click',
  guard(() => searchFiles(true))
);
$('search-cancel').addEventListener('click', () => {
  cancelFileSearch();
  $('search-status').textContent = '検索を中止しました。';
});
$('search-query').addEventListener('input', clearSearch);
$('search-mode').addEventListener('change', clearSearch);

function clearHistorySearch() {
  historySearchGeneration++;
  historySearchJob?.abort();
  historySearchJob = null;
  historySearchCursor = null;
  historySearchPartial = false;
  historySearchTruncated = false;
  $('history-search-cancel').hidden = true;
  $('history-search-more').hidden = true;
  $('history-search-results').replaceChildren();
  $('history-search-status').textContent = '';
}
async function searchHistory(append = false) {
  const query = $('history-query').value,
    includeBody = $('history-include-body').checked,
    includeArchived = $('history-include-archived').checked;
  if (!query.trim()) throw new Error('検索語を入力してください。');
  const before = append ? historySearchCursor : null;
  historySearchJob?.abort();
  const controller = new AbortController();
  historySearchJob = controller;
  const generation = ++historySearchGeneration;
  if (!append) {
    $('history-search-results').replaceChildren();
    historySearchCursor = null;
    historySearchPartial = false;
    historySearchTruncated = false;
    $('history-search-more').hidden = true;
  }
  $('history-search-cancel').hidden = false;
  $('history-search-status').textContent = '検索中…';
  try {
    const response = await api(
      '/api/history/search',
      { query, includeBody, includeArchived, before, limit: 25 },
      token,
      controller.signal
    );
    if (generation !== historySearchGeneration) return;
    const page = historySearchPageToUi(response, before);
    const results = document.createDocumentFragment();
    for (const { row, selection, historySelection, snippet } of page.sessions) {
      const title = row.alias || row.title || row.sessionId;
      const wrap = element('div', undefined, 'session-row');
      const button = element('button', `${title}\n${row.cwd || ''}${snippet ? `\n${snippet}` : ''}`);
      button.type = 'button';
      button.disabled = !selection;
      button.addEventListener(
        'click',
        guard(() => openSession({ saved: selection }))
      );
      const history = element('button', '履歴');
      history.type = 'button';
      history.disabled = !historySelection;
      history.setAttribute('aria-label', `${title} の保存履歴を閲覧`);
      history.addEventListener(
        'click',
        guard(() => showSavedHistory(historySelection))
      );
      wrap.append(button, history);
      results.append(wrap);
    }
    $('history-search-results').append(results);
    historySearchCursor = page.nextBefore;
    $('history-search-more').hidden = !historySearchCursor;
    historySearchPartial ||= page.partial;
    historySearchTruncated ||= page.truncatedSession;
    $('history-search-status').textContent =
      `${page.sessions.length} 件。${historySearchPartial ? '制限や読み取れない記録があり、一部のみ検索しました。' : ''}${historySearchTruncated ? '上限に達した会話の残りは検索されず、次はそれより古い会話を検索します。' : ''}`;
  } catch (error) {
    if (error.name !== 'AbortError') throw error;
  } finally {
    if (historySearchJob === controller) {
      historySearchJob = null;
      $('history-search-cancel').hidden = true;
    }
  }
}
$('history-search-form').addEventListener(
  'submit',
  guard(async (event) => {
    event.preventDefault();
    await searchHistory();
  })
);
$('history-search-more').addEventListener(
  'click',
  guard(() => searchHistory(true))
);
$('history-search-cancel').addEventListener('click', () => {
  historySearchJob?.abort();
  historySearchJob = null;
  historySearchGeneration++;
  $('history-search-cancel').hidden = true;
  $('history-search-status').textContent = '検索を中止しました。';
});
$('history-query').addEventListener('input', clearHistorySearch);
$('history-include-body').addEventListener('change', clearHistorySearch);
$('history-include-archived').addEventListener('change', clearHistorySearch);

function maybeShowDesktopNotice(notice, viewGeneration) {
  const allowedKind = (kind) =>
    !notificationPreferences || notificationPreferences[kind === 'question' ? 'approval' : kind] === true;
  if (
    !notificationPreferencesReady ||
    !allowedKind(notice.kind) ||
    !desktopEnabled ||
    !document.hidden ||
    !('Notification' in window) ||
    Notification.permission !== 'granted' ||
    notice.read ||
    (['approval', 'question'].includes(notice.kind) && notice.resolved) ||
    !['approval', 'question', 'complete', 'error'].includes(notice.kind)
  ) {
    pendingNotifications.delete(notice.id);
    return;
  }
  const timer = setTimeout(
    () => {
      pendingNotifications.delete(notice.id);
      if (
        viewGeneration !== notificationViewGeneration ||
        shownNotifications.has(notice.id) ||
        !notificationPreferencesReady ||
        !allowedKind(notice.kind) ||
        !desktopEnabled ||
        !document.hidden ||
        Notification.permission !== 'granted'
      )
        return;
      rememberNotice(shownNotifications, notice.id);
      notificationChannel?.postMessage(notice.id);
      const body = {
        approval: '承認を待っています。',
        question: '質問への回答を待っています。',
        complete: '処理が完了しました。',
        error: '処理を確認してください。'
      }[notice.kind];
      try {
        new Notification('acp-local-ide', {
          body,
          ...(notificationPreferences ? { silent: !notificationPreferences.sound } : {})
        });
      } catch {
        /* OS notification delivery is not guaranteed. */
      }
    },
    Math.floor(Math.random() * 150)
  );
  pendingNotifications.set(notice.id, timer);
}
async function refreshNotifications(append = false, notify = false) {
  const generation = ++notificationGeneration,
    before = append ? notificationCursor : null;
  if (append && before === null) return;
  if (!append) notificationPreferencesReady = false;
  if (!append)
    for (const [id, timer] of pendingNotifications) {
      clearTimeout(timer);
      pendingNotifications.set(id, null);
    }
  const viewGeneration = append ? notificationViewGeneration : ++notificationViewGeneration;
  const page = await api('/api/notifications/list', { before, limit: 25 });
  if (generation !== notificationGeneration) return;
  const checked = notificationPage(page, before, append ? notificationRows : []);
  if (
    notificationStoredPreferences &&
    (checked.preferences.revision < notificationStoredPreferences.revision ||
      (checked.preferences.revision === notificationStoredPreferences.revision &&
        JSON.stringify(checked.preferences) !== JSON.stringify(notificationStoredPreferences)))
  ) {
    notificationPreferencesReady = false;
    throw new Error('通知設定の世代を確認できません。');
  }
  notificationRows = checked.notifications;
  desktopEnabled = checked.desktopEnabled;
  notificationStoredPreferences = checked.preferences;
  notificationPreferences = checked.preferences.configured ? checked.preferences.values : null;
  notificationPreferencesReady = true;
  const browserAllowed = 'Notification' in window && Notification.permission === 'granted';
  $('desktop-enable').hidden = desktopEnabled && browserAllowed;
  $('desktop-disable').hidden = !desktopEnabled;
  if (!append) $('notifications').replaceChildren();
  const pending = new Set(pendingNotifications.keys());
  for (const notice of page.notifications) {
    if (!append && (pending.has(notice.id) || (notify && notificationsReady && !knownNotifications.has(notice.id)))) {
      maybeShowDesktopNotice(notice, viewGeneration);
      pending.delete(notice.id);
    }
    rememberNotice(knownNotifications, notice.id);
    const label =
      {
        approval: notice.resolved ? '承認待ち終了' : '承認待ち',
        question: notice.resolved ? '質問への対応終了' : '質問への回答待ち',
        complete: '完了',
        error: '確認が必要'
      }[notice.kind] || '通知';
    const card = element('article', undefined, 'goal-card');
    card.append(
      element(
        'p',
        `${notice.read ? '既読' : '未読'} / ${label}${notice.resolution === 'interrupted' ? '（中断）' : ''}${notice.at ? ` / ${notice.at}` : ''}`
      )
    );
    if (!notice.read) {
      const read = element('button', '既読にする');
      read.type = 'button';
      read.addEventListener(
        'click',
        guard(() => {
          if (viewGeneration !== notificationViewGeneration) return;
          return api('/api/notifications/read', { ids: [notice.id] });
        })
      );
      card.append(read);
    }
    if (!append) for (const id of pending) pendingNotifications.delete(id);
    if (notice.sessionId) {
      const selection = selectNotificationSession(notice, state.sessions || []);
      const open = element('button', '会話を開く');
      open.type = 'button';
      open.disabled = !selection;
      open.addEventListener(
        'click',
        guard(() => {
          if (viewGeneration !== notificationViewGeneration) return;
          const current = selectNotificationSession(notice, state.sessions || []);
          if (!current) throw new Error('通知の会話を確認できません。');
          return openSession({ saved: current });
        })
      );
      card.append(open);
    }
    const remove = element('button', '通知を削除');
    remove.type = 'button';
    remove.addEventListener(
      'click',
      guard(async () => {
        if (
          !(await askConfirmation('この通知を削除しますか？会話記録とバックアップは残ります。')) ||
          viewGeneration !== notificationViewGeneration
        )
          return;
        await api('/api/notifications/delete', { id: notice.id, confirmId: notice.id });
      })
    );
    card.append(remove);
    $('notifications').append(card);
  }
  notificationsReady = true;
  notificationCursor = checked.nextBefore;
  $('notifications-more').hidden = !notificationCursor;
  $('notification-status').textContent = desktopEnabled
    ? browserAllowed
      ? 'アプリのデスクトップ通知: 有効'
      : 'アプリでは有効ですが、このブラウザーでの許可が必要です。'
    : 'アプリのデスクトップ通知: 無効';
}
$('notifications-more').addEventListener(
  'click',
  guard(() => refreshNotifications(true))
);
$('desktop-enable').addEventListener(
  'click',
  guard(async () => {
    if (!('Notification' in window)) throw new Error('このブラウザーはデスクトップ通知に対応していません。');
    if ((await Notification.requestPermission()) !== 'granted')
      throw new Error('ブラウザーで通知が許可されていません。');
    await api('/api/notifications/desktop', { enabled: true });
    await refreshNotifications();
  })
);
$('desktop-disable').addEventListener(
  'click',
  guard(async () => {
    await api('/api/notifications/desktop', { enabled: false });
    await refreshNotifications();
  })
);

function goalValues() {
  return {
    title: $('goal-title').value,
    now: $('goal-now').value,
    blocker: $('goal-blocker').value,
    next: $('goal-next').value
  };
}
function setGoalValues(fields = {}) {
  for (const key of ['title', 'now', 'blocker', 'next']) $(`goal-${key}`).value = fields[key] || '';
}
function saveGoalDraft() {
  if (!goalContext || goalBlocked) return false;
  try {
    sessionStorage.setItem(
      goalContext,
      JSON.stringify({ fields: goalValues(), editing: goalEditing, createId: goalCreateId, dirty: goalDirty })
    );
    return true;
  } catch {
    $('goal-status').textContent = 'このタブの Goal 下書きを保存できませんでした。';
    return false;
  }
}
function syncGoalContext() {
  const session = target(),
    workspace = selectedWorkspace();
  const next = session && workspace ? draftKey('goal', state.active, workspace.id) : '';
  if (next === goalContext) return;
  goalContext = next;
  goalGeneration++;
  goalDraftRevision++;
  goalSaving = null;
  goalEditing = null;
  goalCreateId = null;
  goalDirty = false;
  goalBlocked = false;
  setGoalValues();
  $('goals').replaceChildren();
  $('goal-status').textContent = '';
  if (!next) {
    $('goal-fields').disabled = true;
    return;
  }
  $('goal-fields').disabled = false;
  try {
    const draft = JSON.parse(sessionStorage.getItem(next) || 'null');
    if (draft) {
      setGoalValues(draft.fields);
      goalEditing = draft.editing || null;
      goalCreateId = draft.createId || null;
      goalDirty = !!draft.dirty;
    }
  } catch {
    goalBlocked = true;
    $('goal-fields').disabled = true;
    $('goal-status').textContent = 'このタブの Goal 下書きを読み取れません。保存内容は変更していません。';
  }
  void refreshGoals().catch(showError);
}
async function refreshGoals() {
  const workspace = selectedWorkspace(),
    session = target(),
    context = goalContext,
    active = state.active;
  if (!workspace || !session || !context) return;
  const generation = ++goalGeneration;
  const result = await api('/api/goals/list', { target: session, workspaceId: workspace.id });
  if (generation !== goalGeneration || context !== goalContext) return;
  $('goals').replaceChildren();
  for (const goal of result.goals) {
    const card = element('article', undefined, 'goal-card');
    card.append(element('strong', goal.title));
    card.append(element('pre', `現在: ${goal.now}\n障害: ${goal.blocker}\n次: ${goal.next}`));
    const edit = element('button', '編集');
    edit.type = 'button';
    edit.addEventListener(
      'click',
      guard(async () => {
        const revision = goalDraftRevision,
          saving = goalSaving;
        if (
          (goalDirty || saving) &&
          !(await askConfirmation(
            saving
              ? '保存中の操作は取り消されず、完了する可能性があります。編集中の Goal 下書きを置き換えますか？'
              : '編集中の Goal 下書きを置き換えますか？'
          ))
        )
          return;
        if (
          context !== goalContext ||
          !sameActive(active, state.active) ||
          revision !== goalDraftRevision ||
          saving !== goalSaving
        )
          return;
        goalDraftRevision++;
        goalSaving = null;
        $('goal-fields').disabled = goalBlocked;
        goalEditing = { id: goal.id, revision: goal.revision };
        goalCreateId = null;
        goalDirty = false;
        setGoalValues(goal);
        saveGoalDraft();
        $('goal-status').textContent = '保存済みの Goal を編集中です。';
      })
    );
    const remove = element('button', '削除');
    remove.type = 'button';
    remove.addEventListener(
      'click',
      guard(async () => {
        if (
          !(await askConfirmation(
            'この Goal をアプリの現在のデータから削除しますか？識別子と作業場所の削除記録、移行元とバックアップは残ります。'
          ))
        )
          return;
        if (context !== goalContext || !sameActive(active, state.active)) return;
        await api('/api/goals/delete', {
          target: session,
          workspaceId: workspace.id,
          id: goal.id,
          revision: goal.revision
        });
        if (context === goalContext && sameActive(active, state.active)) await refreshGoals();
      })
    );
    card.append(edit, remove);
    $('goals').append(card);
  }
}
for (const key of ['title', 'now', 'blocker', 'next'])
  $(`goal-${key}`).addEventListener('input', () => {
    goalDraftRevision++;
    goalDirty = true;
    saveGoalDraft();
  });
$('goal-reset').addEventListener(
  'click',
  guard(async () => {
    const context = goalContext,
      active = state.active,
      revision = goalDraftRevision,
      saving = goalSaving;
    if (
      (goalDirty || goalBlocked || saving) &&
      !(await askConfirmation(
        saving
          ? '保存中の操作は取り消されず、完了する可能性があります。このタブの Goal 下書きを破棄しますか？'
          : 'このタブの Goal 下書きを破棄しますか？'
      ))
    )
      return;
    if (
      context !== goalContext ||
      !sameActive(active, state.active) ||
      revision !== goalDraftRevision ||
      saving !== goalSaving
    )
      return;
    goalDraftRevision++;
    goalSaving = null;
    if (goalContext) sessionStorage.removeItem(goalContext);
    goalEditing = null;
    goalCreateId = null;
    goalDirty = false;
    goalBlocked = false;
    setGoalValues();
    $('goal-fields').disabled = !goalContext;
    $('goal-status').textContent = '';
  })
);
$('goal-form').addEventListener(
  'submit',
  guard(async (event) => {
    event.preventDefault();
    const workspace = selectedWorkspace(),
      session = target(),
      context = goalContext,
      active = state.active;
    if (!workspace || !session || !context || goalBlocked || goalSaving)
      throw new Error('会話と作業場所、保存中の操作を確認してください。');
    const fields = goalValues();
    if (!goalEditing && !goalCreateId) goalCreateId = crypto.randomUUID();
    if (!goalEditing && !saveGoalDraft())
      throw new Error('再送時の重複を防ぐため、Goal の下書きを保存してから実行してください。');
    const body = {
      target: session,
      workspaceId: workspace.id,
      id: goalEditing?.id || goalCreateId,
      fields,
      ...(goalEditing ? { revision: goalEditing.revision } : {})
    };
    const attempt = { revision: goalDraftRevision };
    goalSaving = attempt;
    $('goal-fields').disabled = true;
    $('goal-status').textContent = 'Goal を保存中…';
    try {
      await api(goalEditing ? '/api/goals/update' : '/api/goals/create', body);
      if (goalSaving !== attempt || context !== goalContext || goalDraftRevision !== attempt.revision) return;
      if (!sameActive(active, state.active)) {
        $('goal-status').textContent = '以前の会話での保存結果を確認してください。下書きはこのタブに残っています。';
        return;
      }
      sessionStorage.removeItem(context);
      goalEditing = null;
      goalCreateId = null;
      goalDirty = false;
      setGoalValues();
      $('goal-status').textContent = 'Goal を保存しました。';
      await refreshGoals();
    } catch (error) {
      if (goalSaving === attempt && context === goalContext)
        $('goal-status').textContent = '保存結果を確認できません。下書きはこのタブに残っています。';
      throw error;
    } finally {
      if (goalSaving === attempt) {
        goalSaving = null;
        $('goal-fields').disabled = !goalContext || goalBlocked;
      }
    }
  })
);

function clearMentions() {
  mentionGeneration++;
  clearTimeout(mentionTimer);
  $('mention-results').replaceChildren();
  $('mention-status').textContent = '';
  const job = mentionJob;
  mentionJob = null;
  if (job) {
    job.controller.abort();
    void api('/api/files/search/cancel', { target: job.target, searchId: job.id }).catch(() => {});
  }
}
function scheduleMentions() {
  const input = $('prompt'),
    match = mentionAtCaret(input.value, input.selectionStart, input.selectionEnd, composing);
  clearMentions();
  const workspace = selectedWorkspace(),
    session = target();
  if (!match || !workspace || !session || !online) return;
  const generation = mentionGeneration,
    original = input.value;
  $('mention-status').textContent = 'ファイル候補を検索中…';
  mentionTimer = setTimeout(() => {
    const job = { id: crypto.randomUUID(), target: session, controller: new AbortController() };
    mentionJob = job;
    void (async () => {
      try {
        const page = await api(
          '/api/files/search',
          {
            target: session,
            workspaceId: workspace.id,
            searchId: job.id,
            query: match.query,
            mode: 'name',
            after: null,
            limit: 8
          },
          token,
          job.controller.signal
        );
        if (
          generation !== mentionGeneration ||
          input.value !== original ||
          target()?.sessionId !== session.sessionId ||
          target()?.epoch !== session.epoch ||
          selectedWorkspace()?.id !== workspace.id
        )
          return;
        $('mention-status').textContent =
          `${page.results.length} 件の候補${page.incomplete || page.nextAfter ? '（一部のみ）' : ''}`;
        for (const result of page.results) {
          const button = element('button', result.path);
          button.type = 'button';
          button.addEventListener(
            'click',
            guard(async () => {
              if (generation !== mentionGeneration || input.value !== original)
                throw new Error('入力が変わりました。候補を選び直してください。');
              const file = await api('/api/files/read', {
                target: session,
                workspaceId: workspace.id,
                path: result.path
              });
              if (
                generation !== mentionGeneration ||
                input.value !== original ||
                target()?.sessionId !== session.sessionId ||
                target()?.epoch !== session.epoch
              )
                return;
              const updated = removeSelectedMention(input.value, match);
              if (updated === null) return;
              addReference(workspace.id, result.path, file.version);
              input.value = updated;
              const identity = activeDraftIdentity(state.active);
              if (identity) {
                if (updated) promptDrafts.set(identity, updated);
                else promptDrafts.delete(identity);
              }
              clearMentions();
              input.focus();
              input.setSelectionRange(match.start, match.start);
            })
          );
          $('mention-results').append(button);
        }
      } catch (error) {
        if (error.name !== 'AbortError' && generation === mentionGeneration)
          $('mention-status').textContent = 'ファイル候補を取得できませんでした。';
      } finally {
        if (mentionJob === job) mentionJob = null;
      }
    })();
  }, 300);
}

function clearReview() {
  reviewGeneration++;
  $('git-status').textContent = '';
  $('git-files').replaceChildren();
  $('git-diff').textContent = '';
}
$('git-scope').addEventListener('change', () => {
  const branch = $('git-scope').value === 'branch';
  $('git-base').hidden = !branch;
  $('git-base-label').hidden = !branch;
  clearReview();
});
$('git-base').addEventListener('input', clearReview);
$('git-form').addEventListener(
  'submit',
  guard(async (event) => {
    event.preventDefault();
    const workspace = selectedWorkspace(),
      session = target(),
      scope = $('git-scope').value;
    if (!workspace || !session) throw new Error('会話と作業場所を選択してください。');
    const generation = ++reviewGeneration,
      base = scope === 'branch' ? $('git-base').value : null;
    $('git-files').replaceChildren();
    $('git-diff').textContent = '';
    $('git-status').textContent = '変更を確認中…';
    const result = await api('/api/git/review', {
      target: session,
      workspaceId: workspace.id,
      scope,
      base,
      path: null,
      oldPath: null,
      expectedHead: null
    });
    if (
      generation !== reviewGeneration ||
      target()?.sessionId !== session.sessionId ||
      target()?.epoch !== session.epoch ||
      selectedWorkspace()?.id !== workspace.id
    )
      return;
    if (result.reason) {
      $('git-status').textContent = result.reason;
      return;
    }
    $('git-status').textContent =
      `${result.files.length} 件${result.incomplete ? '（一部を表示できません）' : ''}。${scope === 'branch' ? `比較元 ${result.baseCommit?.slice(0, 12)} / HEAD ${result.headCommit?.slice(0, 12)}。` : ''}`;
    const labels = {
      added: '追加',
      modified: '変更',
      deleted: '削除',
      renamed: '名前変更',
      copied: 'コピー',
      conflict: '競合',
      type_changed: '種類変更',
      untracked: '未追跡',
      unknown: '不明'
    };
    for (const file of result.files) {
      const button = element(
        'button',
        `${labels[file.kind] || '不明'}: ${file.oldPath ? `${file.oldPath} → ` : ''}${file.path}`
      );
      button.type = 'button';
      button.addEventListener(
        'click',
        guard(async () => {
          const selectedGeneration = ++reviewGeneration;
          $('git-diff').textContent = '読み込み中…';
          const selected = await api('/api/git/review', {
            target: session,
            workspaceId: workspace.id,
            scope,
            base: scope === 'branch' ? result.baseCommit : null,
            path: file.path,
            oldPath: file.oldPath,
            expectedHead: result.headCommit
          });
          if (
            selectedGeneration !== reviewGeneration ||
            target()?.sessionId !== session.sessionId ||
            target()?.epoch !== session.epoch ||
            selectedWorkspace()?.id !== workspace.id
          )
            return;
          $('git-diff').textContent =
            `${scope === 'untracked' ? '未追跡ファイルの内容\n' : ''}${selected.text ?? selected.reason ?? ''}`;
        })
      );
      $('git-files').append(button);
    }
  })
);

async function initialize() {
  try {
    rememberPending();
    await refreshState();
    await connection.start(token);
    if (token) connection.scheduleRenewal();
  } catch (error) {
    online = false;
    render();
    showError(error);
  }
}
const login = mountLogin({
  document,
  onLogin: async (next) => {
    token = next;
    await initialize();
  },
  onLogout: async () => {
    try {
      await api('/api/auth/logout', {}, token, AbortSignal.timeout(10000));
    } catch (error) {
      if (error.status !== 401) throw error;
    }
    token = '';
    location.reload();
  },
  onError: showError
});
window.addEventListener('pageshow', (event) => {
  if (event.persisted) location.reload();
});
login.show();
