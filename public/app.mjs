import { sessionStatus, needsAttention, sessionIdentity, findSessionForReference } from './activity.mjs';
import {
  validatePermissions,
  permissionActions,
  permissionSummary,
  permissionDetailsJson,
  visiblePermissionText,
  historyIdentity,
  historyUrl,
  historyImageUrl,
  initialSavedHistory,
  prependSavedHistory,
  timelineFromRecords,
  markdownFromRustExport,
  legacyJsonlFromRustExport,
  fetchAgentReplay,
  fetchRawHistoryRecord,
  downloadRawHistoryRecord,
  prepareRustHistory,
  rustStateNeedsHistory,
  appendRustLiveRecord,
  recordTargetsActive
} from './history.mjs';
import {
  itemText,
  fileReferenceLabels,
  gitFilePresentation,
  planEntryPresentation,
  timelineKind,
  toolStatusClass,
  toolStatusLabel,
  requestedStartupModel
} from './model.mjs';
import { rustCommandAllowed, rustCommandInsertion, rustCommandLabel, composerKeyAction } from './commands.mjs';
import {
  loadNotificationSettings,
  notificationPage,
  notificationPreferenceKeys,
  notificationPreferenceState,
  notificationStorageKey
} from './notifications.mjs';
import { EventFrames } from './event-frames.mjs';
import { createMarkdown } from './markdown.mjs';
import { createMessageContent } from './message-content.mjs';
import { createConnectionCoordinator } from './reconnect.mjs';
import {
  savedSessionToUi,
  savedSessionsToUi,
  savedOutcomesMatchRuntime,
  forgetSavedOutcome,
  workspacesToUi,
  historySearchPageToUi,
  chooseWorkspaceFolder,
  isRustRuntimePhase,
  localDeletionMediaSummary,
  formatMediaAudit
} from './session-selection.mjs';
import { mountLogin, requestApi } from './login.mjs';
import {
  readPendingSubmission,
  writePendingSubmission,
  submissionDigest,
  validReferences,
  submissionRejectedBeforeSend
} from './submission.mjs';
import { mentionAtCaret, removeSelectedMention } from './mentions.mjs';
import { installCompositionFormGuard } from './form-composition.mjs';
import {
  createElicitationManager,
  validateElicitations,
  createSetupElicitationManager,
  validateSetupElicitations
} from './elicitation.mjs';
import { compareReplayText } from './replay-comparison.mjs';
import { createMediaRecovery } from './media-recovery.mjs';
import { createReplayViewer } from './replay-viewer.mjs';
import {
  createReplayConfirmation,
  createReplayLibrary,
  recoverReplaySuffix,
  saveReplayCapture
} from './replay-library.mjs';
import { searchLineOffset, positionSearchLine } from './file-navigation.mjs';

const $ = (id) => document.getElementById(id);
installCompositionFormGuard(document);
const T = {
  connect: '接続',
  newChat: '新しいチャット',
  searchPlaceholder: '\u691c\u7d22...',
  allDirectories: 'すべてのディレクトリ',
  allBranches: 'すべての記録ブランチ',
  searchBody: '本文も検索',
  archived: '保管済みも表示',
  history: '\u5c65\u6b74',
  addWorkspace: 'ワークスペースを追加',
  allLogs: '全ログを書き出す',
  usage: '利用状況',
  workspace: 'ワークスペース',
  model: 'モデル',
  mode: 'Copilot の実行モード',
  effort: '推論の深さ',
  context: 'コンテキスト枠',
  noShell: '指定した CLI を直接起動',
  approvalFirst: 'CLI の承認要求を画面で確認',
  noExternalAssets: '外部CDNなし',
  jumpBottom: '最新のメッセージへ ↓',
  promptPlaceholder: '\u30e1\u30c3\u30bb\u30fc\u30b8\u3092\u5165\u529b...',
  commands: 'コマンド',
  stop: '停止',
  send: '送信',
  newline: '改行',
  sessionUsage: 'このセッション',
  aiCredits: '使用AIクレジット',
  contextUsage: 'コンテキスト使用率',
  copy: 'コピー',
  unstaged: '未ステージ',
  staged: 'ステージ済み',
  branchDiff: 'ブランチの差分',
  compareBase: '比較元',
  untracked: '未追跡ファイル',
  workingDirectory: '作業ディレクトリ',
  initialContext: '開始時のコンテキスト枠',
  inheritContext: 'CLI設定を継承',
  defaultContext: '標準',
  longContext: '拡張 (対応モデルのみ)',
  cancel: 'キャンセル',
  startSession: 'セッション開始',
  absolutePath: 'ディレクトリの絶対パス',
  add: '追加',
  manageSession: '会話を管理',
  displayName: '表示名 (このアプリのみ)',
  archive: '一覧から保管',
  unarchive: '一覧に戻す',
  deleteCliSession: 'CLIの会話を削除',
  save: '保存',
  exportLogs: '会話履歴の書き出し',
  exportScope: '対象',
  currentSession: '現在の会話',
  allSessions: 'すべての記録済み会話',
  format: '形式',
  includeCliEvents: 'CLIの events.jsonl も含める',
  download: '保存先を選ぶ',
  copied: 'コピーしました',
  saved: '保存しました',
  unknown: '未取得',
  noBranch: 'ブランチ記録なし',
  noHistory: '該当する会話はありません',
  preparing: '\u9001\u4fe1\u6e96\u5099\u4e2d',
  offline: '未接続',
  idle: '入力待ち',
  running: '実行中',
  stopping: '停止中',
  connecting: '接続中',
  closing: '会話を終了中',
  loading: '会話を読み込み中',
  configuring: '設定を適用中',
  noSession: '会話を開始',
  notAvailable: 'CLIが未提供',
  reconnect: '再接続',
  allowOnce: '今回のみ許可',
  reject: '拒否',
  permissionTitle: 'ツール実行の承認',
  user: 'あなた',
  assistant: 'Copilot',
  thought: '思考ログ (CLI提供)',
  plan: '実行プラン',
  contextRequested: '要求設定',
  contextMeasured: '実測容量',
  contextUnverified: '容量はCLIからの通知待ち',
  noChanges: 'この範囲の差分はありません',
  notificationSettings: '通知設定',
  notificationPermission: '通知を許可',
  notificationDenied: 'ブラウザの通知が許可されていません',
  notificationUnsupported: 'このブラウザでは通知を使用できません',
  notificationComplete: '完了',
  notificationApproval: '承認待ち',
  notificationQuestion: '質問への回答待ち',
  notificationError: 'エラー',
  notificationSound: '通知音',
  notificationOff: '通知を停止',
  notificationOn: '通知を再開'
};
for (const node of document.querySelectorAll('[data-t]')) node.textContent = T[node.dataset.t] ?? node.dataset.t;
for (const node of document.querySelectorAll('[data-placeholder]')) node.placeholder = T[node.dataset.placeholder];

// Discard credentials persisted by earlier versions.
try {
  sessionStorage.removeItem('acp-local-ide-existing-token');
} catch {
  /* Storage may be disabled. */
}
let token = '';
let S = { phase: 'offline', workspaces: [], sessions: [], goals: [], active: null, permissions: [], elicitations: [] };
let seenSeq = 0;
let online = false;
let pending = false;
let inspector = null;
let workspaceShown = false;
let floating = null;
let floatingReturn = null;
let historyStatus = 'all';
let notificationFilter = 'all';
let paletteCategory = 'all';
let paletteItems = [];
let paletteCursor = 0;
let paletteGeneration = 0;
let diffFiles = [];
let notificationSignature = '';
let splitRatio = 0.36;
let splitPointer = null;
try {
  const saved = Number(localStorage.getItem('copilot-local-diff-ratio'));
  if (Number.isFinite(saved) && saved >= 0.25 && saved <= 0.65) splitRatio = saved;
} catch {
  /* Layout persistence is optional. */
}
const floatingIds = {
  history: 'sidebar',
  goals: 'goals-panel',
  notifications: 'notification-menu',
  usage: 'usage-popover',
  palette: 'palette'
};
const floatingTriggers = {
  history: 'sidebar-toggle',
  goals: 'goal-toggle',
  notifications: 'notification-bell',
  usage: 'usage-toggle',
  palette: 'palette-toggle'
};
let rustManageEdit = null;
let rustManageReplay = null;
let goalSelectedId = null;
let goalRevision = 0;
let goalBaseline = '';
let goalListSignature = '';
let rustGoalScope = null,
  rustGoalGeneration = 0,
  rustGoalRevision = 0;
let rustGoalBusy = null,
  rustGoalBlocked = false,
  rustGoalFirstSelection = false;
let rustGoalCreate = null,
  rustGoalReady = false;
let rustNotificationGeneration = 0,
  rustNotificationView = 0,
  rustNotificationsReady = false;
let rustNotificationRows = [],
  rustNotificationCursor = null,
  rustNotificationBusy = false;
const rustNotificationDeletes = new Set();
let rustDesktopEnabled = false,
  rustDesktopBusy = false,
  rustNotificationsInitialized = false;
let rustNotificationPreferences = null;
const rustKnownNotifications = new Set(),
  rustShownNotifications = new Set(),
  rustPendingNotifications = new Map();
let rustNotificationChannel = null;
try {
  rustNotificationChannel = new BroadcastChannel('acp-local-ide-notifications');
  rustNotificationChannel.onmessage = (event) => {
    if (typeof event.data === 'string') rememberRustNotice(rustShownNotifications, event.data);
  };
} catch {
  /* Cross-tab coordination is optional. */
}

let searchGeneration = 0;
let searchTimer;
let rustSearchController;
let toastTimer;
let renderTimer;
let rustActiveStream = null;
let initializationGeneration = 0;
let currentDiff = '';
let selectedDraft = null;
let attachments = [];
let rustReferences = [];
let rustMentionGeneration = 0,
  rustMentionTimer = null,
  rustMentionJob = null,
  rustMentionComposing = false;
let draftRevision = 0;
let previewSession = null;
let pendingPreviewTarget = null;
let rustTimelineRows = [],
  rustHistoryThrough = null,
  rustListGeneration = 0;
let rustMediaPending = null,
  rustMediaGeneration = 0,
  rustMediaBusy = false;
const rustMediaDeletions = new Set();
let rustMediaAuditGeneration = 0,
  rustMediaAuditJob = null,
  rustMediaRecovery = null;
let rustStorageGeneration = 0,
  rustStorageJob = null;
let rustWorkspaces = [];
let viewRequest = 0;
let viewIntentGeneration = 0;
let rustActiveGeneration = 0;
let rustDiscoveryGeneration = 0,
  rustDiscoveryScope = null,
  rustDiscoveryBusy = false;
let rustDiscoveryCursor = null,
  rustDiscoverySeen = new Set(),
  rustDiscoveryCursors = new Set();
let rustConfigBarrier = null;
let rustCliProbe = null;
const rustStateWaiters = new Set();
let workspaceIntentGeneration = 0,
  workspaceBusy = false;
let exportIntentGeneration = 0,
  rustExportBusy = false;
let sessionLoadingGeneration = 0;
let diffRequest = 0;
let untrackedRequest = 0;
let diffController;
let rustFilesGeneration = 0,
  rustFilesView = 0,
  rustFileReadGeneration = 0,
  rustFileDirectory = '';
let rustDraftListGeneration = 0,
  rustDraftListBusy = false,
  rustDraftListCursor = null,
  rustDraftListCount = 0;
let rustFileSearchGeneration = 0,
  rustFileSearchJob = null,
  rustFileSearchCursor = null;
let rustFileSearchCount = 0,
  rustFileSearchPartial = false,
  rustFileSearchSkipped = 0;
let rustEditor = null,
  rustEditorTimer = null;
const rustEditorWrites = new Map(),
  rustEditorOperations = new Map(),
  rustEditorMemory = new Map();
const imageUrls = new Map();
const viewed = () => previewSession ?? S.active;
function rustActiveTarget(active) {
  if (!active || active.agentProfileId === undefined || active.rowId === undefined)
    throw new Error('会話の対象を確認できません。');
  sessionIdentity(active);
  if (typeof active.epoch !== 'string' || !active.epoch) throw new Error('会話の実行世代を確認できません。');
  return { sessionId: active.sessionId, epoch: active.epoch };
}
let imageReading = false;
let draftGeneration = 0;
const drafts = new Map();
const promptQueues = new Map();
let renderedPromptQueue = null;
let queuedPromptRequest = null;
let lastPromptRecord = null;
try {
  for (let index = sessionStorage.length - 1; index >= 0; index--) {
    const key = sessionStorage.key(index);
    if (
      key?.startsWith('acp-local-ide-existing-composer:') ||
      key?.startsWith('acp-local-ide-existing-references:') ||
      key?.startsWith('acp-preview-prompt:') ||
      key?.startsWith('acp-preview-references:')
    ) {
      sessionStorage.removeItem(key);
      continue;
    }
    if (key?.startsWith('acp-preview-v2:')) {
      try {
        const [kind] = JSON.parse(key.slice('acp-preview-v2:'.length));
        if (kind === 'prompt' || kind === 'references') sessionStorage.removeItem(key);
      } catch {
        /* Ignore unrelated or malformed storage keys. */
      }
    }
  }
} catch {
  /* Old composer snapshots are no longer read. */
}
const messageNodes = new Map();
const permissionNodes = new Map();
const elicitationManager = createElicitationManager({
  document,
  container: $('elicitation-tray'),
  answer: (body) => api('/api/elicitation', body),
  onFocusHandoff: restoreActionFocus
});
const setupElicitationManager = createSetupElicitationManager({
  document,
  dialog: $('setup-elicitation-dialog'),
  container: $('setup-elicitation-tray'),
  answer: (body) => api('/api/setup-elicitation', body)
});
const rustPermissionAnswers = new Map();
let stopFocusRequest = null;
let notificationSettings;
try {
  notificationSettings = loadNotificationSettings(window.localStorage);
} catch {
  notificationSettings = loadNotificationSettings(null);
}

function el(tag, className = '', text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}
{
  const references = el('div', 'rust-references');
  references.id = 'rust-references';
  references.hidden = true;
  const status = el('p', 'muted');
  status.id = 'rust-reference-status';
  status.setAttribute('aria-live', 'polite');
  const list = el('div');
  list.id = 'rust-reference-list';
  references.append(status, list);
  $('attachment-preview').after(references);
  const menu = el('div', 'commands');
  menu.id = 'rust-mentions';
  menu.hidden = true;
  menu.setAttribute('role', 'listbox');
  menu.setAttribute('aria-label', 'ファイル候補');
  const note = el('div', 'muted');
  note.id = 'rust-mention-status';
  note.setAttribute('aria-live', 'polite');
  const results = el('div');
  results.id = 'rust-mention-results';
  menu.append(note, results);
  $('commands').after(menu);
  const discovery = el('details', 'rust-discovery');
  discovery.id = 'rust-discovery';
  const heading = el('summary', '', 'エージェントの会話を探す');
  const search = el('button', 'subtle', '候補を更新');
  search.id = 'rust-discovery-search';
  search.type = 'button';
  const discoveryStatus = el('p', 'muted');
  discoveryStatus.id = 'rust-discovery-status';
  discoveryStatus.setAttribute('aria-live', 'polite');
  const discoveryResults = el('div');
  discoveryResults.id = 'rust-discovery-results';
  const more = el('button', 'subtle', '続きを表示');
  more.id = 'rust-discovery-more';
  more.type = 'button';
  more.hidden = true;
  discovery.append(heading, search, discoveryStatus, discoveryResults, more);
  $('history').after(discovery);
  const cleanup = el('section');
  cleanup.id = 'rust-media-cleanup';
  const cleanupStatus = el('p', 'muted');
  cleanupStatus.id = 'rust-media-cleanup-status';
  cleanupStatus.setAttribute('aria-live', 'polite');
  const cleanupRetry = el('button', 'subtle', '画像の削除を再試行');
  cleanupRetry.id = 'rust-media-cleanup-retry';
  cleanupRetry.type = 'button';
  cleanup.append(cleanupStatus, cleanupRetry);
  discovery.after(cleanup);
  cleanupRetry.addEventListener('click', (event) => guard(retryRustMediaCleanup)(event));
  const audit = el('details', 'rust-discovery');
  audit.id = 'rust-media-audit';
  const auditStatus = el('p', 'muted');
  auditStatus.id = 'rust-media-audit-status';
  auditStatus.setAttribute('aria-live', 'polite');
  const auditButton = el('button', 'subtle', '画像を検査');
  auditButton.id = 'rust-media-audit-button';
  auditButton.type = 'button';
  const recoveryRoot = el('div');
  recoveryRoot.id = 'rust-media-recovery';
  audit.append(el('summary', '', '画像の参照を検査・復旧'), auditButton, auditStatus, recoveryRoot);
  cleanup.after(audit);
  rustMediaRecovery = createMediaRecovery({
    document,
    root: recoveryRoot,
    context: () =>
      online && rustActiveStream && token && audit.open ? { credential: token, stream: rustActiveStream } : null,
    sameContext: (ctx) => online && token === ctx.credential && rustActiveStream === ctx.stream && audit.open,
    list: (ctx) =>
      api(
        '/api/media/unconfirmed',
        {},
        { headers: { 'X-Copilot-Local-Token': ctx.credential, 'Content-Type': 'application/json' } }
      ),
    listMissing: (ctx) =>
      api(
        '/api/media/missing',
        {},
        { headers: { 'X-Copilot-Local-Token': ctx.credential, 'Content-Type': 'application/json' } }
      ),
    confirm: (message) => window.confirm(message)
  });
  auditButton.addEventListener('click', (event) => guard(inspectRustMedia)(event));
  audit.addEventListener('toggle', () => {
    if (!audit.open) invalidateRustMediaAudit();
    else rustMediaRecovery?.update();
  });
  const privacy = el('details', 'rust-discovery');
  privacy.id = 'rust-privacy';
  const storageButton = el('button', 'subtle', '保存先を確認');
  storageButton.id = 'rust-storage-button';
  storageButton.type = 'button';
  const storageStatus = el('p', 'muted');
  storageStatus.id = 'rust-storage-status';
  storageStatus.setAttribute('aria-live', 'polite');
  privacy.append(el('summary', '', 'データの保存先'), storageButton, storageStatus);
  audit.after(privacy);
  storageButton.addEventListener('click', () => {
    void inspectRustStorage();
  });
  privacy.addEventListener('toggle', () => {
    if (!privacy.open) invalidateRustStorage();
  });
  $('refresh-sessions').title = '会話履歴を更新';
  $('refresh-sessions').setAttribute('aria-label', $('refresh-sessions').title);
  search.addEventListener('click', (event) => guard(() => discoverRustSessions(false))(event));
  more.addEventListener('click', (event) => guard(() => discoverRustSessions(true))(event));
  discovery.addEventListener('toggle', () => {
    if (!discovery.open) clearRustDiscovery();
    else updateRustDiscoveryControls();
  });
  const yoloLabel = el('label', 'check-label');
  const modeLabel = el('label', 'config-control');
  const modeSelect = el('select');
  modeSelect.id = 'rust-mode-select';
  modeSelect.setAttribute('aria-label', T.mode);
  const modeChevron = icon('chevron-down');
  modeChevron.classList.add('chevron');
  modeLabel.append(modeSelect, modeChevron);
  $('model-select').closest('label').before(modeLabel);
  const yoloInput = el('input');
  yoloInput.type = 'checkbox';
  yoloInput.id = 'rust-request-yolo';
  yoloLabel.append(yoloInput, el('span', '', 'この会話で CLI の全許可を要求'));
  const modelLabel = el('label', '', '開始時のモデル ID（任意）');
  modelLabel.htmlFor = 'rust-new-model';
  const modelInput = el('input');
  modelInput.id = 'rust-new-model';
  modelInput.autocomplete = 'off';
  modelInput.maxLength = 256;
  modelInput.placeholder = '例: gpt-6-luna';
  $('new-context').after(modelLabel, modelInput, yoloLabel);
  const yoloResume = el('button', 'subtle', '全許可を要求して再開');
  yoloResume.id = 'rust-resume-yolo';
  yoloResume.type = 'button';
  yoloResume.hidden = true;
  $('resume-view').after(yoloResume);
  yoloResume.addEventListener('click', (event) =>
    guard(() => previewSession && resumeRustSession(previewSession, true))(event)
  );
  const modelResume = el('button', 'subtle', 'モデルを指定して再開');
  modelResume.id = 'rust-resume-model';
  modelResume.type = 'button';
  modelResume.hidden = true;
  $('resume-view').after(modelResume);
  const resumeDialog = el('dialog', 'glass form-dialog');
  resumeDialog.id = 'rust-resume-model-dialog';
  resumeDialog.setAttribute('aria-labelledby', 'rust-resume-model-title');
  const resumeForm = el('form');
  const resumeTitle = el('h2', '', 'モデルを指定して再開');
  resumeTitle.id = 'rust-resume-model-title';
  const resumeTarget = el('p', 'muted path');
  resumeTarget.id = 'rust-resume-model-target';
  const resumeLabel = el('label', '', '起動時のモデル ID');
  resumeLabel.htmlFor = 'rust-resume-model-input';
  const resumeInput = el('input');
  resumeInput.id = 'rust-resume-model-input';
  resumeInput.maxLength = 256;
  resumeInput.autocomplete = 'off';
  resumeInput.placeholder = '例: gpt-6-luna';
  resumeInput.required = true;
  const actions = el('div', 'dialog-actions'),
    cancel = el('button', 'subtle', 'キャンセル'),
    start = el('button', 'primary', '再開');
  cancel.type = 'button';
  start.type = 'submit';
  actions.append(cancel, start);
  resumeForm.append(resumeTitle, resumeTarget, resumeLabel, resumeInput, actions);
  resumeDialog.append(resumeForm);
  document.body.append(resumeDialog);
  let resumeRequest = null;
  cancel.addEventListener('click', () => resumeDialog.close());
  resumeDialog.addEventListener('close', () => {
    resumeRequest = null;
    resumeInput.value = '';
  });
  modelResume.addEventListener('click', (event) =>
    guard(() => {
      const row = previewSession;
      if (!row || modelResume.disabled || !rustSavedHistoryCurrent(row))
        throw new Error('会話の一覧が変わりました。もう一度選択してください。');
      resumeRequest = {
        row,
        identity: sessionIdentity(row),
        list: rustListGeneration,
        intent: viewIntentGeneration,
        active: rustActiveGeneration,
        credential: token
      };
      resumeTarget.textContent = `会話: ${row.title || row.sessionId}\n作業場所: ${row.cwd}`;
      resumeInput.value = '';
      closeFloating(false);
      openDialog('rust-resume-model-dialog');
      resumeInput.focus();
    })(event)
  );
  resumeForm.addEventListener('submit', (event) =>
    guard(async () => {
      event.preventDefault();
      const request = resumeRequest,
        model = requestedStartupModel(resumeInput.value);
      if (!model) throw new Error('モデル ID を入力してください。');
      if (
        !request ||
        !online ||
        pending ||
        previewSession !== request.row ||
        sessionIdentity(previewSession) !== request.identity ||
        rustListGeneration !== request.list ||
        viewIntentGeneration !== request.intent ||
        rustActiveGeneration !== request.active ||
        token !== request.credential ||
        !rustSavedHistoryCurrent(request.row)
      ) {
        resumeDialog.close();
        throw new Error('会話または状態が変わりました。もう一度選択してください。');
      }
      resumeDialog.close();
      await resumeRustSession(request.row, false, model);
    })(event)
  );
}
const rustReplayWarning = el('div', 'conversation-notice replay-warning');
const rustReplayButton = el('button', 'subtle', '再生を JSONL に書き出す');
const rustReplayStore = el('button', 'subtle', '再生を SQLite に保存');
const rustReplayCompare = el('button', 'subtle', '本文・ツール・画像・参照を比較');
const rustReplayView = el('button', 'subtle', 'エージェント側の履歴を見る');
const rustReplayRecover = el('button', 'subtle', '再生の続きを復旧');
const rustReplayCompareStatus = el('p', 'muted');
let rustReplayCompareBusy = false,
  rustReplayStoreBusy = false,
  rustReplayRecoverBusy = false;
const rustReplayViewer = createReplayViewer({
  document,
  request: ({ target, start, signal }) => api('/api/history/agent-replay-page', { target, start }, { signal })
});
const rustReplayConfirmation = createReplayConfirmation({ document });
const rustReplayLibrary = createReplayLibrary({
  document,
  request: (path, body, credential, signal) =>
    api(path, body, {
      ...(signal ? { signal } : {}),
      headers: { 'X-Copilot-Local-Token': credential, 'Content-Type': 'application/json' }
    }),
  confirm: (message) => rustReplayConfirmation.ask(message)
});
const rustGoalNotice = el('p', 'muted');
const rustNotificationNotice = el('p', 'muted');
const rustNotificationMore = el('button', 'subtle', '以前の通知を読み込む');
if (rustNotificationNotice) {
  rustNotificationNotice.id = 'rust-notification-notice';
  rustNotificationNotice.setAttribute('aria-live', 'polite');
  $('notification-list').before(rustNotificationNotice);
  rustNotificationMore.id = 'rust-notification-more';
  rustNotificationMore.type = 'button';
  $('notification-list').after(rustNotificationMore);
}
if (rustGoalNotice) rustGoalNotice.id = 'rust-goal-notice';
if (rustGoalNotice) {
  rustGoalNotice.setAttribute('aria-live', 'polite');
  $('goal-project').after(rustGoalNotice);
}
if (rustReplayWarning) {
  rustReplayWarning.hidden = true;
  rustReplayWarning.setAttribute('role', 'status');
  const details = el('details', 'replay-details');
  const summary = el('summary', '', 'エージェント側の再生履歴とローカル履歴の照合は未完了です。');
  const replayActions = el('div', 'replay-actions');
  rustReplayRecover.id = 'rust-recover-agent-replay';
  rustReplayButton.type = 'button';
  rustReplayStore.type = 'button';
  rustReplayCompare.type = 'button';
  rustReplayView.type = 'button';
  rustReplayRecover.type = 'button';
  rustReplayCompareStatus.setAttribute('role', 'status');
  replayActions.append(rustReplayView, rustReplayStore, rustReplayButton, rustReplayCompare, rustReplayRecover);
  details.append(summary, replayActions);
  rustReplayWarning.append(details, rustReplayCompareStatus);
  document.querySelector('.conversation-viewport').before(rustReplayWarning);
}
function icon(name) {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  svg.classList.add('i');
  svg.setAttribute('aria-hidden', 'true');
  const use = document.createElementNS('http://www.w3.org/2000/svg', 'use');
  use.setAttribute('href', `#i-${name}`);
  svg.append(use);
  return svg;
}
function iconControl(button, name, label) {
  button.replaceChildren(icon(name));
  button.title = label;
  button.setAttribute('aria-label', label);
  return button;
}
{
  const toggle = iconControl(el('button', 'icon'), 'folder', 'ファイル');
  toggle.id = 'rust-files-toggle';
  toggle.type = 'button';
  toggle.setAttribute('aria-controls', 'inspector');
  toggle.setAttribute('aria-expanded', 'false');
  $('diff-toggle').after(toggle);
  const panel = el('section', 'inspector-content');
  panel.id = 'rust-files-panel';
  panel.hidden = true;
  const refresh = iconControl(el('button', 'icon'), 'refresh', 'ファイル一覧を更新');
  refresh.id = 'rust-files-refresh';
  refresh.type = 'button';
  refresh.hidden = true;
  $('refresh-diff').after(refresh);
  const parent = el('button', 'subtle', '上のフォルダー');
  parent.id = 'rust-files-parent';
  parent.type = 'button';
  const path = el('p', 'muted');
  path.id = 'rust-files-path';
  const notice = el('p', 'muted');
  notice.id = 'rust-files-notice';
  notice.setAttribute('aria-live', 'polite');
  const list = el('div');
  list.id = 'rust-files-list';
  const create = el('form', 'rust-file-create');
  create.id = 'rust-file-create';
  const createLabel = el('label', 'muted', '現在のフォルダーに新規ファイル');
  createLabel.htmlFor = 'rust-file-create-name';
  const createName = el('input');
  createName.id = 'rust-file-create-name';
  createName.type = 'text';
  createName.placeholder = 'ファイル名';
  createName.autocomplete = 'off';
  const createButton = el('button', 'subtle', '下書きを作成');
  createButton.type = 'submit';
  create.append(createLabel, createName, createButton);
  const lookup = el('form', 'rust-file-lookup');
  const lookupLabel = el('label', 'muted', '一覧にない下書きをパスで確認');
  lookupLabel.htmlFor = 'rust-file-lookup-path';
  const lookupPath = el('input');
  lookupPath.id = 'rust-file-lookup-path';
  lookupPath.type = 'text';
  lookupPath.placeholder = '作業場所からの相対パス';
  lookupPath.autocomplete = 'off';
  const lookupButton = el('button', 'subtle', '確認');
  lookupButton.type = 'submit';
  lookup.append(lookupLabel, lookupPath, lookupButton);
  const draftsHeading = el('div', 'panel-title');
  const draftsRefresh = el('button', 'subtle', '一覧を更新');
  draftsRefresh.type = 'button';
  draftsRefresh.id = 'rust-drafts-refresh';
  draftsHeading.append(el('h3', '', '保存済み下書き'), draftsRefresh);
  const draftsStatus = el('p', 'muted');
  draftsStatus.id = 'rust-drafts-status';
  draftsStatus.setAttribute('aria-live', 'polite');
  const draftsList = el('div');
  draftsList.id = 'rust-drafts-list';
  const draftsMore = el('button', 'subtle', 'さらに表示');
  draftsMore.type = 'button';
  draftsMore.id = 'rust-drafts-more';
  draftsMore.hidden = true;
  const searchForm = el('form', 'rust-file-search');
  searchForm.id = 'rust-file-search';
  const searchLabel = el('label', 'muted', '作業場所のファイル検索');
  searchLabel.htmlFor = 'rust-file-search-query';
  const searchQuery = el('input');
  searchQuery.id = 'rust-file-search-query';
  searchQuery.type = 'search';
  const searchMode = el('select');
  searchMode.id = 'rust-file-search-mode';
  searchMode.setAttribute('aria-label', 'ファイル検索の対象');
  for (const [value, label] of [
    ['name', '名前'],
    ['content', '本文']
  ]) {
    const option = el('option', '', label);
    option.value = value;
    searchMode.append(option);
  }
  const searchSubmit = el('button', 'subtle', '検索');
  searchSubmit.type = 'submit';
  const searchCancel = el('button', 'subtle', '中止');
  searchCancel.id = 'rust-file-search-cancel';
  searchCancel.type = 'button';
  searchCancel.hidden = true;
  const searchMore = el('button', 'subtle', 'さらに表示');
  searchMore.id = 'rust-file-search-more';
  searchMore.type = 'button';
  searchMore.hidden = true;
  const searchStatus = el('p', 'muted');
  searchStatus.id = 'rust-file-search-status';
  searchStatus.setAttribute('aria-live', 'polite');
  const searchResults = el('div');
  searchResults.id = 'rust-file-search-results';
  searchForm.append(searchLabel, searchQuery, searchMode, searchSubmit, searchCancel);
  const title = el('p', 'muted');
  title.id = 'rust-file-title';
  const content = el('pre', 'rust-file-content');
  content.id = 'rust-file-content';
  content.hidden = true;
  const editor = el('section', 'rust-file-editor');
  editor.id = 'rust-file-editor';
  editor.hidden = true;
  const editorText = el('textarea');
  editorText.id = 'rust-file-text';
  editorText.rows = 14;
  editorText.setAttribute('aria-label', 'ファイルの下書き');
  editorText.spellcheck = false;
  const status = el('p', 'muted');
  status.id = 'rust-file-status';
  status.setAttribute('aria-live', 'polite');
  const actions = el('div', 'rust-file-actions');
  for (const [id, label] of [
    ['rust-file-save', 'ファイルに保存'],
    ['rust-file-review', 'ディスク版を確認'],
    ['rust-file-rebase', '確認した版に下書きを適用'],
    ['rust-file-recover', 'このタブの内容を復元'],
    ['rust-file-delete', '下書きを削除']
  ]) {
    const button = el('button', 'subtle', label);
    button.type = 'button';
    button.id = id;
    actions.append(button);
  }
  const disk = el('pre', 'rust-file-content');
  disk.id = 'rust-file-disk';
  disk.hidden = true;
  editor.append(editorText, status, actions, disk);
  panel.append(
    parent,
    path,
    notice,
    list,
    create,
    lookup,
    draftsHeading,
    draftsStatus,
    draftsList,
    draftsMore,
    searchForm,
    searchStatus,
    searchResults,
    searchMore,
    title,
    content,
    editor
  );
  $('inspector').append(panel);
  toggle.addEventListener('click', () => {
    if (inspector === 'files') closeInspector();
    else void showInspector('files');
  });
  refresh.addEventListener('click', () => {
    void loadRustFiles().catch(showError);
  });
  draftsRefresh.addEventListener('click', () => {
    void loadRustDrafts(false).catch(showError);
  });
  draftsMore.addEventListener('click', () => {
    void loadRustDrafts(true).catch(showError);
  });
  parent.addEventListener('click', () => {
    rustFileDirectory = rustFileDirectory.split('/').slice(0, -1).join('/');
    void loadRustFiles().catch(showError);
  });
  lookup.addEventListener('submit', (event) => {
    event.preventDefault();
    const scope = rustFileScope(),
      relative = lookupPath.value;
    if (!scope) {
      showError(new Error('接続中の会話と作業場所を確認してください。'));
      return;
    }
    if (!validRustRelativePath(relative)) {
      showError(new Error('作業場所からの相対パスを入力してください。'));
      return;
    }
    void readRustFile(scope, relative).catch(showError);
  });
  create.addEventListener('submit', (event) => {
    event.preventDefault();
    const scope = rustFileScope(),
      name = createName.value;
    if (!scope) {
      showError(new Error('接続中の会話と作業場所を確認してください。'));
      return;
    }
    if (!validRustRelativePath(name) || name.includes('/')) {
      showError(new Error('現在のフォルダーに作成するファイル名を入力してください。'));
      return;
    }
    const path = rustFileDirectory ? `${rustFileDirectory}/${name}` : name;
    void createRustFileDraft(scope, path).catch(showError);
  });
  searchForm.addEventListener('submit', (event) => {
    event.preventDefault();
    void searchRustFiles(false).catch(showError);
  });
  searchQuery.addEventListener('input', clearRustFileSearch);
  searchMode.addEventListener('change', clearRustFileSearch);
  searchMore.addEventListener('click', () => {
    void searchRustFiles(true).catch(showError);
  });
  searchCancel.addEventListener('click', () => {
    clearRustFileSearch();
    searchStatus.textContent = '検索の中止を要求しました。';
  });
  editorText.addEventListener('input', rustFileEdited);
  for (const [id, operation] of [
    ['rust-file-save', saveRustFile],
    ['rust-file-review', reviewRustFile],
    ['rust-file-rebase', rebaseRustFile],
    ['rust-file-recover', recoverRustFile],
    ['rust-file-delete', deleteRustFileDraft]
  ]) {
    $(id).addEventListener('click', () => {
      const item = rustEditor;
      if (!item || rustEditorOperations.has(item.key)) return;
      const task = operation();
      rustEditorOperations.set(item.key, task);
      void task.catch(showError).finally(() => {
        if (rustEditorOperations.get(item.key) === task) rustEditorOperations.delete(item.key);
      });
    });
  }
  window.addEventListener('beforeunload', (event) => {
    if ([...rustEditorMemory.values()].some((item) => item.backupFailed)) {
      event.preventDefault();
      event.returnValue = '';
    }
  });
}
const shortPath = (value) => value?.split('/').filter(Boolean).at(-1) || value || 'Workspace';

function workspaceCaption(path) {
  if (!path) return T.workspace;
  const parts = path.split(/[\\/]/).filter(Boolean);
  const otherPaths = S.workspaces
    .filter((workspace) => workspace !== path)
    .map((workspace) => workspace.replaceAll('\\', '/'));
  for (let depth = 1; depth <= parts.length; depth++) {
    const suffix = parts.slice(-depth).join('/');
    if (!otherPaths.some((other) => `/${other}`.endsWith(`/${suffix}`))) return depth === 1 ? suffix : `…/${suffix}`;
  }
  return path;
}
const number = (value) =>
  typeof value === 'number' ? new Intl.NumberFormat('ja-JP', { maximumFractionDigits: 2 }).format(value) : '--';
const compact = (value) =>
  typeof value === 'number'
    ? value >= 1_000_000
      ? `${number(value / 1_000_000)}M`
      : value >= 1000
        ? `${number(value / 1000)}k`
        : number(value)
    : '--';
function date(value, timeOnly = false) {
  if (!value || Number.isNaN(Date.parse(value))) return '';
  return new Intl.DateTimeFormat(
    'ja-JP',
    timeOnly
      ? { hour: '2-digit', minute: '2-digit' }
      : { month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit' }
  ).format(new Date(value));
}
function toast(text) {
  $('toast').textContent = text;
  $('toast').hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => {
    $('toast').hidden = true;
  }, 2500);
}

const notificationSupported = () => window.isSecureContext && typeof window.Notification === 'function';
function renderNotificationSettings() {
  const allowed = notificationSupported() && Notification.permission === 'granted';
  const preferenceEnabled = notificationSettings.enabled && rustDesktopEnabled;
  const enabled =
    allowed && preferenceEnabled && ['complete', 'approval', 'error'].some((key) => notificationSettings[key]);
  $('notification-bell').classList.toggle('is-active', enabled);
  $('notification-bell').title = '\u901a\u77e5';
  $('notification-bell').setAttribute('aria-label', $('notification-bell').title);
  for (const key of ['enabled', 'complete', 'approval', 'error', 'sound']) {
    const node = $(`notification-${key}`);
    const value = key === 'enabled' ? preferenceEnabled : notificationSettings[key];
    node.classList.toggle('is-active', value);
    node.setAttribute('aria-pressed', String(value));
    node.disabled = !online || !rustNotificationsReady || rustDesktopBusy;
  }
  $('notification-enabled').title = preferenceEnabled ? T.notificationOff : T.notificationOn;
  $('notification-enabled').setAttribute('aria-label', $('notification-enabled').title);
  $('notification-permission').disabled =
    !online || !rustNotificationsReady || rustDesktopBusy || !notificationSupported() || allowed;
  $('notification-permission').title = !notificationSupported()
    ? T.notificationUnsupported
    : allowed
      ? '\u901a\u77e5\u8a31\u53ef\u6e08\u307f'
      : T.notificationPermission;
}
function saveNotificationSettings() {
  try {
    let value = notificationSettings;
    const raw = window.localStorage.getItem(notificationStorageKey);
    const previous = raw === null ? {} : JSON.parse(raw);
    if (!previous || typeof previous !== 'object' || Array.isArray(previous)) throw new Error('invalid preferences');
    // The per-browser enabled choice remains local. Preserve old category
    // values verbatim; changing a category is an explicit SQLite operation.
    value = { ...previous, enabled: notificationSettings.enabled };
    window.localStorage.setItem(notificationStorageKey, JSON.stringify(value));
  } catch {
    /* Session-only settings. */
  }
  renderNotificationSettings();
}
function applyRustNotificationPreferences(candidate) {
  if (rustNotificationPreferences && candidate.revision < rustNotificationPreferences.revision) return;
  if (
    rustNotificationPreferences &&
    candidate.revision === rustNotificationPreferences.revision &&
    (candidate.configured !== rustNotificationPreferences.configured ||
      notificationPreferenceKeys.some((key) => candidate.values[key] !== rustNotificationPreferences.values[key]))
  ) {
    throw new Error('同じ世代の通知設定が一致しないため、再取得してください。');
  }
  rustNotificationPreferences = candidate;
  if (candidate.configured) Object.assign(notificationSettings, candidate.values);
  else {
    let local;
    try {
      local = loadNotificationSettings(window.localStorage);
    } catch {
      local = loadNotificationSettings(null);
    }
    for (const key of notificationPreferenceKeys) notificationSettings[key] = local[key];
  }
}
async function setRustNotificationPreference(key) {
  if (
    !notificationPreferenceKeys.includes(key) ||
    !online ||
    !rustNotificationsReady ||
    rustDesktopBusy ||
    !rustNotificationPreferences
  )
    return;
  const stream = rustActiveStream,
    credential = token,
    expectedRevision = rustNotificationPreferences.revision;
  const values = Object.fromEntries(notificationPreferenceKeys.map((name) => [name, notificationSettings[name]]));
  values[key] = !values[key];
  const controller = new AbortController(),
    timeout = setTimeout(() => controller.abort(), 10000);
  const current = () => online && rustActiveStream === stream && token === credential;
  rustDesktopBusy = true;
  renderNotificationSettings();
  try {
    const result = await api(
      '/api/notifications/preferences',
      { expectedRevision, values },
      {
        headers: { 'X-Copilot-Local-Token': credential, 'Content-Type': 'application/json' },
        signal: controller.signal
      }
    );
    const next = notificationPreferenceState(result?.preferences);
    if (
      !next.configured ||
      next.revision !== expectedRevision + 1 ||
      notificationPreferenceKeys.some((name) => next.values[name] !== values[name])
    ) {
      throw new Error('unconfirmed notification preferences');
    }
    if (current()) applyRustNotificationPreferences(next);
  } catch (error) {
    if (!current()) return;
    // A lost response may still represent a committed write. Read the latest
    // state, but never automatically submit the change a second time.
    const recovery = new AbortController(),
      recoveryTimeout = setTimeout(() => recovery.abort(), 5000);
    try {
      await refreshRustNotifications(credential, current, false, false, recovery.signal);
    } catch {
      /* Stay disabled until a later refresh. */
    } finally {
      clearTimeout(recoveryTimeout);
    }
    throw new Error(
      error?.details?.kind === 'notification_preferences_conflict'
        ? '通知設定が別の画面で変更されました。最新の設定を確認してください。'
        : '通知設定の変更結果を確認できません。最新の設定を確認してください。'
    );
  } finally {
    clearTimeout(timeout);
    rustDesktopBusy = false;
    renderNotificationSettings();
  }
}
// Keep the identity of the displayed error so recovery never hides a newer,
// unrelated error that arrived while an asynchronous operation was in flight.
const errorDialog = $('error-dialog');
let displayedError = null;
const workspaceApprovalErrors = new WeakMap();
const savedSessionRecoveries = new WeakMap();
function savedSessionRecoveryWorkspace() {
  const recovery = savedSessionRecoveries.get(displayedError);
  if (
    !recovery ||
    pending ||
    !online ||
    !['idle', 'offline'].includes(S.phase) ||
    recovery.credential !== token ||
    recovery.boot !== S.bootId ||
    recovery.generation !== rustActiveGeneration ||
    recovery.intent !== viewIntentGeneration ||
    !rustSavedHistoryCurrent(recovery.row) ||
    !S.workspaces.includes(recovery.row.cwd)
  )
    return null;
  return recovery.row.cwd;
}
function showError(error) {
  displayedError = error;
  $('error-message').textContent = error?.message ?? String(error);
  $('reopen-workspace').hidden = !savedSessionRecoveryWorkspace();
  const reference = $('diagnostic-reference');
  const id = error?.diagnosticId;
  reference.hidden = !id;
  reference.textContent = id ? `照合 ID ${id}` : '';
  if (!errorDialog.open) showModal(errorDialog, document.activeElement);
}

function apiResponseError(response, data) {
  const id = response.headers.get('X-Acp-Diagnostic-Id');
  const diagnosticId = /^[a-f0-9-]{36}$/.test(id ?? '') ? id : null;
  return Object.assign(new Error(data.error), { status: response.status, details: data.details, diagnosticId });
}

function applyAppearance(settings) {
  const root = document.documentElement;
  if (typeof settings?.dark === 'boolean') root.dataset.appearance = settings.dark ? 'dark' : 'light';
  else delete root.dataset.appearance;
  root.toggleAttribute('data-reduce-transparency', settings?.reduceTransparency === true);
  root.toggleAttribute('data-increase-contrast', settings?.increaseContrast === true);
  const accent = settings?.accent;
  if (
    Array.isArray(accent) &&
    accent.length === 3 &&
    accent.every((value) => Number.isInteger(value) && value >= 0 && value <= 255)
  ) {
    root.style.setProperty('--system-accent', `rgb(${accent.join(' ')})`);
  } else {
    root.style.removeProperty('--system-accent');
  }
}

const guard = (callback) => (event) => {
  try {
    Promise.resolve(callback(event)).catch(showError);
  } catch (error) {
    showError(error);
  }
};

async function api(route, body, options = {}) {
  const response = await requestApi(route, {
    method: body === undefined ? 'GET' : 'POST',
    cache: 'no-store',
    headers: { 'X-Copilot-Local-Token': token, ...(body === undefined ? {} : { 'Content-Type': 'application/json' }) },
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
    ...options
  });
  if (!response.ok) {
    const data = await response.json().catch(() => ({ error: `HTTP ${response.status}` }));
    throw apiResponseError(response, data);
  }
  return response.json();
}

async function copy(text) {
  await navigator.clipboard.writeText(text ?? '');
  toast(T.copied);
}

function selectOptions(node, entries, value, placeholder) {
  const signature = JSON.stringify([entries, entries.length ? null : placeholder]);
  if (node.dataset.signature !== signature) {
    node.replaceChildren();
    for (const entry of entries) {
      const o = el('option', '', entry.name ?? entry.value);
      o.value = entry.value;
      o.title = entry.description ?? '';
      node.append(o);
    }
    if (!entries.length) {
      const o = el('option', '', placeholder);
      o.value = '';
      node.append(o);
    }
    node.dataset.signature = signature;
  }
  node.value = value ?? entries[0]?.value ?? '';
}

function imageSupported() {
  const image = S.capabilities?.promptCapabilities?.image;
  return image === true;
}

async function displayImage(node, image) {
  node.loading = 'lazy';
  try {
    const row = viewed(),
      identity = sessionIdentity(row),
      request = viewRequest;
    const url = historyImageUrl(row, image);
    const response = await requestApi(url, {
      headers: { 'X-Copilot-Local-Token': token },
      cache: 'no-store'
    });
    if (!response.ok)
      throw new Error(
        '画像を取得できません。旧記録では、この会話との対応を確認できない場合があります。元の記録は保持されています。'
      );
    if (response.headers.get('Content-Type') !== image.mimeType) throw new Error('この会話の画像を取得できません。');
    const blob = await response.blob();
    if (blob.size > 12 * 1024 * 1024) throw new Error('画像が表示上限を超えています。');
    if (!node.isConnected || request !== viewRequest || sessionIdentity(viewed()) !== identity) return;
    const uri = URL.createObjectURL(blob);
    imageUrls.set(node, uri);
    node.src = uri;
  } catch (error) {
    if (node.isConnected) node.alt = error.message;
  }
}
function pruneImages() {
  for (const [node, url] of imageUrls)
    if (!node.isConnected) {
      URL.revokeObjectURL(url);
      imageUrls.delete(node);
    }
}
function syncDraft() {
  syncRustGoalContext();
  const id = sessionIdentity(viewed());
  if (id === selectedDraft) return;
  draftGeneration++;
  clearRustMentions();
  if (selectedDraft)
    drafts.set(selectedDraft, {
      text: $('prompt').value,
      images: attachments,
      references: rustReferences,
      revision: draftRevision
    });
  selectedDraft = id;
  const draft = id ? drafts.get(id) : null;
  $('prompt').value = draft?.text ?? '';
  attachments = draft?.images ?? [];
  rustReferences = draft?.references ?? [];
  draftRevision = draft?.revision ?? 0;
  renderRustReferences();
  renderAttachments();
  messageNodes.clear();
  $('messages').replaceChildren();
  pruneImages();
  messageContent.prune();
  closeCommandMenu();
  invalidateDiff();
}
function clearSubmittedRustReferences(submission) {
  const saved = drafts.get(submission.draftKey);
  if (saved?.references === submission.references) saved.references = [];
  if (selectedDraft === submission.draftKey && rustReferences === submission.references) {
    rustReferences = [];
    renderRustReferences();
  }
  return true;
}
function clearSubmittedDraft(submission) {
  if (
    selectedDraft === submission.draftKey &&
    draftRevision === submission.revision &&
    $('prompt').value === submission.text &&
    attachments === submission.images &&
    rustReferences === submission.references
  ) {
    if (submission.references.length) clearSubmittedRustReferences(submission);
    $('prompt').value = '';
    attachments = [];
    draftRevision++;
    renderAttachments();
    drafts.delete(selectedDraft);
    closeCommandMenu();
  } else if (selectedDraft !== submission.draftKey) {
    const saved = drafts.get(submission.draftKey);
    if (
      saved?.revision === submission.revision &&
      saved.text === submission.text &&
      saved.images === submission.images
    ) {
      if (submission.references.length) clearSubmittedRustReferences(submission);
      drafts.delete(submission.draftKey);
    }
  }
  return true;
}

function currentRustGoalScope() {
  if (!S.active || previewSession) return null;
  const workspace = rustWorkspaces.find((row) => row.path === S.active.cwd);
  if (!workspace) return null;
  const identity = sessionIdentity(S.active),
    target = rustActiveTarget(S.active);
  return {
    identity,
    target,
    cwd: workspace.path,
    workspaceId: workspace.id,
    key: `acp-local-ide-existing-goal:${JSON.stringify([identity, workspace.id])}`
  };
}
function sameRustGoalScope(scope) {
  const current = currentRustGoalScope();
  return (
    !!scope &&
    !!current &&
    current.key === scope.key &&
    current.target.sessionId === scope.target.sessionId &&
    current.target.epoch === scope.target.epoch
  );
}
function saveRustGoalDraft() {
  if (!rustGoalScope || rustGoalBlocked) return false;
  try {
    sessionStorage.setItem(
      rustGoalScope.key,
      JSON.stringify({
        id: goalSelectedId,
        revision: goalRevision,
        baseline: goalBaseline,
        fields: Object.fromEntries(
          ['title', 'now', 'blocker', 'next'].map((field) => [field, $(`goal-${field}`).value])
        ),
        create: rustGoalCreate
      })
    );
    return true;
  } catch {
    rustGoalNotice.textContent = 'このタブの Goal 下書きを保存できません。保存操作は行えません。';
    return false;
  }
}
function syncRustGoalContext() {
  const next = currentRustGoalScope();
  if (next?.key === rustGoalScope?.key && next?.target.epoch === rustGoalScope?.target.epoch) return;
  const sameDraft = next && rustGoalScope && next.key === rustGoalScope.key;
  rustGoalScope = next;
  rustGoalGeneration++;
  rustGoalReady = false;
  S.goals = [];
  goalListSignature = '';
  if (!sameDraft) {
    rustGoalRevision++;
    rustGoalBlocked = false;
    rustGoalCreate = null;
    goalSelectedId = null;
    goalRevision = 0;
    goalBaseline = JSON.stringify({ title: '', now: '', blocker: '', next: '' });
    for (const field of ['title', 'now', 'blocker', 'next']) $(`goal-${field}`).value = '';
    $('goal-id').value = '';
    rustGoalFirstSelection = !!next;
    if (next) {
      try {
        const raw = sessionStorage.getItem(next.key);
        if (raw !== null) {
          const draft = JSON.parse(raw);
          const validFields = (fields) =>
            fields &&
            typeof fields === 'object' &&
            ['title', 'now', 'blocker', 'next'].every((field) => typeof fields[field] === 'string');
          if (
            !draft ||
            !validFields(draft.fields) ||
            typeof draft.baseline !== 'string' ||
            !validFields(JSON.parse(draft.baseline)) ||
            !(draft.id === null || (typeof draft.id === 'string' && draft.id)) ||
            !Number.isSafeInteger(draft.revision) ||
            draft.revision < 0 ||
            (draft.id !== null && draft.revision < 1) ||
            !(
              draft.create === null ||
              (typeof draft.create?.id === 'string' &&
                /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(draft.create.id) &&
                validFields(draft.create.fields) &&
                draft.id === null)
            )
          )
            throw new Error('invalid Goal draft');
          goalSelectedId = draft.id;
          goalRevision = draft.revision;
          goalBaseline = draft.baseline;
          rustGoalCreate = draft.create;
          $('goal-id').value = draft.id ?? '';
          for (const field of ['title', 'now', 'blocker', 'next']) $(`goal-${field}`).value = draft.fields[field];
          rustGoalFirstSelection = false;
        }
      } catch {
        rustGoalBlocked = true;
        rustGoalNotice.textContent = 'このタブの Goal 下書きを読み取れません。保存内容は変更していません。';
      }
    }
  }
  if (!rustGoalBlocked)
    rustGoalNotice.textContent = next ? 'Goal を取得中…' : '実行中の会話と作業場所を選択してください。';
  renderGoals();
  if (next) void refreshRustGoals().catch(showError);
}
async function refreshRustGoals() {
  const scope = rustGoalScope;
  if (!scope || !sameRustGoalScope(scope)) return;
  const generation = ++rustGoalGeneration;
  rustGoalReady = false;
  if (!rustGoalBlocked) rustGoalNotice.textContent = 'Goal を取得中…';
  renderGoals();
  try {
    const result = await api('/api/goals/list', { target: scope.target, workspaceId: scope.workspaceId });
    if (generation !== rustGoalGeneration || !sameRustGoalScope(scope)) return;
    const ids = new Set();
    if (!Array.isArray(result?.goals) || result.goals.length > 100) throw new Error('Goal 一覧が不正です。');
    const rows = result.goals.map((row) => {
      if (
        typeof row?.id !== 'string' ||
        !row.id ||
        ids.has(row.id) ||
        row.cwd !== scope.cwd ||
        !Number.isSafeInteger(row.revision) ||
        row.revision < 1 ||
        !['title', 'now', 'blocker', 'next'].every((field) => typeof row[field] === 'string') ||
        !(row.updatedAt === null || typeof row.updatedAt === 'string')
      )
        throw new Error('Goal の識別情報が不正です。');
      ids.add(row.id);
      return { ...row, updatedAt: row.updatedAt ?? '' };
    });
    S.goals = rows;
    rustGoalReady = true;
    if (!rustGoalBlocked) {
      const selected = rows.find((row) => row.id === goalSelectedId);
      rustGoalNotice.textContent = rustGoalCreate
        ? '作成結果は未確認です。同じ内容で再試行するか、一覧を確認してください。'
        : goalSelectedId && (!selected || (selected.revision !== goalRevision && goalChanged()))
          ? '保存先が変更または削除されました。下書きは残しています。内容を確認してください。'
          : 'Goal は作業場所ごとに保存されます。';
    }
    renderGoals();
  } catch (error) {
    if (generation !== rustGoalGeneration || !sameRustGoalScope(scope)) return;
    rustGoalNotice.textContent = `Goal 一覧を取得できません: ${error.message}`;
    renderGoals();
  }
}
async function saveRustGoal() {
  const scope = rustGoalScope,
    fields = goalFields();
  if (
    !scope ||
    !sameRustGoalScope(scope) ||
    !online ||
    !rustGoalReady ||
    rustGoalBlocked ||
    rustGoalBusy ||
    !fields.title
  ) {
    throw new Error('会話と Goal の保存状態を確認してください。');
  }
  const id = goalSelectedId,
    revision = goalRevision;
  if (id && !S.goals.some((row) => row.id === id && row.revision === revision)) {
    throw new Error('Goal が変更または削除されました。下書きを確認してください。');
  }
  if (!id) {
    if (rustGoalCreate && JSON.stringify(rustGoalCreate.fields) !== JSON.stringify(fields)) {
      throw new Error(
        '前回の作成結果は未確認です。同じ内容に戻して再試行するか、結果を確認してから新しい Goal を選んでください。'
      );
    }
    rustGoalCreate ??= { id: crypto.randomUUID(), fields };
  }
  if (!saveRustGoalDraft()) throw new Error('再送時の重複を防ぐため、Goal の下書きを保存してください。');
  const attempt = { scope, revision: rustGoalRevision };
  rustGoalBusy = attempt;
  renderGoals();
  try {
    const result = await api(id ? '/api/goals/update' : '/api/goals/create', {
      target: scope.target,
      workspaceId: scope.workspaceId,
      id: id ?? rustGoalCreate.id,
      fields,
      ...(id ? { revision } : {})
    });
    if (rustGoalBusy !== attempt || !sameRustGoalScope(scope) || rustGoalRevision !== attempt.revision) return;
    if (
      !result ||
      result.id !== (id ?? rustGoalCreate.id) ||
      result.cwd !== scope.cwd ||
      !Number.isSafeInteger(result.revision) ||
      result.revision < 1 ||
      (id && result.revision !== revision + 1) ||
      !['title', 'now', 'blocker', 'next'].every((field) => result[field] === fields[field])
    ) {
      throw new Error('Goal の保存結果を確認できません。');
    }
    rustGoalCreate = null;
    const persisted = loadGoal({ ...result, updatedAt: result.updatedAt ?? '' });
    rustGoalNotice.textContent = 'Goal を保存しました。';
    toast(T.saved);
    await refreshRustGoals();
    if (!persisted && sameRustGoalScope(scope))
      rustGoalNotice.textContent =
        'Goal は保存されましたが、このタブの下書きを更新できませんでした。再読込後に一覧を確認してください。';
  } catch (error) {
    if (rustGoalBusy === attempt && sameRustGoalScope(scope)) {
      rustGoalNotice.textContent = `保存結果を確認できません。下書きは残しています: ${error.message}`;
    }
  } finally {
    if (rustGoalBusy === attempt) {
      rustGoalBusy = null;
      renderGoals();
    }
  }
}
async function deleteRustGoal() {
  const scope = rustGoalScope,
    id = goalSelectedId,
    revision = goalRevision;
  if (
    !scope ||
    !sameRustGoalScope(scope) ||
    !online ||
    !rustGoalReady ||
    rustGoalBlocked ||
    rustGoalBusy ||
    !id ||
    !S.goals.some((row) => row.id === id && row.revision === revision)
  )
    throw new Error('削除対象の Goal を確認してください。');
  if (
    !confirm(
      `このGoalをアプリの現在のデータから削除しますか?${goalChanged() ? ' 未保存の変更も破棄されます。' : ''} 識別子と作業場所の削除記録、移行元とバックアップは残ります。`
    )
  )
    return;
  if (!sameRustGoalScope(scope) || goalSelectedId !== id || goalRevision !== revision) return;
  const attempt = { scope, revision: rustGoalRevision };
  rustGoalBusy = attempt;
  renderGoals();
  try {
    const result = await api('/api/goals/delete', {
      target: scope.target,
      workspaceId: scope.workspaceId,
      id,
      revision
    });
    if (rustGoalBusy !== attempt || !sameRustGoalScope(scope) || rustGoalRevision !== attempt.revision) return;
    if (result?.deleted !== true) throw new Error('削除結果を確認できません。');
    rustGoalCreate = null;
    const persisted = loadGoal(null);
    toast(T.saved);
    await refreshRustGoals();
    if (!persisted && sameRustGoalScope(scope))
      rustGoalNotice.textContent =
        'Goal は削除されましたが、このタブの下書きを更新できませんでした。再読込後に一覧を確認してください。';
  } catch (error) {
    if (rustGoalBusy === attempt && sameRustGoalScope(scope)) {
      await refreshRustGoals();
      if (sameRustGoalScope(scope))
        rustGoalNotice.textContent = `削除結果を確認できません。Goal を確認してください: ${error.message}`;
    }
  } finally {
    if (rustGoalBusy === attempt) {
      rustGoalBusy = null;
      renderGoals();
    }
  }
}

function goalWorkspace() {
  return S.active?.cwd ?? '';
}
function workspaceGoals() {
  return (S.goals ?? [])
    .filter((g) => g.cwd === goalWorkspace())
    .sort((a, b) => b.updatedAt.localeCompare(a.updatedAt));
}
function goalSelectionKey() {
  return `copilot-local-goal:${goalWorkspace()}`;
}
function goalFields() {
  return {
    title: $('goal-title').value.trim(),
    now: $('goal-now').value.trim(),
    blocker: $('goal-blocker').value.trim(),
    next: $('goal-next').value.trim()
  };
}
function goalChanged() {
  return JSON.stringify(goalFields()) !== goalBaseline;
}
function preferredGoalId(rows) {
  let id = null;
  try {
    id = localStorage.getItem(goalSelectionKey());
  } catch {
    /* Selection is optional. */
  }
  return rows.some((g) => g.id === id) ? id : (rows[0]?.id ?? null);
}
function selectedGoal() {
  const rows = workspaceGoals();
  if (goalSelectedId) return rows.find((g) => g.id === goalSelectedId) ?? null;
  return rows.find((g) => g.id === goalSelectedId) ?? rows.find((g) => g.id === preferredGoalId(rows)) ?? null;
}
function loadGoal(row) {
  goalSelectedId = row?.id ?? null;
  goalRevision = row?.revision ?? 0;
  $('goal-id').value = goalSelectedId ?? '';
  for (const [id, field] of [
    ['goal-title', 'title'],
    ['goal-now', 'now'],
    ['goal-blocker', 'blocker'],
    ['goal-next', 'next']
  ]) {
    $(id).value = row?.[field] ?? '';
  }
  goalBaseline = JSON.stringify(goalFields());
  try {
    if (row) localStorage.setItem(goalSelectionKey(), row.id);
    else localStorage.removeItem(goalSelectionKey());
  } catch {}
  $('goal-delete').disabled = !goalSelectedId;
  $('goal-import').disabled = !goalFields().title || !S.active || !!previewSession;
  goalListSignature = '';
  renderGoalList();
  return saveRustGoalDraft();
}
function pickGoal(id, ask = true) {
  if (rustGoalBlocked || rustGoalBusy) return false;
  if (id === goalSelectedId && workspaceGoals().find((row) => row.id === id)?.revision === goalRevision) return true;
  if (
    ask &&
    (goalChanged() || rustGoalCreate) &&
    !confirm(
      rustGoalCreate
        ? '未保存の変更を破棄して別のGoalを開きますか? 保存結果が未確認の作成は完了している場合があります。'
        : '未保存の変更を破棄して別のGoalを開きますか?'
    )
  )
    return false;
  rustGoalCreate = null;
  loadGoal(workspaceGoals().find((g) => g.id === id) ?? null);
  return true;
}
function renderGoalList() {
  const rows = workspaceGoals();
  const signature = JSON.stringify([rows.map((g) => [g.id, g.title, g.revision]), goalSelectedId]);
  if (signature === goalListSignature) return;
  goalListSignature = signature;
  const list = $('goal-list');
  list.replaceChildren();
  for (const goal of rows) {
    const item = el('button', `goal-row${goal.id === goalSelectedId ? ' selected' : ''}`);
    item.type = 'button';
    item.dataset.goalId = goal.id;
    item.setAttribute('aria-current', goal.id === goalSelectedId ? 'true' : 'false');
    item.append(icon('target'), el('span', '', goal.title));
    item.addEventListener('click', () => pickGoal(goal.id));
    list.append(item);
  }
  if (!rows.length) list.append(el('p', 'goal-empty', 'Goalはありません'));
}
function renderGoals() {
  const cwd = goalWorkspace(),
    rows = workspaceGoals();
  $('goal-project').textContent = cwd;
  if (rustGoalFirstSelection && rustGoalReady && !rustGoalBusy && !rustGoalBlocked) {
    rustGoalFirstSelection = false;
    loadGoal(rows.find((g) => g.id === preferredGoalId(rows)) ?? null);
  } else if (goalSelectedId && !rustGoalBusy && !rustGoalBlocked && !goalChanged() && !rustGoalCreate) {
    const saved = rows.find((g) => g.id === goalSelectedId);
    if (saved && saved.revision !== goalRevision) loadGoal(saved);
  }
  renderGoalList();
  const disabled = !rustGoalScope || !rustGoalReady || rustGoalBlocked || !!rustGoalBusy || !online || !!previewSession;
  for (const id of ['goal-title', 'goal-now', 'goal-blocker', 'goal-next', 'goal-save']) $(id).disabled = disabled;
  $('goal-new').disabled = !rustGoalScope || !!rustGoalBusy || !online || (!rustGoalReady && !rustGoalBlocked);
  $('goal-delete').disabled = disabled || !goalSelectedId;
  $('goal-import').disabled = disabled || !goalFields().title;
}
function goalContext(goal) {
  return [
    '[Task Focus]',
    `Goal: ${goal.title}`,
    `Now: ${goal.now || '—'}`,
    `Blocker: ${goal.blocker || '—'}`,
    `Next: ${goal.next || '—'}`,
    '[/Task Focus]'
  ].join('\n');
}
function importGoal(goal) {
  if (!S.active || previewSession) throw new Error('実行対象の会話に戻ってから取り込んでください。');
  if (!goal?.title?.trim()) throw new Error('Goalを選択してください。');
  const prompt = $('prompt'),
    current = prompt.value;
  const content = goalContext(goal);
  if (new TextEncoder().encode(current + content).length > 128 * 1024) throw new Error('入力欄の上限を超えます。');
  if (current.trim() === '/goal') {
    prompt.setRangeText(content, 0, current.length, 'end');
  } else {
    const before = current.slice(0, prompt.selectionStart);
    const after = current.slice(prompt.selectionEnd);
    const fragment = `${before && !before.endsWith('\n') ? '\n\n' : ''}${content}${after && !after.startsWith('\n') ? '\n\n' : ''}`;
    prompt.setRangeText(fragment, prompt.selectionStart, prompt.selectionEnd, 'end');
  }
  prompt.dispatchEvent(new Event('input', { bubbles: true }));
  closeFloating(false);
  prompt.focus({ preventScroll: true });
}
async function saveGoal(event) {
  event.preventDefault();
  return saveRustGoal();
}
async function deleteGoal() {
  return deleteRustGoal();
}
function renderAcpPlan() {
  const plan = previewSession ? null : S.active?.plan;
  const invalid = !previewSession && S.active?.planInvalid === true;
  const entries = Array.isArray(plan) ? plan : [];
  $('acp-plan').hidden = !entries.length && !invalid;
  if (!entries.length && !invalid) return;
  const list = $('acp-plan-list');
  list.replaceChildren();
  if (invalid) {
    $('acp-plan-progress').textContent = '不明';
    list.append(el('li', 'muted', 'エージェントのプランを読み取れませんでした。履歴を確認してください。'));
    return;
  }
  const complete = entries.filter((e) => e?.status === 'completed').length;
  $('acp-plan-progress').textContent = `${complete}/${entries.length}`;
  for (const entry of entries) {
    const value = planEntryPresentation(entry);
    const item = el(
      'li',
      `acp-plan-entry ${['pending', 'completed', 'in_progress', 'cancelled'].includes(entry?.status) ? entry.status : 'unknown'}`
    );
    const marker = el('span', 'acp-plan-marker', value.marker);
    marker.setAttribute('aria-hidden', 'true');
    item.append(
      marker,
      el('span', 'acp-plan-text', value.content),
      el('span', 'acp-plan-meta', `${value.status}・優先度 ${value.priority}`)
    );
    list.append(item);
  }
}

function attachmentSignatureMatches(mimeType, data) {
  const header = atob(data.slice(0, 16));
  switch (mimeType) {
    case 'image/png':
      return header.startsWith('\x89PNG\r\n\x1a\n');
    case 'image/jpeg':
      return header.startsWith('\xff\xd8\xff');
    case 'image/gif':
      return header.startsWith('GIF87a') || header.startsWith('GIF89a');
    case 'image/webp':
      return header.startsWith('RIFF') && header.slice(8, 12) === 'WEBP';
    default:
      return false;
  }
}

function renderAttachments() {
  const tray = $('attachment-preview');
  tray.replaceChildren();
  tray.hidden = !attachments.length;
  for (const [index, image] of attachments.entries()) {
    const tile = el('div', 'attachment-tile');
    const preview = el('img');
    preview.alt = `添付画像 ${index + 1}`;
    preview.src = `data:${image.mimeType};base64,${image.data}`;
    const remove = iconControl(el('button', 'attachment-remove'), 'x', '画像を削除');
    remove.disabled = imageReading;
    remove.addEventListener('click', () => {
      attachments = attachments.filter((_, i) => i !== index);
      draftRevision++;
      renderAttachments();
      updateConfigControls();
    });
    tile.append(preview, remove);
    tray.append(tile);
  }
}

async function attachFiles(files) {
  if (!files.length) return;
  if (
    previewSession ||
    imageReading ||
    pending ||
    !online ||
    !S.connected ||
    !S.active ||
    (S.phase !== 'idle' && !canQueuePrompt())
  ) {
    throw new Error('\u753b\u50cf\u3092\u8ffd\u52a0\u3067\u304d\u307e\u305b\u3093\u3002');
  }
  if (!imageSupported())
    throw new Error(
      '\u3053\u306eCopilot CLI\u306fACP\u3067\u306e\u753b\u50cf\u5165\u529b\u3092\u63d0\u4f9b\u3057\u3066\u3044\u307e\u305b\u3093\u3002'
    );
  const existing = attachments;
  const generation = draftGeneration;
  const sessionId = selectedDraft;
  const current = () => generation === draftGeneration && sessionId === selectedDraft && existing === attachments;
  let total = existing.reduce((sum, image) => sum + image.size, 0);
  // Validate the whole batch before reading; never leave an invisible accepted prefix.
  for (const file of files) {
    if (!['image/png', 'image/jpeg', 'image/gif', 'image/webp'].includes(file.type))
      throw new Error(
        'PNG / JPEG / GIF / WebP \u306e\u753b\u50cf\u3092\u9078\u629e\u3057\u3066\u304f\u3060\u3055\u3044\u3002'
      );
    total += file.size;
    if (!file.size || file.size > 5 * 1024 * 1024 || total > 6 * 1024 * 1024 || existing.length + files.length > 4) {
      throw new Error(
        '\u753b\u50cf\u306f\u6700\u59274\u679a\u3001\u5408\u8a086 MiB\uff081\u679a5 MiB\uff09\u307e\u3067\u3067\u3059\u3002'
      );
    }
  }
  imageReading = true;
  renderAttachments();
  updateConfigControls();
  try {
    const staged = [];
    for (const file of files) {
      const dataUrl = await new Promise((resolve, reject) => {
        const reader = new FileReader();
        reader.onload = () => resolve(reader.result);
        reader.onerror = () =>
          reject(
            reader.error ??
              new Error('\u753b\u50cf\u3092\u8aad\u307f\u8fbc\u3081\u307e\u305b\u3093\u3067\u3057\u305f\u3002')
          );
        reader.onabort = () =>
          reject(
            new Error('\u753b\u50cf\u306e\u8aad\u307f\u8fbc\u307f\u3092\u4e2d\u6b62\u3057\u307e\u3057\u305f\u3002')
          );
        reader.readAsDataURL(file);
      });
      const match = /^data:image\/(?:png|jpeg|gif|webp);base64,(.+)$/is.exec(dataUrl);
      if (!match)
        throw new Error('\u753b\u50cf\u3092\u8aad\u307f\u8fbc\u3081\u307e\u305b\u3093\u3067\u3057\u305f\u3002');
      if (!attachmentSignatureMatches(file.type, match[1])) {
        throw new Error('画像の内容とファイル形式が一致しません。');
      }
      const image = new Image();
      image.src = dataUrl;
      try {
        await image.decode();
      } catch {
        throw new Error('画像を表示できません。画像ファイルが破損していないか確認してください。');
      }
      staged.push({ mimeType: file.type, data: match[1], size: file.size });
    }
    // A -> B -> A also invalidates the read. A late FileReader must not change a new draft.
    if (!current()) return;
    attachments = [...existing, ...staged];
    draftRevision++;
  } catch (error) {
    if (current()) throw error;
  } finally {
    imageReading = false;
    renderAttachments();
    updateConfigControls();
  }
}

function activePromptQueue() {
  return promptQueues.get(sessionIdentity(S.active));
}

function canQueuePrompt() {
  return !!activePromptQueue() || S.phase === 'running';
}

function promptQueueTargetMatches(queue) {
  return queue.bootId === S.bootId && queue.epoch === S.active?.epoch && queue.identity === sessionIdentity(S.active);
}

function validateQueuedPrompt({ text, images, references }) {
  if (!text.trim() && !images.length && !references.length)
    throw new Error('メッセージを入力するか、添付を追加してください。');
  if (new TextEncoder().encode(text).length > 128 * 1024) throw new Error('メッセージは128 KiBまでです。');
  if (/^[!/]/.test(text.trimStart())) throw new Error('コマンドは入力待ちのときに送信してください。');
}

function enqueuePrompt(submission) {
  validateQueuedPrompt(submission);
  let queue = activePromptQueue();
  if (!queue) {
    const sameTurn =
      S.phase === 'running' && lastPromptRecord?.bootId === S.bootId && recordTargetsActive(lastPromptRecord, S.active);
    queue = {
      identity: sessionIdentity(S.active),
      bootId: S.bootId,
      epoch: S.active.epoch,
      entries: [],
      edit: null,
      pause: '',
      branch: null,
      turn: sameTurn ? lastPromptRecord.turn : null,
      waitAfterSeq: sameTurn ? lastPromptRecord.seq - 1 : Math.max(S.seq, seenSeq)
    };
    promptQueues.set(queue.identity, queue);
  }
  queue.entries.push({
    id: crypto.randomUUID(),
    text: submission.text,
    images: submission.images,
    references: submission.references
  });
  clearSubmittedDraft(submission);
  renderPromptQueue();
  $('prompt-queue-items').scrollTop = $('prompt-queue-items').scrollHeight;
  updateConfigControls();
}

function removeQueuedPrompt(queue, entry) {
  const index = queue.entries.indexOf(entry);
  if (index < 0 || queuedPromptRequest?.entry === entry) return;
  if (queue.edit?.entry === entry) queue.edit = null;
  if (index === 0) queue.branch = null;
  queue.entries.splice(index, 1);
  if (!queue.entries.length) promptQueues.delete(queue.identity);
  renderPromptQueue();
  updateConfigControls();
}

function renderPromptQueue() {
  const queue = previewSession ? null : (activePromptQueue() ?? null);
  renderedPromptQueue = queue;
  $('prompt-queue').hidden = !queue;
  const list = $('prompt-queue-items'),
    scroll = list.scrollTop,
    status = $('prompt-queue-status');
  const resume = $('prompt-queue-resume');
  list.replaceChildren();
  if (!queue) return;
  $('prompt-queue-title').textContent = `送信待ち ${queue.entries.length} 件`;
  status.textContent = queue.pause;
  status.hidden = !queue.pause;
  resume.hidden = !queue.pause;
  for (const entry of queue.entries) {
    const item = el('li', 'prompt-queue-item');
    const content = el('div', 'prompt-queue-content');
    const sending = queuedPromptRequest?.entry === entry;
    if (queue.edit?.entry !== entry && entry.text) content.append(el('div', 'prompt-queue-text', entry.text));
    const meta = [
      entry.images.length ? `画像 ${entry.images.length} 件` : '',
      ...fileReferenceLabels(entry.references),
      sending ? '送信中' : entry.uncertain ? '送信結果未確認' : ''
    ].filter(Boolean);
    if (meta.length) content.append(el('div', 'prompt-queue-meta', meta.join('・')));
    item.append(content);
    const actions = el('div', 'prompt-queue-actions');
    const edit = el('button', 'subtle', '編集');
    edit.type = 'button';
    edit.disabled = sending || !!entry.uncertain || !!queue.edit;
    edit.addEventListener('click', () => {
      queue.edit = { entry, text: entry.text, images: entry.images, references: entry.references };
      renderPromptQueue();
      list.querySelector('textarea')?.focus();
    });
    const remove = el('button', 'subtle', '削除');
    remove.type = 'button';
    remove.disabled = sending;
    remove.addEventListener('click', () => {
      removeQueuedPrompt(queue, entry);
      $('prompt').focus();
    });
    actions.append(edit, remove);
    item.append(actions);
    if (queue.edit?.entry === entry) {
      const form = el('form', 'prompt-queue-edit');
      const field = el('textarea');
      field.rows = 3;
      field.setAttribute('aria-label', '待機中のメッセージを編集');
      field.value = queue.edit.text;
      field.addEventListener('input', () => {
        queue.edit.text = field.value;
      });
      const buttons = el('div', 'prompt-queue-actions');
      const save = el('button', 'subtle', T.save);
      save.type = 'submit';
      const cancel = el('button', 'subtle', T.cancel);
      cancel.type = 'button';
      const finishEditing = () => {
        queue.edit = null;
        renderPromptQueue();
        $('prompt').focus();
        updateConfigControls();
      };
      form.addEventListener(
        'submit',
        guard((event) => {
          event.preventDefault();
          const next = { text: field.value, images: queue.edit.images, references: queue.edit.references };
          validateQueuedPrompt(next);
          Object.assign(entry, next);
          finishEditing();
        })
      );
      cancel.addEventListener('click', finishEditing);
      buttons.append(save, cancel);
      form.append(field);
      for (const [kind, labels] of [
        ['images', queue.edit.images.map((_, index) => `画像 ${index + 1}`)],
        ['references', fileReferenceLabels(queue.edit.references)]
      ]) {
        for (const [index, label] of labels.entries()) {
          const attachment = el('div', 'prompt-queue-edit-attachment');
          const removeAttachment = el('button', 'subtle', '削除');
          removeAttachment.type = 'button';
          removeAttachment.setAttribute('aria-label', `${label} を待機中のメッセージから削除`);
          const value = queue.edit[kind][index];
          removeAttachment.addEventListener('click', () => {
            queue.edit[kind] = queue.edit[kind].filter((attachment) => attachment !== value);
            attachment.remove();
            field.focus();
          });
          attachment.append(el('span', '', label), removeAttachment);
          form.append(attachment);
        }
      }
      form.append(buttons);
      item.append(form);
    }
    list.append(item);
  }
  list.scrollTop = scroll;
}

function pausePromptQueue(queue, message) {
  if (queue.pause === message) return;
  queue.pause = message;
  if (renderedPromptQueue === queue) renderPromptQueue();
}

function observePromptQueueRecord(record) {
  if (!['user', 'turn_end', 'turn_error'].includes(record.type) || !record.turn) return;
  lastPromptRecord = record;
  const queue = activePromptQueue();
  if (record.type === 'user' && queue && promptQueueTargetMatches(queue) && record.seq > queue.waitAfterSeq) {
    queue.turn = record.turn;
    queue.waitAfterSeq = record.seq;
  }
}

function promptQueueReady() {
  return (
    online &&
    S.connected &&
    S.phase === 'idle' &&
    !pending &&
    !rustConfigBarrier &&
    !queuedPromptRequest &&
    !S.permissions?.length &&
    !S.elicitations?.length
  );
}

async function drainPromptQueue() {
  const queue = activePromptQueue();
  if (!queue || queue.pause || queue.edit || !promptQueueTargetMatches(queue) || !promptQueueReady()) return;
  if (queue.waitAfterSeq !== null) {
    // The record identifies the finished turn, while the state confirms the
    // backend has processed it and is ready. Neither alone permits a send.
    const record = lastPromptRecord;
    if (
      !record ||
      record.bootId !== S.bootId ||
      !recordTargetsActive(record, S.active) ||
      record.seq <= queue.waitAfterSeq ||
      S.seq < record.seq ||
      (queue.turn && record.turn !== queue.turn) ||
      !['turn_end', 'turn_error'].includes(record.type)
    )
      return;
    if (record.type !== 'turn_end' || record.data?.stopReason !== 'end_turn' || S.active.lastOutcome !== 'completed') {
      pausePromptQueue(queue, '先行ターンが正常に完了しなかったため、送信を一時停止しました。');
      updateConfigControls();
      return;
    }
  }
  const entry = queue.entries[0],
    branch = queue.branch;
  const target = rustActiveTarget(S.active);
  queuedPromptRequest = { entry };
  queue.waitAfterSeq = Math.max(S.seq, seenSeq);
  queue.turn = null;
  renderPromptQueue();
  updateConfigControls();
  try {
    const body = makePromptBody(entry, target, entry.id, branch);
    const result = await api('/api/prompt', body);
    const turn = result?.turnId;
    if (typeof turn !== 'string' || !turn || result.alreadyRecorded !== false) {
      throw new Error('送信結果を確認できません。');
    }
    queue.turn ??= turn;
    queue.entries.shift();
    queue.branch = null;
    if (!queue.entries.length) promptQueues.delete(queue.identity);
  } catch (error) {
    if (error.details?.kind === 'branch_changed') {
      queue.branch = (typeof error.details.current === 'string' && error.details.current) || null;
      pausePromptQueue(
        queue,
        queue.branch
          ? '作業ブランチが変わったため、送信を一時停止しました。'
          : '現在のブランチを確認できません。会話を開き直してください。'
      );
    } else if (submissionRejectedBeforeSend(error)) {
      queue.branch = null;
      pausePromptQueue(queue, `送信を一時停止しました。 ${error.message}`);
    } else {
      entry.uncertain = true;
      pausePromptQueue(queue, '送信結果を確認できません。履歴を確認して、この項目を削除してから再開してください。');
    }
  } finally {
    queuedPromptRequest = null;
    renderPromptQueue();
    updateConfigControls();
  }
}

function resumePromptQueue() {
  const queue = activePromptQueue();
  if (!queue?.pause || previewSession || queue.edit || queue.entries[0]?.uncertain || !promptQueueReady()) return;
  if (queue.branch && !confirm(`現在のブランチ「${queue.branch}」で最初の待機メッセージを送信しますか?`)) return;
  queue.bootId = S.bootId;
  queue.epoch = S.active.epoch;
  queue.waitAfterSeq = null;
  queue.turn = null;
  queue.pause = '';
  renderPromptQueue();
  updateConfigControls();
}

function restoreActionFocus(control, next = $('prompt')) {
  const focused = document.activeElement;
  if ((focused === control || focused === document.body) && !previewSession && !document.querySelector('dialog[open]'))
    next.focus({ preventScroll: true });
}

function updateConfigControls() {
  $('reopen-workspace').hidden = !savedSessionRecoveryWorkspace();
  const queue = activePromptQueue();
  if (queue && (!online || !S.connected || !promptQueueTargetMatches(queue)) && !queue.pause) {
    pausePromptQueue(queue, '接続が変わったため、送信を一時停止しました。');
  }
  if (renderedPromptQueue !== (previewSession ? null : (queue ?? null))) renderPromptQueue();
  $('prompt-queue-resume').disabled = !promptQueueReady() || !!queue?.edit || !!queue?.entries[0]?.uncertain;
  if (queue && !queue.pause) void drainPromptQueue().catch(showError);
  const busy =
    !!previewSession ||
    pending ||
    !!queuedPromptRequest ||
    imageReading ||
    !online ||
    S.phase !== 'idle' ||
    !S.connected;
  const queueMode = canQueuePrompt();
  const canCompose =
    !previewSession &&
    !pending &&
    !imageReading &&
    online &&
    S.connected &&
    !!S.active &&
    (S.phase === 'idle' || queueMode);
  updateRustConfigControls(busy);
  $('prompt').readOnly = !!previewSession;
  $('return-live').hidden = !previewSession;
  $('resume-view').hidden = !previewSession;
  $('resume-view').disabled = pending || !online || !['idle', 'offline'].includes(S.phase);
  $('rust-resume-yolo').hidden = !previewSession;
  $('rust-resume-yolo').disabled = $('resume-view').disabled;
  $('rust-resume-model').hidden = !previewSession;
  $('rust-resume-model').disabled = $('resume-view').disabled;
  $('send').disabled = !canCompose || (!$('prompt').value.trim() && !attachments.length && !rustReferences.length);
  $('send').classList.toggle('queued', queueMode);
  $('send').title = queueMode ? 'キューに追加' : T.send;
  $('send').setAttribute('aria-label', $('send').title);
  $('send-queue-label').hidden = !queueMode;
  $('attach-image').disabled = !canCompose || !imageSupported();
  $('import-goal').disabled = !S.active || !!previewSession;
  const stop = $('stop');
  const hideStop = !!previewSession || S.phase !== 'running';
  const sameStopView =
    online && !previewSession && stopFocusRequest?.view === viewRequest && stopFocusRequest.stream === rustActiveStream;
  const restoreStopFocus = hideStop && sameStopView && document.activeElement === stop;
  if (hideStop || !sameStopView) stopFocusRequest = null;
  stop.hidden = hideStop;
  $('send').hidden = !queueMode && !['idle', 'offline'].includes(S.phase);
  stop.disabled = !!previewSession || !online;
  if (restoreStopFocus) restoreActionFocus(stop);
  $('run-status').textContent = previewSession
    ? '履歴を閲覧中'
    : pending
      ? T.configuring
      : !online
        ? T.offline
        : (T[S.phase] ?? S.phase);
  $('run-indicator').classList.toggle('online', online && S.connected);
  $('run-indicator').classList.toggle(
    'busy',
    !previewSession && (pending || ['running', 'connecting', 'closing', 'loading'].includes(S.phase))
  );
  $('run-indicator').title = $('run-status').textContent;
  $('refresh-sessions').disabled = !online;
  $('new-chat').disabled = pending || !!queuedPromptRequest || !online || !['idle', 'offline'].includes(S.phase);
  $('welcome-new').disabled = $('new-chat').disabled;
  $('history-new').disabled = $('new-chat').disabled;
  $('connect').disabled = pending || !online || !['idle', 'offline'].includes(S.phase);
  $('export-current').hidden = !viewed();
  if (rustDiscoveryScope && !rustDiscoveryCurrent(rustDiscoveryScope))
    clearRustDiscovery('対象が変わりました。候補を更新してください。');
  else updateRustDiscoveryControls();
  renderRustMediaCleanup();
  $('rust-media-audit-button').disabled = !online || !!rustMediaAuditJob;
  rustMediaRecovery?.update();
  $('rust-storage-button').disabled = !online || !!rustStorageJob;
}

function invalidateRustStorage() {
  rustStorageGeneration++;
  rustStorageJob = null;
  $('rust-storage-status').textContent = '';
  $('rust-storage-button').disabled = !online;
}

async function inspectRustStorage() {
  if (!online || rustStorageJob || !$('rust-privacy').open) return;
  const credential = token,
    stream = rustActiveStream,
    generation = ++rustStorageGeneration,
    job = {};
  const current = () =>
    online &&
    token === credential &&
    rustActiveStream === stream &&
    rustStorageGeneration === generation &&
    rustStorageJob === job &&
    $('rust-privacy').open;
  rustStorageJob = job;
  $('rust-storage-button').disabled = true;
  $('rust-storage-status').textContent = '保存先を取得中…';
  try {
    const result = await api('/api/storage/info');
    if (!current()) return;
    if (
      !result ||
      typeof result !== 'object' ||
      Array.isArray(result) ||
      !(result.startupPath === null || (typeof result.startupPath === 'string' && result.startupPath.length > 0))
    ) {
      throw new Error('保存先の応答を確認できません。');
    }
    $('rust-storage-status').textContent =
      result.startupPath === null ? '起動時の保存先は UTF-8 で表せないため表示できません。' : result.startupPath;
  } catch {
    if (current())
      $('rust-storage-status').textContent = '保存先を取得できませんでした。接続を確認して再試行してください。';
  } finally {
    if (current()) {
      rustStorageJob = null;
      $('rust-storage-button').disabled = false;
    }
  }
}

function invalidateRustMediaAudit() {
  rustMediaAuditGeneration++;
  rustMediaAuditJob = null;
  rustMediaRecovery?.invalidate();
  $('rust-media-audit-status').textContent = '';
  $('rust-media-audit-button').disabled = !online;
}

async function inspectRustMedia() {
  if (!online || rustMediaAuditJob || !$('rust-media-audit').open) return;
  const credential = token,
    stream = rustActiveStream,
    generation = ++rustMediaAuditGeneration,
    job = {};
  const current = () =>
    online &&
    token === credential &&
    rustActiveStream === stream &&
    rustMediaAuditGeneration === generation &&
    rustMediaAuditJob === job &&
    $('rust-media-audit').open;
  rustMediaAuditJob = job;
  $('rust-media-audit-button').disabled = true;
  $('rust-media-audit-status').textContent = '検査中…';
  try {
    const result = await api('/api/media/inspect', {});
    if (!current()) return;
    $('rust-media-audit-status').textContent = formatMediaAudit(result);
  } catch (error) {
    if (!current()) return;
    $('rust-media-audit-status').textContent = '検査に失敗しました。結果はありません。';
    throw error;
  } finally {
    if (current()) {
      rustMediaAuditJob = null;
      $('rust-media-audit-button').disabled = false;
    }
  }
}

function renderRustMediaCleanup() {
  const section = $('rust-media-cleanup'),
    status = $('rust-media-cleanup-status'),
    retry = $('rust-media-cleanup-retry');
  section.hidden = online && rustMediaPending === 0 && !rustMediaBusy && !rustMediaDeletions.size;
  status.textContent =
    rustMediaBusy || rustMediaDeletions.size
      ? '画像の削除と状態を確認中です。'
      : !online || rustMediaPending === null
        ? '画像の削除待ち状態は未確認です。接続後に保存会話を更新して確認してください。'
        : `以前の会話削除による画像 ${rustMediaPending} 件が処理待ちです。旧形式データがある場合は保留されます。`;
  retry.disabled =
    !online || rustMediaBusy || rustMediaDeletions.size > 0 || rustMediaPending === null || rustMediaPending === 0;
}

async function retryRustMediaCleanup() {
  if (!online || rustMediaBusy || rustMediaDeletions.size || rustMediaPending === null || rustMediaPending === 0)
    return;
  const credential = token,
    stream = rustActiveStream,
    generation = rustMediaGeneration;
  if (
    !confirm(
      `アプリ全体で以前に削除された会話の画像 ${rustMediaPending} 件の処理を再試行します。一度に最大256件を確認し、共有されていない画像を削除します。旧形式データがある場合は保留します。バックアップやキューに含まれない旧画像は対象外です。実行しますか？`
    )
  )
    return;
  const current = () => online && token === credential && rustActiveStream === stream;
  if (!current() || generation !== rustMediaGeneration || rustMediaBusy || rustMediaDeletions.size)
    throw new Error('接続または画像の状態が変わったため中止しました。');
  rustMediaBusy = true;
  rustMediaPending = null;
  rustMediaGeneration++;
  invalidateRustMediaAudit();
  renderRustMediaCleanup();
  let failure = null;
  try {
    const result = await api('/api/media/cleanup', {});
    if (!Number.isSafeInteger(result?.pending) || result.pending < 0)
      throw new Error('削除処理の応答を確認できません。');
  } catch (error) {
    failure = error;
  }
  if (!current()) return;
  rustMediaGeneration++;
  rustMediaPending = null;
  try {
    await refreshRustLists(credential, current);
  } catch (error) {
    failure = new Error(`状態を再確認できません: ${error.message}`);
  } finally {
    if (current()) {
      rustMediaBusy = false;
      renderRustMediaCleanup();
    }
  }
  if (failure && current())
    throw new Error(
      `画像の削除結果は未確認です。自動再試行しません。保存会話を更新して状態を確認してください: ${failure.message}`
    );
}

const rustConfigIds = {
  'rust-mode-select': ['mode'],
  'model-select': ['model'],
  'effort-select': ['reasoning_effort', 'reasoningEffort', 'effort', 'fusionTier', 'fusion_tier', 'fusion-tier'],
  'context-select': ['contextTier', 'context_tier', 'context_size', 'context']
};

function rustConfigChoice(selectId) {
  const options = S.active?.configOptions;
  if (!Array.isArray(options)) return null;
  const modelMatches = options.filter((option) => option && (option.id === 'model' || option.category === 'model'));
  if (selectId === 'effort-select' && modelMatches.length > 1) return null;
  const model = modelMatches.length === 1 ? modelMatches[0] : null;
  const ids =
    selectId === 'effort-select'
      ? model?.currentValue === 'fusion' || S.active?.requestedFusion != null
        ? rustConfigIds[selectId].slice(3)
        : rustConfigIds[selectId].slice(0, 3)
      : rustConfigIds[selectId];
  const matches =
    selectId === 'model-select' ? modelMatches : options.filter((option) => option && ids.includes(option.id));
  if (matches.length !== 1 || matches[0].type !== 'select') return null;
  const config = matches[0],
    choices = [];
  if (selectId === 'rust-mode-select' && config.category !== 'mode') return null;
  if (
    typeof config.id !== 'string' ||
    !config.id ||
    config.id.length > 128 ||
    options.filter((option) => option?.id === config.id).length !== 1
  )
    return null;
  if (
    selectId === 'model-select' &&
    [
      'permission_mode',
      'permissionMode',
      'allow_all',
      'allowAll',
      'assisted_approval',
      'assistedApproval',
      ...rustConfigIds['effort-select'],
      ...rustConfigIds['context-select'],
      'mode'
    ].includes(config.id)
  )
    return null;
  function collect(items, depth) {
    if (!Array.isArray(items) || depth > 8) return false;
    for (const item of items) {
      if (!item || typeof item !== 'object') return false;
      if (Array.isArray(item.options)) {
        if (!collect(item.options, depth + 1)) return false;
      } else if (
        typeof item.value === 'string' &&
        item.value &&
        !choices.some((choice) => choice.value === item.value)
      ) {
        choices.push({
          value: item.value,
          name: typeof item.name === 'string' ? item.name : item.value,
          description: typeof item.description === 'string' ? item.description : ''
        });
      } else return false;
    }
    return true;
  }
  if (!collect(config.options, 0) || !choices.length) return null;
  if (selectId === 'rust-mode-select') {
    const known = ['agent', 'plan', 'autopilot'].map(
      (mode) => `https://agentclientprotocol.com/protocol/session-modes#${mode}`
    );
    return { config, choices: choices.filter((choice) => known.includes(choice.value)) };
  }
  return { config, choices };
}

function rustContextRestartRow() {
  const options = S.active?.configOptions;
  if (
    !Array.isArray(S.sessions) ||
    !Array.isArray(options) ||
    options.some(
      (option) => !option || typeof option.id !== 'string' || rustConfigIds['context-select'].includes(option.id)
    )
  )
    return null;
  if (S.active.requestedContext != null && !['inherit', 'default', 'long_context'].includes(S.active.requestedContext))
    return null;
  const row = findSessionForReference(S.sessions, S.active);
  return row && rustSavedHistoryCurrent(row) && row.cwd === S.active.cwd ? row : null;
}

function rustFusionRestartRow() {
  if (!Array.isArray(S.sessions) || !S.active) return null;
  const row = findSessionForReference(S.sessions, S.active);
  return row && rustSavedHistoryCurrent(row) && row.cwd === S.active.cwd ? row : null;
}

function rustCliFeatures() {
  const active = S.active;
  if (
    !online ||
    !S.connected ||
    S.phase !== 'idle' ||
    !active ||
    !Number.isSafeInteger(active.configRevision) ||
    !rustConfigChoice('model-select')
  )
    return null;
  const key = JSON.stringify([sessionIdentity(active), active.epoch, rustActiveGeneration]);
  if (
    rustCliProbe &&
    (rustCliProbe.key !== key || (rustCliProbe.status === 'error' && rustCliProbe.revision !== active.configRevision))
  ) {
    if (rustCliProbe.status === 'pending') return null;
    rustCliProbe = null;
  }
  if (!rustCliProbe) {
    const target = rustActiveTarget(active),
      revision = active.configRevision;
    const probe = { key, revision, status: 'pending' };
    rustCliProbe = probe;
    api('/api/cli-features', { target, revision })
      .then((result) => {
        if (typeof result?.fusionModel !== 'boolean' || typeof result?.fusionTierFlag !== 'boolean') {
          throw new Error('CLI の対応情報を確認できません。');
        }
        probe.features = result;
        probe.status = 'ready';
      })
      .catch(() => {
        probe.status = 'error';
      })
      .finally(() => {
        if (rustCliProbe === probe) updateConfigControls();
      });
  }
  return rustCliProbe;
}

function updateRustConfigControls(busy) {
  const probe = rustCliFeatures();
  const requestedModel =
    !previewSession && typeof S.active?.requestedModel === 'string' ? S.active.requestedModel : null;
  const fusion = S.active?.requestedFusion;
  const requestedFusion =
    fusion && typeof fusion === 'object' && (fusion.tier === null || ['standard', 'high', 'max'].includes(fusion.tier));
  const model = rustConfigChoice('model-select');
  const routingFusion = !!requestedFusion || model?.config.currentValue === 'fusion';
  for (const id of Object.keys(rustConfigIds)) {
    const node = $(id),
      available = rustConfigChoice(id);
    const restartRow = id === 'context-select' && !available ? rustContextRestartRow() : null;
    const control = node.closest('.config-control');
    control.hidden = !!previewSession || !S.active;
    if (restartRow) {
      const requested = S.active.requestedContext;
      const choices = [
        { value: '', name: requested === 'inherit' ? T.inheritContext : '要求値を確認できません' },
        { value: 'default', name: `${T.defaultContext} / ${T.reconnect}` },
        { value: 'long_context', name: `Long context / ${T.reconnect}` }
      ];
      selectOptions(node, choices, ['default', 'long_context'].includes(requested) ? requested : '', T.notAvailable);
      node.options[0].disabled = true;
      node.dataset.configId = '$context-restart';
      node.disabled = busy || !!rustConfigBarrier;
      node.title = '再起動時のコンテキスト要求（実際の適用状態は未確認）';
      continue;
    }
    const confirmed = available && available.choices.some((choice) => choice.value === available.config.currentValue);
    const choices = available ? [...available.choices] : [];
    if (
      id === 'model-select' &&
      available &&
      probe?.status === 'ready' &&
      probe.features.fusionModel &&
      !choices.some((choice) => choice.value === 'fusion')
    )
      choices.push({ value: '$fusion', name: 'Copilot Fusion' });
    if (
      id === 'model-select' &&
      available &&
      probe?.status === 'error' &&
      !choices.some((choice) => choice.value === '$fusion-retry')
    )
      choices.push({ value: '$fusion-retry', name: 'Fusion 対応の確認を再試行' });
    if (id === 'model-select' && requestedFusion && available?.config.currentValue !== 'fusion')
      choices.unshift({ value: '$fusion-pending', name: 'Copilot Fusion · CLI指定' });
    if (
      id === 'effort-select' &&
      routingFusion &&
      !available &&
      probe?.status === 'ready' &&
      probe.features.fusionModel &&
      probe.features.fusionTierFlag &&
      rustFusionRestartRow()
    ) {
      const tiers = ['default', 'standard', 'high', 'max'].map((value) => ({
        value,
        name: value === 'default' ? 'Default / CLI要求' : `${value} / CLI要求`
      }));
      selectOptions(node, tiers, requestedFusion ? (fusion.tier ?? 'default') : 'default', T.notAvailable);
      node.dataset.configId = '$fusion-tier-restart';
      node.disabled = busy || !!rustConfigBarrier;
      node.title = 'Fusion tier の CLI 要求（実際の適用状態は未確認）';
      node.setAttribute('aria-label', node.title);
      continue;
    }
    control.hidden ||= !available && !(id === 'model-select' && (requestedModel || requestedFusion));
    if (available && !confirmed) choices.unshift({ value: '', name: '現在値を確認できません' });
    const requested =
      online && S.connected && rustConfigBarrier?.selectId === id && available?.config.id === rustConfigBarrier.configId
        ? choices.find((choice) => choice.value === rustConfigBarrier.value)
        : null;
    if (requested) requested.name = `${requested.name}（適用中）`;
    const selected =
      requested?.value ??
      (id === 'model-select' && requestedFusion && available?.config.currentValue !== 'fusion'
        ? '$fusion-pending'
        : confirmed
          ? available.config.currentValue
          : '');
    selectOptions(node, choices, selected, S.active ? T.notAvailable : T.noSession);
    if (id === 'model-select' && requestedFusion && available?.config.currentValue !== 'fusion')
      [...node.options].find((option) => option.value === '$fusion-pending').disabled = true;
    if (available && !confirmed) node.options[0].disabled = true;
    if (id === 'rust-mode-select' && S.active?.yoloRequested !== true) {
      for (const option of node.options)
        if (option.value.endsWith('#autopilot')) {
          option.disabled = true;
          option.textContent = `${available.choices.find((choice) => choice.value === option.value)?.name ?? 'Autopilot'}（全許可を要求して再開が必要）`;
        }
    }
    node.dataset.configId = available?.config.id ?? '';
    node.disabled = busy || !!rustConfigBarrier || !available || !Number.isSafeInteger(S.active?.configRevision);
    node.title =
      available?.config.description ??
      (id === 'rust-mode-select'
        ? T.mode
        : id === 'context-select'
          ? T.context
          : id === 'model-select'
            ? T.model
            : T.effort);
    if (id === 'model-select') {
      const actualModel = confirmed ? available.config.currentValue : null;
      const note = requestedFusion
        ? `Fusion を CLI に要求 / ACP確認値: ${actualModel ?? '未取得'}（適用未確認）`
        : requestedModel && requestedModel !== actualModel
          ? `開始時の指定: ${requestedModel}${actualModel ? ` / 現在: ${actualModel}` : ''}`
          : '';
      $('model-note').textContent = note;
      if (note) {
        node.title = note;
        node.setAttribute('aria-describedby', 'model-note');
      } else node.removeAttribute('aria-describedby');
      control.title = node.title;
    }
    if (id === 'effort-select') node.setAttribute('aria-label', node.title);
  }
  const context = rustConfigChoice('context-select');
  const confirmed = context?.choices.some((choice) => choice.value === context.config.currentValue)
    ? context.config.currentValue
    : '未取得';
  const usage = S.active?.usage;
  $('context-note').textContent = !S.active
    ? ''
    : `${T.contextRequested}: ${S.active.requestedContext ?? '未取得'} / ACP確認値: ${confirmed} / ${usage?.size ? `${T.contextMeasured}: ${number(usage.size)} tokens` : T.contextUnverified}${requestedFusion ? ` / Fusion CLI要求: ${fusion.tier ?? 'default'}（適用未確認）` : ''}${probe?.status === 'error' ? ' / CLI の Fusion 対応を確認できません' : ''}${rustConfigBarrier ? ' / 設定結果の反映待ち' : ''}`;
}

function renderFilters() {
  const paths = [
    ...new Set(
      S.sessions
        .filter((r) => !r.deleted)
        .map((r) => r.cwd)
        .filter(Boolean)
    )
  ].sort();
  const previous = $('path-filter').value;
  selectOptions(
    $('path-filter'),
    [{ value: '', name: T.allDirectories }, ...paths.map((p) => ({ value: p, name: p }))],
    previous,
    T.allDirectories
  );
  const branches = [...new Set(S.sessions.flatMap((r) => [r.branch, ...(r.branches ?? [])]).filter(Boolean))].sort();
  selectOptions(
    $('branch-filter'),
    [{ value: '', name: T.allBranches }, ...branches.map((b) => ({ value: b, name: b }))],
    $('branch-filter').value,
    T.allBranches
  );
}

function clearRustDiscovery(message = '') {
  rustDiscoveryGeneration++;
  rustDiscoveryScope = null;
  rustDiscoveryBusy = false;
  rustDiscoveryCursor = null;
  rustDiscoverySeen = new Set();
  rustDiscoveryCursors = new Set();
  $('rust-discovery-results').replaceChildren();
  $('rust-discovery-more').hidden = true;
  $('rust-discovery-status').textContent = message;
  updateRustDiscoveryControls();
}

function rustDiscoveryTarget() {
  const active = S.active;
  if (
    !online ||
    !S.connected ||
    !active ||
    previewSession ||
    pending ||
    floating !== 'history' ||
    !$('rust-discovery').open
  )
    return null;
  const workspace = rustWorkspaces.find((row) => row.path === active.cwd);
  const row = S.sessions.find(
    (item) =>
      item.rowId === active.rowId &&
      item.agentProfileId === active.agentProfileId &&
      item.sessionId === active.sessionId &&
      item.cwd === active.cwd
  );
  if (!workspace || !row) return null;
  const target = rustActiveTarget(active),
    generation = rustActiveGeneration;
  return {
    target,
    workspaceId: workspace.id,
    cwd: active.cwd,
    rowId: active.rowId,
    profile: active.agentProfileId,
    generation
  };
}

function rustDiscoveryCurrent(scope) {
  const active = S.active;
  return (
    online &&
    S.connected &&
    !previewSession &&
    !pending &&
    floating === 'history' &&
    $('rust-discovery').open &&
    rustActiveGeneration === scope.generation &&
    active?.rowId === scope.rowId &&
    active.agentProfileId === scope.profile &&
    active.cwd === scope.cwd &&
    active.sessionId === scope.target.sessionId &&
    active.epoch === scope.target.epoch &&
    rustWorkspaces.some((row) => row.id === scope.workspaceId && row.path === scope.cwd) &&
    (!S.sessions.length ||
      S.sessions.some(
        (row) =>
          row.rowId === scope.rowId &&
          row.agentProfileId === scope.profile &&
          row.sessionId === scope.target.sessionId &&
          row.cwd === scope.cwd
      ))
  );
}

function updateRustDiscoveryControls() {
  const ready = !!rustDiscoveryTarget() && S.phase === 'idle' && !rustDiscoveryBusy;
  $('rust-discovery-search').disabled = !ready;
  $('rust-discovery-more').disabled = !ready;
  for (const button of $('rust-discovery-results').querySelectorAll('button')) button.disabled = !ready;
}

function validateRustDiscoveryPage(page, scope) {
  const optional = (value, limit) =>
    value === null || (typeof value === 'string' && value.length <= limit && !value.includes('\0'));
  if (
    !page ||
    !Array.isArray(page.sessions) ||
    page.sessions.length > 100 ||
    typeof page.canLoad !== 'boolean' ||
    typeof page.incomplete !== 'boolean' ||
    !(
      page.nextCursor === null ||
      (typeof page.nextCursor === 'string' &&
        page.nextCursor.length > 0 &&
        page.nextCursor.length <= 2048 &&
        !page.nextCursor.includes('\0'))
    ) ||
    (page.nextCursor !== null && rustDiscoveryCursors.has(page.nextCursor))
  )
    throw new Error('会話候補の一覧を確認できません。');
  const ids = new Set(rustDiscoverySeen);
  for (const item of page.sessions) {
    if (
      !item ||
      typeof item.sessionId !== 'string' ||
      !item.sessionId ||
      item.sessionId.length > 512 ||
      /[\x00-\x1f\x7f]/.test(item.sessionId) ||
      ids.has(item.sessionId) ||
      item.cwd !== scope.cwd ||
      !optional(item.title, 4096) ||
      !optional(item.updatedAt, 128) ||
      typeof item.imported !== 'boolean' ||
      typeof item.deletedLocally !== 'boolean' ||
      (item.imported && item.deletedLocally) ||
      (item.token !== null &&
        (typeof item.token !== 'string' ||
          !/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(item.token))) ||
      (item.token !== null) !== (page.canLoad && !item.imported && !item.deletedLocally)
    ) {
      throw new Error('会話候補の識別情報を確認できません。');
    }
    ids.add(item.sessionId);
  }
  if (ids.size > 256) throw new Error('会話候補が多すぎます。候補を更新してください。');
  return ids;
}

async function discoverRustSessions(more) {
  if (rustDiscoveryBusy || S.phase !== 'idle') return;
  const scope = rustDiscoveryTarget();
  if (!scope) throw new Error('接続中の会話と作業場所を確認してください。');
  if (more && (!rustDiscoveryCursor || !rustDiscoveryScope || !rustDiscoveryCurrent(rustDiscoveryScope))) return;
  if (!more) clearRustDiscovery();
  const generation = rustDiscoveryGeneration,
    cursor = more ? rustDiscoveryCursor : null;
  rustDiscoveryScope = scope;
  rustDiscoveryBusy = true;
  updateRustDiscoveryControls();
  $('rust-discovery-status').textContent = 'エージェントの会話を確認中…';
  try {
    const page = await api('/api/agent/sessions/list', {
      target: scope.target,
      workspaceId: scope.workspaceId,
      cursor
    });
    if (generation !== rustDiscoveryGeneration || !rustDiscoveryCurrent(scope)) return;
    const ids = validateRustDiscoveryPage(page, scope);
    rustDiscoverySeen = ids;
    if (page.nextCursor !== null) rustDiscoveryCursors.add(page.nextCursor);
    rustDiscoveryCursor = page.nextCursor;
    for (const item of page.sessions) {
      const card = el('div', 'rust-discovery-card');
      const title = el('strong', '', item.title || item.sessionId);
      title.title = item.sessionId;
      card.append(title, el('p', 'muted', `${item.cwd}${item.updatedAt ? ` / ${item.updatedAt}` : ''}`));
      if (item.imported) card.append(el('p', 'muted', '登録済み'));
      else if (item.deletedLocally) card.append(el('p', 'muted', 'このアプリから削除済み'));
      else if (!page.canLoad) card.append(el('p', 'muted', 'このエージェントは再開に対応していません'));
      else {
        const add = el('button', 'small-button', 'アプリに登録');
        add.type = 'button';
        add.addEventListener(
          'click',
          guard(() => importRustDiscovery(scope, generation, item, add))
        );
        card.append(add);
      }
      $('rust-discovery-results').append(card);
    }
    $('rust-discovery-more').hidden = page.nextCursor === null;
    $('rust-discovery-status').textContent =
      `${ids.size} 件を表示。${page.incomplete ? '作業場所または形式を確認できない候補は除外されました。' : ''}${page.canLoad ? '' : '再開機能は通知されていません。'}`;
  } catch (error) {
    if (generation !== rustDiscoveryGeneration || !rustDiscoveryCurrent(scope)) return;
    clearRustDiscovery('候補を取得できません。対応状況と接続を確認し、更新してください。');
    throw error;
  } finally {
    if (generation === rustDiscoveryGeneration) {
      rustDiscoveryBusy = false;
      updateRustDiscoveryControls();
    }
  }
}

async function importRustDiscovery(scope, generation, item, button) {
  if (
    rustDiscoveryBusy ||
    S.phase !== 'idle' ||
    generation !== rustDiscoveryGeneration ||
    !rustDiscoveryTarget() ||
    !rustDiscoveryCurrent(scope)
  )
    return;
  if (
    !confirm(
      `会話: ${item.title || item.sessionId}\n会話 ID: ${item.sessionId}\n作業場所: ${item.cwd}\n\nこのアプリに登録します。登録だけでは会話を再開しません。`
    )
  )
    return;
  if (
    generation !== rustDiscoveryGeneration ||
    !rustDiscoveryTarget() ||
    !rustDiscoveryCurrent(scope) ||
    S.phase !== 'idle'
  )
    return;
  rustDiscoveryBusy = true;
  updateRustDiscoveryControls();
  let confirmed = false;
  try {
    const result = savedSessionToUi(
      await api('/api/agent/sessions/import', {
        target: scope.target,
        workspaceId: scope.workspaceId,
        token: item.token
      })
    );
    if (
      !result ||
      result.agentProfileId !== scope.profile ||
      result.sessionId !== item.sessionId ||
      result.cwd !== scope.cwd
    ) {
      throw new Error('登録結果の対象を確認できません。');
    }
    confirmed = true;
    if (generation !== rustDiscoveryGeneration || !rustDiscoveryCurrent(scope)) return;
    button.replaceWith(el('p', 'muted', '登録済み'));
    await refreshRustManageLists();
  } catch (error) {
    if (generation !== rustDiscoveryGeneration || !rustDiscoveryCurrent(scope)) return;
    clearRustDiscovery(
      confirmed
        ? '登録されましたが、履歴一覧の更新を確認できません。'
        : '登録結果は不明です。自動再試行せず、候補を更新して確認してください。'
    );
    throw error;
  } finally {
    if (generation === rustDiscoveryGeneration) {
      rustDiscoveryBusy = false;
      updateRustDiscoveryControls();
    }
  }
}

async function renderHistory(generation) {
  const q = $('search').value;
  const params = new URLSearchParams({
    q,
    cwd: $('path-filter').value,
    branch: $('branch-filter').value,
    body: $('search-body').checked ? '1' : '0',
    archived: $('show-archived').checked ? '1' : '0'
  });
  let result;
  try {
    result = await searchRustHistory(q, params, generation);
  } catch (error) {
    if (generation !== searchGeneration) return;
    throw error;
  }
  if (generation !== searchGeneration) return;
  const container = $('history');
  const focused = container.contains(document.activeElement)
    ? document.activeElement.closest('.session-entry')?.querySelector('.session-row')?.dataset.sessionKey
    : null;
  const focusedAction = focused ? document.activeElement.dataset.sessionAction : null;
  const focusedGroup = document.activeElement?.matches('.history-group > summary')
    ? document.activeElement.parentElement.dataset.path
    : null;
  const scrollTop = container.scrollTop;
  const expanded = new Map([...container.querySelectorAll('details')].map((n) => [n.dataset.path, n.open]));
  container.replaceChildren();
  const rows = result.sessions.filter((row) => {
    const status = sessionStatus(row, S);
    return (
      historyStatus === 'all' || (historyStatus === 'attention' ? needsAttention(status) : status === historyStatus)
    );
  });
  $('session-count').textContent = String(rows.length);
  $('search-note').hidden = !result.partial;
  $('search-note').textContent = '検索の制限や読み取れない記録により、一部の結果が含まれない場合があります。';
  const groups = new Map();
  for (const row of rows) {
    const directory = row.cwd ?? T.unknown;
    if (!groups.has(directory)) groups.set(directory, new Map());
    const branch = row.branch || T.noBranch;
    const branches = groups.get(directory);
    if (!branches.has(branch)) branches.set(branch, []);
    branches.get(branch).push(row);
  }
  for (const [directory, branches] of groups) {
    const group = el('details', 'history-group');
    group.dataset.path = directory;
    group.open = expanded.get(directory) ?? true;
    const summary = el('summary');
    summary.append(el('span', 'repo-name', shortPath(directory)), el('span', 'repo-path', directory));
    summary.title = directory;
    group.append(summary);
    for (const [branch, rows] of branches) {
      const branchHead = el('div', 'branch-heading');
      branchHead.append(icon('branch'), el('span', '', branch));
      group.append(branchHead);
      for (const row of rows) {
        const wrapper = el('div', 'session-entry');
        const identity = sessionIdentity(row);
        const button = el(
          'button',
          `session-row${sessionIdentity(viewed()) === identity ? ' active' : ''}${sessionIdentity(S.active) === identity && S.phase === 'running' ? ' executing' : ''}`
        );
        button.dataset.sessionKey = identity;
        button.title = `${row.cwd}\n${(row.branches ?? [row.branch]).join(', ')}\n${row.sessionId}`;
        button.setAttribute('aria-current', sessionIdentity(viewed()) === identity ? 'true' : 'false');
        button.append(
          el('span', 'session-name', row.alias || row.title || row.sessionId),
          el('span', 'session-date', date(row.updatedAt))
        );
        const status = sessionStatus(row, S);
        const badge = el('span', 'session-status');
        badge.append(icon(statusIcon(status)), el('span', '', statusText(status)));
        button.append(badge);
        if (row.snippet && q.trim()) button.append(el('span', 'snippet', row.snippet));
        button.disabled = !online;
        button.addEventListener(
          'click',
          guard(() => (pending || !['idle', 'offline'].includes(S.phase) ? previewHistory(row) : resumeSession(row)))
        );
        // History management stays available via native context-menu gesture / Shift+F10.
        button.addEventListener(
          'contextmenu',
          guard((event) => {
            event.preventDefault();
            openManage(row);
          })
        );
        button.addEventListener(
          'keydown',
          guard((event) => {
            if (event.key === 'ContextMenu' || (event.shiftKey && event.key === 'F10')) {
              event.preventDefault();
              openManage(row);
            }
          })
        );
        wrapper.append(button);
        const history = el('button', 'subtle rust-preview-history', '履歴');
        history.type = 'button';
        history.dataset.sessionAction = 'history';
        history.setAttribute('aria-label', `${row.alias || row.title || row.sessionId} の保存履歴を閲覧`);
        history.title = '会話を再開せずに保存履歴を閲覧';
        history.disabled = !online || identity === sessionIdentity(S.active);
        history.addEventListener(
          'click',
          guard(() => previewHistory(row))
        );
        const manage = el('button', 'icon session-manage-trigger', '⋯');
        manage.title = '会話を管理';
        manage.type = 'button';
        manage.dataset.sessionAction = 'manage';
        manage.setAttribute('aria-label', `${row.alias || row.title || row.sessionId} の管理`);
        manage.disabled = !online;
        manage.addEventListener(
          'click',
          guard(() => openManage(row))
        );
        wrapper.append(history, manage);
        group.append(wrapper);
      }
    }
    container.append(group);
  }
  if (!groups.size) container.append(el('p', 'history-empty', T.noHistory));
  container.scrollTop = scrollTop;
  if (focused || focusedGroup) {
    const target = focused
      ? [...container.querySelectorAll('.session-row')]
          .find((node) => node.dataset.sessionKey === focused)
          ?.parentElement.querySelector(focusedAction ? `[data-session-action="${focusedAction}"]` : '.session-row')
      : [...container.querySelectorAll('.history-group')]
          .find((node) => node.dataset.path === focusedGroup)
          ?.querySelector('summary');
    (target ?? $('search')).focus({ preventScroll: true });
  }
}

async function searchRustHistory(query, params, generation) {
  const sessions = S.sessions;
  const matchesFilters = (row) =>
    !row.deleted &&
    (params.get('archived') === '1' || !row.archived) &&
    (!params.get('cwd') || row.cwd === params.get('cwd')) &&
    (!params.get('branch') || row.branch === params.get('branch') || row.branches?.includes(params.get('branch')));
  if (!query.trim()) return { sessions: sessions.filter(matchesFilters), partial: false };
  const controller = new AbortController();
  rustSearchController = controller;
  const found = [];
  let before = null,
    partial = false;
  try {
    for (let pageCount = 0; pageCount < 10; pageCount++) {
      const response = await api(
        '/api/history/search',
        {
          query,
          includeBody: params.get('body') === '1',
          includeArchived: params.get('archived') === '1',
          before,
          limit: 50
        },
        { signal: controller.signal }
      );
      if (generation !== searchGeneration || sessions !== S.sessions) return { sessions: [], partial: false };
      const page = historySearchPageToUi(response, before);
      partial ||= page.partial || page.truncatedSession;
      for (const hit of page.sessions) {
        const row = findSessionForReference(sessions, hit.row);
        if (!row || sessionIdentity(row) !== sessionIdentity(hit.row)) {
          partial = true;
          continue;
        }
        if (matchesFilters(row)) found.push({ ...row, snippet: hit.snippet });
      }
      before = page.nextBefore;
      if (before === null) break;
    }
    return { sessions: found, partial: partial || before !== null };
  } finally {
    if (rustSearchController === controller) rustSearchController = null;
  }
}

function scheduleHistory() {
  const generation = ++searchGeneration;
  clearTimeout(searchTimer);
  rustSearchController?.abort();
  rustSearchController = null;
  searchTimer = setTimeout(() => {
    renderHistory(generation).catch(showError);
  }, 170);
}

function renderHeader() {
  const row = viewed();
  if (rustReplayWarning) {
    rustReplayViewer.refresh();
    rustReplayLibrary.refresh();
    rustReplayWarning.hidden = !!previewSession || !S.active?.agentReplayNotMerged;
    rustReplayButton.disabled = !online || rustReplayWarning.hidden;
    rustReplayStore.disabled = !online || rustReplayWarning.hidden || rustReplayStoreBusy;
    rustReplayView.disabled = !online || rustReplayWarning.hidden;
    rustReplayCompare.disabled = !online || rustReplayWarning.hidden || rustReplayCompareBusy;
    rustReplayRecover.disabled = !online || rustReplayWarning.hidden || rustReplayRecoverBusy || S.phase !== 'idle';
  }
  const workspacePath = row?.cwd ?? S.workspaces[0];
  $('workspace-name').textContent = workspaceCaption(workspacePath);
  $('workspace-name').title = workspacePath ?? '';
  const savedHeading = row ? findSessionForReference(S.sessions, row) : null;
  const heading = savedHeading && !savedHeading.deleted && savedHeading.cwd === row.cwd ? savedHeading : row;
  $('session-title').textContent = heading ? heading.alias || heading.title || T.newChat : 'チャット';
  $('current-branch').textContent = row?.git?.branch ?? row?.branch ?? '';
  $('current-branch').title = '会話の実行ブランチ';
  $('connection-dot').classList.toggle('online', online && S.connected);
  $('connection-text').textContent =
    S.connected && online ? `ACP / ${S.agent?.version ?? 'connected'}` : 'ACP / offline';
  $('connect').title = S.active ? T.reconnect : T.connect;
  $('connect').setAttribute('aria-label', $('connect').title);
  $('diff-toggle').classList.toggle('is-active', inspector === 'diff');
  const active = S.active,
    requested = active?.yoloRequested;
  const unknown = active && typeof requested !== 'boolean';
  $('yolo-badge').hidden = !active || requested === false;
  $('yolo-badge').textContent = unknown ? '許可状態不明' : 'YOLO要求';
  $('yolo-badge').title = unknown ? 'CLI の全許可要求を確認できません。' : 'CLI 全許可要求';
  $('connect').hidden = S.connected && S.phase !== 'offline';
  $('welcome').hidden = !!viewed();
  renderLiveStatus();
}

const markdown = createMarkdown({
  el,
  copyButton: (text) => {
    const button = iconControl(el('button', 'copy-button'), 'copy', T.copy);
    button.addEventListener(
      'click',
      guard(() => copy(text))
    );
    return button;
  }
});
const messageContent = createMessageContent({
  document,
  context: () => {
    const active = viewed(),
      identity = sessionIdentity(active),
      request = viewRequest,
      credential = token;
    const stream = rustActiveStream;
    return {
      active,
      credential,
      valid: () =>
        online &&
        !!credential &&
        !!active &&
        !!stream &&
        token === credential &&
        stream === rustActiveStream &&
        request === viewRequest &&
        sessionIdentity(viewed()) === identity
    };
  }
});

function makeMessage(item) {
  const kind = timelineKind(item.kind);
  const article = el('article', `message ${kind}`);
  article.dataset.id = item.id;
  article._timelineKind = kind;
  const button = iconControl(el('button', 'copy-button'), 'copy', T.copy);
  button.addEventListener(
    'click',
    guard(() => {
      const current = viewed()?.items.find((i) => i.id === item.id);
      return copy(current ? itemText(current) : '');
    })
  );
  if (['tool', 'thought', 'plan'].includes(kind)) {
    const details = el('details', 'step');
    details.open = kind === 'plan';
    const summary = el('summary');
    summary.append(el('span', 'step-label'), el('span', 'step-status'), button);
    button.addEventListener('click', (event) => event.preventDefault());
    details.append(summary, el('div', 'step-body'));
    article.append(details);
  } else if (kind === 'notice') {
    article.append(el('div', 'notice'), button);
    const raw = el('button', 'subtle raw-history-export', 'この記録を元のまま保存');
    raw.type = 'button';
    article._rawExport = raw;
    raw.addEventListener(
      'click',
      guard(() => saveRawHistoryRecord(article, item.id))
    );
    article.append(raw);
  } else {
    const head = el('header', 'message-head');
    const avatar = el('span', 'avatar');
    avatar.append(icon(item.kind === 'user' ? 'terminal' : 'sparkles'));
    head.append(
      avatar,
      el('span', 'message-author', T[item.kind] ?? item.kind),
      el('time', 'message-time', date(item.at, true)),
      button
    );
    article.append(head, el('div', 'message-body'));
  }
  return article;
}

function updateMessage(node, item) {
  const kind = timelineKind(item.kind);
  const text = kind === item.kind ? itemText(item) : '表示できない履歴があります。';
  if (node._rawExport) {
    node._rawExport.hidden = !item.rawRecordCursor;
    node._rawExport.disabled = !online || !!node._rawExportBusy;
  }
  if (
    node._content === text &&
    node._images === item.images &&
    node._blocks === item.blocks &&
    node._closed === item.closed
  )
    return;
  node._content = text;
  node._images = item.images;
  node._blocks = item.blocks;
  node._closed = item.closed;
  if (kind === 'user') {
    const body = node.querySelector('.message-body');
    body.replaceChildren(document.createTextNode(item.text ?? ''));
    const references = fileReferenceLabels(item.references);
    if (references.length) {
      const section = el('div', 'message-references');
      section.append(el('p', '', 'ファイル参照（リンク先の取得は未確認）'));
      for (const reference of references) section.append(el('p', 'message-reference', reference));
      body.append(section);
    }
    for (const image of item.images ?? []) {
      const preview = el('img', 'message-image');
      preview.alt = '添付画像';
      body.append(preview);
      void displayImage(preview, image);
    }
  } else if (kind === 'assistant') {
    const body = node.querySelector('.message-body');
    const appendContent = messageContent.beforeRender(body);
    body.replaceChildren();
    if (Array.isArray(item.blocks)) appendContent(body, item.id, item.blocks, markdown);
    else body.append(markdown(text));
  } else if (kind === 'notice') node.querySelector('.notice').textContent = text;
  else {
    const body = node.querySelector('.step-body');
    const appendContent = messageContent.beforeRender(body);
    node.querySelector('.step-label').textContent =
      item.kind === 'tool' ? (item.title ?? item.toolCallId) : T[item.kind];
    const status = node.querySelector('.step-status');
    status.textContent = toolStatusLabel(item);
    status.className = `step-status ${toolStatusClass(item.status)}`;
    body.replaceChildren();
    if (item.kind === 'thought') body.append(el('pre', '', item.text));
    else if (item.kind === 'plan') {
      const list = el('ol', 'plan-list');
      for (const entry of Array.isArray(item.entries) ? item.entries : []) {
        const value = planEntryPresentation(entry),
          li = el('li');
        const marker = el('span', '', value.marker);
        marker.setAttribute('aria-hidden', 'true');
        li.append(
          marker,
          el('span', '', value.content),
          el('span', 'acp-plan-meta', `${value.status}・優先度 ${value.priority}`)
        );
        list.append(li);
      }
      if (!Array.isArray(item.entries)) list.append(el('li', 'muted', 'プランを読み取れませんでした。'));
      body.append(list);
    } else {
      if (item.rawInput !== undefined)
        body.append(el('h4', '', 'INPUT'), el('pre', '', JSON.stringify(item.rawInput, null, 2)));
      if (item.rawOutput !== undefined)
        body.append(
          el('h4', '', 'OUTPUT'),
          el('pre', '', typeof item.rawOutput === 'string' ? item.rawOutput : JSON.stringify(item.rawOutput, null, 2))
        );
      for (const location of Array.isArray(item.locations) ? item.locations : []) {
        if (typeof location?.path !== 'string') continue;
        const line = Number.isSafeInteger(location.line) ? `:${location.line}` : '';
        body.append(el('p', '', visiblePermissionText(location.path) + line));
      }
      for (const [index, content] of (Array.isArray(item.content) ? item.content : []).entries()) {
        if (content?.type === 'content')
          appendContent(body, [item.id, index], [content.content], (text) => el('pre', '', text));
        else if (content?.type === 'diff')
          body.append(
            el('h4', '', visiblePermissionText(content.path ?? 'diff')),
            el('pre', '', `--- before\n${content.oldText ?? ''}\n+++ after\n${content.newText ?? ''}`)
          );
        else body.append(el('pre', '', JSON.stringify(content, null, 2)));
      }
      if (!body.childNodes.length) body.append(el('pre', '', toolStatusLabel(item) || 'pending'));
    }
  }
}

async function saveRawHistoryRecord(article, id) {
  if (article._rawExportBusy || !online) return;
  const row = viewed(),
    item = row?.items?.find((entry) => entry.id === id);
  if (!row || !item?.rawRecordCursor || !rustSavedHistoryCurrent(row)) return;
  const credential = token,
    request = viewRequest,
    identity = sessionIdentity(row);
  const cursor = { ...item.rawRecordCursor };
  const current = () => {
    const now = viewed(),
      record = now?.items?.find((entry) => entry.id === id);
    return (
      article.isConnected &&
      online &&
      token === credential &&
      request === viewRequest &&
      sessionIdentity(now) === identity &&
      !!now &&
      rustSavedHistoryCurrent(now) &&
      record?.rawRecordCursor?.source === cursor.source &&
      record?.rawRecordCursor?.position === cursor.position
    );
  };
  article._rawExportBusy = true;
  article._rawExport.disabled = true;
  try {
    if (
      !(await rustReplayConfirmation.ask(
        'この記録 1 件の保存されたバイトをそのまま保存します。会話やコードなどの機密情報を含む場合があります。画像などの参照先や他の履歴は含みません。1 件 64 MiB までです。続けますか？'
      )) ||
      !current()
    )
      return;
    const blob = await fetchRawHistoryRecord({ credential, active: row, cursor, current });
    if (!current()) return;
    downloadRawHistoryRecord(document, blob);
    toast('記録を書き出しました。');
  } finally {
    article._rawExportBusy = false;
    article._rawExport.disabled = !online;
  }
}

function showSessionLoading(message = T.loading) {
  const generation = ++sessionLoadingGeneration;
  $('session-loading-label').textContent = message;
  $('session-loading').hidden = false;
  $('chat-scroll').setAttribute('aria-busy', 'true');
  return generation;
}
function hideSessionLoading(generation) {
  if (generation !== sessionLoadingGeneration) return;
  $('session-loading').hidden = true;
  $('chat-scroll').removeAttribute('aria-busy');
}
function cancelSessionLoading() {
  hideSessionLoading(sessionLoadingGeneration);
  sessionLoadingGeneration++;
}

function renderMessages() {
  const selection = window.getSelection();
  if (selection && !selection.isCollapsed && $('messages').contains(selection.anchorNode)) return;
  const scroll = $('chat-scroll');
  const follow = scroll.scrollHeight - scroll.scrollTop - scroll.clientHeight < 100;
  const history = viewed()?.items ?? [];
  const pinnedPlan =
    !previewSession && (S.active?.plan?.length || S.active?.planInvalid)
      ? history.findLast((item) => item.kind === 'plan')
      : null;
  const items = history.filter((item) => item !== pinnedPlan);
  const ids = new Set(items.map((i) => i.id));
  for (const [id, node] of messageNodes)
    if (!ids.has(id)) {
      node.remove();
      messageNodes.delete(id);
    }
  let position = $('messages').firstChild;
  for (const item of items) {
    let node = messageNodes.get(item.id);
    if (node && node._timelineKind !== timelineKind(item.kind)) {
      if (position === node) position = node.nextSibling;
      node.remove();
      messageNodes.delete(item.id);
      node = null;
    }
    if (!node) {
      node = makeMessage(item);
      messageNodes.set(item.id, node);
    }
    if (node !== position) $('messages').insertBefore(node, position);
    position = node.nextSibling;
    updateMessage(node, item);
  }
  pruneImages();
  messageContent.prune();
  $('load-older').hidden = !viewed()?.before;
  if (follow) scroll.scrollTop = scroll.scrollHeight;
  $('jump-bottom').hidden = follow || !items.length;
}

function scheduleMessages() {
  if (renderTimer) return;
  renderTimer = setTimeout(() => {
    renderTimer = null;
    renderMessages();
  }, 50);
}

function renderPermissions() {
  try {
    setupElicitationManager.update({
      requests: S.setupElicitations ?? [],
      online: online && ['loading', 'listing'].includes(S.phase),
      bootId: S.bootId,
      phase: S.phase,
      active: S.active
    });
    elicitationManager.update({
      requests: S.elicitations ?? [],
      active: S.active,
      agent: S.agent,
      online: online && !previewSession && ['running', 'idle'].includes(S.phase)
    });
  } catch (error) {
    showError(error);
  }
  if (previewSession) $('elicitation-tray').hidden = true;
  let eligible;
  try {
    const permissions = validatePermissions(S.permissions, S.active);
    if (permissions.length) {
      rustActiveTarget(S.active);
    }
    eligible = new Map(
      permissions.map(({ permission: p, target }) => [
        p.id,
        { p, target, signature: JSON.stringify([p, target, S.active.cwd]) }
      ])
    );
  } catch (error) {
    for (const entry of permissionNodes.values()) entry.node.remove();
    permissionNodes.clear();
    $('permission-tray').hidden = true;
    showError(error);
    return;
  }
  const permissionKey = (p, target) =>
    JSON.stringify([target.rowId, target.agentProfileId, target.sessionId, target.epoch, p.id]);
  const pending = new Set([...eligible.values()].map(({ p, target }) => permissionKey(p, target)));
  for (const key of rustPermissionAnswers.keys()) if (!pending.has(key)) rustPermissionAnswers.delete(key);
  for (const [id, entry] of permissionNodes) {
    if (eligible.get(id)?.signature !== entry.signature) {
      entry.node.remove();
      permissionNodes.delete(id);
    }
  }
  for (const { p, target: permissionTarget, signature } of eligible.values()) {
    if (permissionNodes.has(p.id)) continue;
    const card = el('section', 'permission');
    const title =
      typeof p.toolCall?.title === 'string'
        ? p.toolCall.title
        : typeof p.toolCall?.toolCallId === 'string'
          ? p.toolCall.toolCallId
          : '';
    const workspace = visiblePermissionText(workspaceCaption(S.active.cwd));
    card.append(el('h3', '', `${T.permissionTitle}: ${visiblePermissionText(title)}`));
    card.append(el('p', 'permission-workspace', workspace));
    for (const row of permissionSummary(p.toolCall)) {
      if (row.label === '提示されたパス' && row.value === visiblePermissionText(S.active.cwd)) continue;
      const item = el('div', 'permission-summary');
      item.append(el('strong', '', row.label), el('pre', '', row.value));
      card.append(item);
    }
    const details = el('details');
    details.append(
      el('summary', '', 'エージェントが提示した全詳細'),
      el(
        'p',
        'muted',
        `対象会話: ${visiblePermissionText(S.active.sessionId)} / 作業場所: ${visiblePermissionText(S.active.cwd)}`
      ),
      el('pre', '', permissionDetailsJson(p.toolCall)),
      el('strong', '', '選択肢の詳細'),
      el('pre', '', permissionDetailsJson(p.choices))
    );
    card.append(details);
    const actions = el('div', 'permission-actions');
    const key = permissionKey(p, permissionTarget);
    const answer = async (optionId, button) => {
      if (
        previewSession ||
        !online ||
        permissionNodes.get(p.id)?.signature !== signature ||
        rustPermissionAnswers.has(key)
      )
        return;
      const restoreFocus = document.activeElement === button;
      const attempt = { status: '承認の回答を送信中です。' };
      rustPermissionAnswers.set(key, attempt);
      renderPermissions();
      // The pending answer disables the focused button before the server replies.
      if (restoreFocus && button.disabled) restoreActionFocus(button);
      try {
        await api('/api/permission', { target: permissionTarget, id: p.id, optionId });
        if (rustPermissionAnswers.get(key) === attempt) {
          attempt.status = '回答を送信しました。状態の更新を待っています。';
          renderPermissions();
        }
      } catch {
        if (rustPermissionAnswers.get(key) === attempt) {
          attempt.status = '回答結果を確認できません。自動再送せず、会話の状態を確認してください。';
          renderPermissions();
          throw new Error(attempt.status);
        }
      }
    };
    for (const choice of permissionActions(p.choices)) {
      const button = el('button', choice.kind === 'allow_once' ? 'primary permission-allow' : 'subtle', choice.label);
      button.addEventListener(
        'click',
        guard(() => answer(choice.optionId, button))
      );
      actions.append(button);
    }
    card.append(actions);
    const status = el('p', 'muted');
    status.setAttribute('role', 'status');
    card.append(status);
    $('permission-tray').append(card);
    permissionNodes.set(p.id, { node: card, signature, key, status });
  }
  $('permission-tray').hidden = !!previewSession || !eligible.size;
  for (const entry of permissionNodes.values()) {
    const answer = rustPermissionAnswers.get(entry.key);
    entry.status.textContent = answer?.status ?? '';
    for (const button of entry.node.querySelectorAll('button'))
      button.disabled = !!previewSession || !online || !!answer;
  }
}

function renderUsage() {
  const usage = viewed()?.usage ?? {};
  const cost =
    typeof usage.cost?.amount === 'number' &&
    Number.isFinite(usage.cost.amount) &&
    usage.cost.amount >= 0 &&
    typeof usage.cost.currency === 'string' &&
    usage.cost.currency
      ? usage.cost
      : null;
  const aic = cost?.currency === 'AIC' ? cost.amount : undefined;
  $('aic-value').textContent = aic === undefined ? '--' : `${number(aic)} AIC`;
  const miniAic = $('usage-aic-mini');
  miniAic.parentElement.hidden = aic === undefined;
  miniAic.textContent = aic === undefined ? '' : number(aic);
  $('aic-source').textContent = cost
    ? `ACP usage_update: ${number(cost.amount)} ${cost.currency} / 手動取得は未対応`
    : '未取得 / ACP 通知を待機、手動取得は未対応';
  const pct =
    typeof usage.used === 'number' &&
    Number.isFinite(usage.used) &&
    usage.used >= 0 &&
    typeof usage.size === 'number' &&
    Number.isFinite(usage.size) &&
    usage.size > 0
      ? (usage.used / usage.size) * 100
      : null;
  $('context-value').textContent = pct === null ? '--' : `${number(pct)}%`;
  const miniContext = $('usage-context-mini');
  miniContext.parentElement.hidden = pct === null;
  miniContext.textContent = pct === null ? '' : `${number(pct)}%`;
  $('context-progress').value = Math.max(0, Math.min(100, pct ?? 0));
  $('context-progress').hidden = pct === null;
  $('context-detail').textContent =
    `${compact(usage.used)} / ${compact(usage.size)} tokens / ACP usage_update（未通知の場合は未取得）`;
  $('metrics-raw').textContent = JSON.stringify({ usage }, null, 2);
}

function applyState(next, snapshot = false) {
  const previous = S;
  if (previous.bootId && next.bootId !== previous.bootId) {
    next = { ...next, sessions: next.sessions.map((row) => ({ ...row, persistedOutcome: 'unknown' })) };
  } else if (
    previous.active?.epoch !== next.active?.epoch ||
    sessionIdentity(previous.active) !== sessionIdentity(next.active)
  ) {
    next = { ...next, sessions: forgetSavedOutcome(next.sessions, previous.active) };
  }
  if (next.bootId !== S.bootId) {
    seenSeq = 0;
    messageNodes.clear();
    $('messages').replaceChildren();
  }
  if (
    !snapshot &&
    next.active &&
    sessionIdentity(previous.active) === sessionIdentity(next.active) &&
    previous.active?.epoch === next.active.epoch
  ) {
    next.active.items = previous.active.items;
    next.active.before = previous.active.before;
  }
  if (next.active && !next.active.items) next.active.items = [];
  if (snapshot) seenSeq = next.seq;
  S = next;
  if (
    (pendingPreviewTarget && !rustSavedHistoryCurrent(pendingPreviewTarget)) ||
    (previewSession && !rustSavedHistoryCurrent(previewSession))
  ) {
    viewRequest++;
    pendingPreviewTarget = null;
    previewSession = null;
    cancelSessionLoading();
    showError(new Error('会話の一覧が変わったため、保存履歴を閉じました。'));
  }
  const incarnationChanged =
    previous.active?.epoch !== S.active?.epoch || sessionIdentity(previous.active) !== sessionIdentity(S.active);
  if (incarnationChanged) rustActiveGeneration++;
  if (incarnationChanged) rustReplayCompareStatus.textContent = '';
  if (
    rustConfigBarrier &&
    (incarnationChanged ||
      (S.phase === 'idle' &&
        Number.isSafeInteger(S.active?.configRevision) &&
        S.active.configRevision > rustConfigBarrier.revision))
  )
    rustConfigBarrier = null;
  if (previewSession && sessionIdentity(previewSession) === sessionIdentity(S.active)) previewSession = null;
  if (incarnationChanged) {
    viewRequest++;
    if (pendingPreviewTarget) {
      pendingPreviewTarget = null;
      cancelSessionLoading();
    }
  }
  syncDraft();
  if (incarnationChanged) {
    closeCommandMenu();
    $('commands').replaceChildren();
    invalidateDiff();
    rustFileDirectory = '';
    invalidateRustFiles();
  } else if (
    !$('commands').hidden &&
    JSON.stringify(previous.active?.commands ?? []) !== JSON.stringify(S.active?.commands ?? [])
  ) {
    commandMenu();
  }
  renderHeader();
  renderFilters();
  updateConfigControls();
  renderUsage();
  renderPermissions();
  renderNotifications();
  renderAcpPlan();
  if (floating === 'goals') renderGoals();
  scheduleMessages();
  scheduleHistory();
  if ($('manage-dialog').open) updateRustManageDelete();
  if (S.error && S.error !== previous.error) showError(new Error(S.error));
  if (
    inspector === 'diff' &&
    !previewSession &&
    (incarnationChanged || (previous.phase === 'running' && S.phase === 'idle'))
  )
    loadDiff().catch(showError);
  if (inspector === 'files' && incarnationChanged) loadRustFiles().catch(showError);
  if (!workspaceShown && S.active) {
    workspaceShown = true;
    let preferred = true;
    try {
      preferred = localStorage.getItem('copilot-local-diff-open') !== 'false';
    } catch {
      /* Origin storage is optional. */
    }
    if (preferred && matchMedia('(min-width: 1001px)').matches) showInspector('diff');
  }
  if (floating === 'palette') renderPalette();
  for (const waiter of [...rustStateWaiters]) waiter();
}

let rustHasConnected = false;
async function streamRust(credential, shouldActivate) {
  const controller = new AbortController(),
    currentStream = { controller };
  const timeout = setTimeout(() => controller.abort(), 10000);
  let ready = false,
    resolveReady,
    rejectReady;
  const initialized = new Promise((resolve, reject) => {
    resolveReady = resolve;
    rejectReady = reject;
  });
  try {
    const response = await requestApi('/api/events', {
      headers: { 'X-Copilot-Local-Token': credential },
      signal: controller.signal,
      cache: 'no-store'
    });
    if (!response.ok || !response.body)
      throw Object.assign(new Error(`Event stream: ${response.status}`), { status: response.status });
    void (async () => {
      const reader = response.body.getReader(),
        decoder = new TextDecoder(),
        frames = new EventFrames();
      const active = () => rustActiveStream === currentStream && !controller.signal.aborted;
      try {
        while (true) {
          const { value, done } = await reader.read();
          if (done) break;
          for (const block of frames.push(decoder.decode(value, { stream: true }))) {
            const event = /^event: ([^\r\n]+)\r?$/m.exec(block)?.[1];
            const data = /^data: ([^\r\n]*)\r?$/m.exec(block)?.[1];
            if (!data) continue;
            const payload = JSON.parse(data);
            if (!ready) {
              if (event !== 'snapshot') throw new Error('初期状態を取得できませんでした。');
              validateRustRuntime(payload);
              const valid = () => shouldActivate() && !controller.signal.aborted;
              const history = await prepareRustHistory(
                payload,
                (_rowId, through) =>
                  api(historyUrl(payload.active, null, through), undefined, {
                    headers: { 'X-Copilot-Local-Token': credential },
                    signal: controller.signal
                  }),
                valid
              );
              if (!history || !valid()) throw new DOMException('接続が置き換えられました。', 'AbortError');
              const previous = rustActiveStream;
              rustActiveStream = currentStream;
              rustNotificationPreferences = null;
              previous?.controller.abort();
              if (rustHasConnected) {
                rustMediaGeneration++;
                rustMediaPending = null;
                rustMediaBusy = false;
                rustMediaDeletions.clear();
                invalidateRustMediaAudit();
                invalidateRustStorage();
              }
              rustTimelineRows = history.records;
              rustHistoryThrough = history.through;
              const runtimeActive = payload.active && {
                ...payload.active,
                items: timelineFromRecords(history.records),
                before: history.before
              };
              applyAppearance(payload.appearance);
              applyState({ ...S, ...rustRuntimeFields(payload), active: runtimeActive }, true);
              if (rustHasConnected) {
                applyState({ ...S, sessions: [], workspaces: [] }, false);
              }
              void refreshRustLists(credential, active).catch((error) => {
                if (active()) showError(error);
              });
              rustHasConnected = true;
              online = true;
              updateConfigControls();
              renderHeader();
              renderPermissions();
              if (rustGoalScope) void refreshRustGoals().catch(showError);
              void refreshRustNotifications(credential, active).catch((error) => {
                if (active()) showError(error);
              });
              ready = true;
              resolveReady();
              continue;
            }
            if (!active()) continue;
            if (event === 'snapshot') throw new Error('初期状態が重複したため再同期します。');
            if (event === 'appearance') {
              applyAppearance(payload);
              continue;
            }
            if (event === 'state') {
              validateRustRuntime(payload);
              if (payload.bootId !== S.bootId || payload.seq < seenSeq)
                throw new Error('サーバーの状態が変わったため再同期します。');
              const oldActive = S.active,
                oldPhase = S.phase;
              const runtime = rustRuntimeFields(payload);
              if (rustStateNeedsHistory(S.active, payload.active, rustTimelineRows)) {
                const history = await prepareRustHistory(
                  payload,
                  (_rowId, through) =>
                    api(historyUrl(payload.active, null, through), undefined, {
                      headers: { 'X-Copilot-Local-Token': credential },
                      signal: controller.signal
                    }),
                  active
                );
                if (!history || !active()) return;
                rustTimelineRows = history.records;
                rustHistoryThrough = history.through;
                const runtimeActive = payload.active && {
                  ...payload.active,
                  items: timelineFromRecords(history.records),
                  before: history.before
                };
                applyState({ ...S, ...runtime, active: runtimeActive }, true);
              } else {
                applyState({ ...S, ...runtime }, false);
                seenSeq = payload.seq;
              }
              if (
                oldActive?.epoch !== payload.active?.epoch ||
                sessionIdentity(oldActive) !== sessionIdentity(payload.active) ||
                (oldPhase !== payload.phase && ['idle', 'offline'].includes(payload.phase)) ||
                oldActive?.lastOutcome !== payload.active?.lastOutcome
              ) {
                void refreshRustLists(credential, active).catch((error) => {
                  if (active()) showError(error);
                });
              }
            } else if (event === 'record' && payload.bootId === S.bootId) {
              if (!Number.isSafeInteger(payload.seq) || payload.seq <= 0)
                throw new Error('履歴通知の順序を確認できませんでした。');
              if (payload.seq <= seenSeq) continue;
              seenSeq = payload.seq;
              if (appendRustLiveRecord(rustTimelineRows, payload, S.active)) {
                observePromptQueueRecord(payload);
                S.active.items = timelineFromRecords(rustTimelineRows);
                if (
                  ['user', 'turn_end', 'turn_error'].includes(payload.type) ||
                  (payload.type === 'connection_closed' && typeof payload.turn === 'string')
                ) {
                  const activeRow = payload.type === 'user' ? { ...S.active, lastOutcome: 'unknown' } : S.active;
                  applyState({ ...S, active: activeRow, sessions: forgetSavedOutcome(S.sessions, S.active) }, false);
                }
                scheduleMessages();
              }
            } else if (event === 'auth_expiring') rustConnection.expiring(credential);
            else if (event === 'sessions_changed') {
              if (pendingPreviewTarget || previewSession) {
                viewRequest++;
                pendingPreviewTarget = null;
                previewSession = null;
                cancelSessionLoading();
                syncDraft();
                renderHeader();
                renderMessages();
                renderUsage();
                renderAcpPlan();
                updateConfigControls();
                showError(new Error('会話の一覧が変わったため、保存履歴を閉じました。'));
              }
              applyState({ ...S, sessions: [] }, false);
              void refreshRustLists(credential, active).catch((error) => {
                if (active()) showError(error);
              });
            } else if (
              event === 'goals_changed' &&
              rustGoalScope &&
              payload.sessionId === rustGoalScope.target.sessionId &&
              payload.epoch === rustGoalScope.target.epoch &&
              payload.workspaceId === rustGoalScope.workspaceId
            ) {
              void refreshRustGoals().catch(showError);
            } else if (event === 'notifications_changed') {
              void refreshRustNotifications(credential, active, false, true).catch((error) => {
                if (active()) showError(error);
              });
            } else if (event === 'resync') throw new Error('イベントの遅延を検出したため再同期します。');
          }
        }
        if (!ready) throw new Error('初期状態の取得前に接続が閉じられました。');
      } catch (error) {
        if (!ready) rejectReady(error);
        else if (active() && error.name !== 'AbortError') showError(error);
      } finally {
        controller.abort();
        if (rustActiveStream === currentStream) {
          rustActiveStream = null;
          online = false;
          updateConfigControls();
          renderHeader();
          renderPermissions();
          rustMediaGeneration++;
          rustMediaPending = null;
          rustMediaBusy = false;
          rustMediaDeletions.clear();
          invalidateRustMediaAudit();
          renderRustMediaCleanup();
          invalidateRustStorage();
          rustGoalGeneration++;
          rustGoalReady = false;
          renderGoals();
          rustNotificationGeneration++;
          rustNotificationView++;
          rustNotificationsReady = false;
          rustNotificationBusy = false;
          rustNotificationsInitialized = false;
          for (const timer of rustPendingNotifications.values()) clearTimeout(timer);
          rustPendingNotifications.clear();
          renderNotificationSettings();
          renderNotifications();
          rustConnection.disconnected(credential);
        }
      }
    })();
    await initialized;
  } catch (error) {
    controller.abort();
    if (error.name === 'AbortError' && shouldActivate()) throw new Error('イベント接続がタイムアウトしました。');
    throw error;
  } finally {
    clearTimeout(timeout);
  }
}

const rustConnection = createConnectionCoordinator({
  getToken: () => token,
  setToken: (value) => {
    if (token !== value) invalidateRustStorage();
    token = value;
    messageContent.prune();
  },
  connect: streamRust,
  rotate: async (credential) => {
    const controller = new AbortController(),
      timeout = setTimeout(() => controller.abort(), 10000);
    try {
      const result = await api(
        '/api/auth/renew',
        {},
        {
          headers: {
            'X-Copilot-Local-Token': credential,
            'Content-Type': 'application/json'
          },
          signal: controller.signal
        }
      );
      if (typeof result.token !== 'string' || !/^[a-f0-9]{64}$/.test(result.token))
        throw new Error('認証更新の応答を確認できませんでした。');
      return result.token;
    } finally {
      clearTimeout(timeout);
    }
  },
  onError: showError,
  onAuthError: () => {
    rustActiveStream?.controller.abort();
    rustActiveStream = null;
    online = false;
    updateConfigControls();
    renderHeader();
    renderPermissions();
    login.show();
  }
});

function validateRustRuntime(snapshot) {
  if (
    !snapshot ||
    typeof snapshot !== 'object' ||
    Array.isArray(snapshot) ||
    !isRustRuntimePhase(snapshot.phase) ||
    typeof snapshot.connected !== 'boolean' ||
    (snapshot.connected && !snapshot.active) ||
    typeof snapshot.bootId !== 'string' ||
    !snapshot.bootId ||
    !Number.isSafeInteger(snapshot.seq) ||
    snapshot.seq < 0
  ) {
    throw new Error('サーバーの状態を確認できませんでした。');
  }
  validatePermissions(snapshot.permissions, snapshot.active);
  validateElicitations(snapshot.elicitations ?? [], snapshot.active);
  validateSetupElicitations(snapshot.setupElicitations ?? [], { phase: snapshot.phase, active: snapshot.active });
}

function rustRuntimeFields(snapshot) {
  const { phase, connected, error, agent, capabilities, active, permissions, bootId, seq } = snapshot;
  return {
    phase,
    connected,
    error,
    agent,
    capabilities,
    active,
    permissions,
    elicitations: snapshot.elicitations ?? [],
    setupElicitations: snapshot.setupElicitations ?? [],
    bootId,
    seq
  };
}

async function refreshRustLists(credential, current, initial) {
  const generation = ++rustListGeneration;
  const mediaGeneration = rustMediaGeneration;
  let state;
  try {
    state = initial ?? (await api('/api/state', undefined, { headers: { 'X-Copilot-Local-Token': credential } }));
  } catch (error) {
    if (generation !== rustListGeneration || !current()) return;
    throw error;
  }
  if (generation !== rustListGeneration || !current()) return;
  let sessions = savedSessionsToUi(state.sessions);
  if (!savedOutcomesMatchRuntime(state, S, seenSeq)) {
    sessions = sessions.map((row) => ({ ...row, persistedOutcome: 'unknown' }));
  }
  const workspaces = workspacesToUi(state.workspaces);
  const workspacesChanged = JSON.stringify(rustWorkspaces) !== JSON.stringify(workspaces);
  if (mediaGeneration === rustMediaGeneration && !rustMediaDeletions.size) {
    rustMediaPending =
      Number.isSafeInteger(state.mediaCleanupPending) && state.mediaCleanupPending >= 0
        ? state.mediaCleanupPending
        : null;
    renderRustMediaCleanup();
  }
  if (workspacesChanged) {
    invalidateDiff();
    invalidateRustFiles();
  }
  rustWorkspaces = workspaces;
  applyState({ ...S, sessions, workspaces: workspaces.map((row) => row.path) }, false);
  if (workspacesChanged && inspector === 'files') {
    rustFileDirectory = '';
    loadRustFiles().catch(showError);
  }
}

function rememberRustNotice(set, id) {
  set.add(id);
  if (set.size > 5000) set.delete(set.values().next().value);
}

function scheduleRustDesktopNotice(notice, view) {
  const eligible = (item) =>
    item &&
    rustNotificationsReady &&
    online &&
    rustDesktopEnabled &&
    notificationSettings.enabled &&
    notificationSettings[item.kind === 'question' ? 'approval' : item.kind] &&
    ['approval', 'question', 'complete', 'error'].includes(item.kind) &&
    !item.read &&
    !(['approval', 'question'].includes(item.kind) && item.resolved) &&
    notificationSupported() &&
    Notification.permission === 'granted';
  if (!eligible(notice)) {
    rustPendingNotifications.delete(notice.id);
    return;
  }
  const timer = setTimeout(
    () => {
      rustPendingNotifications.delete(notice.id);
      const latest = S.notifications?.find((item) => item.id === notice.id);
      if (view !== rustNotificationView || rustShownNotifications.has(notice.id) || !eligible(latest)) return;
      rememberRustNotice(rustShownNotifications, notice.id);
      rustNotificationChannel?.postMessage(notice.id);
      const row = findSessionForReference(S.sessions, latest);
      const label = {
        approval: T.notificationApproval,
        question: T.notificationQuestion,
        complete: T.notificationComplete,
        error: T.notificationError
      }[latest.kind];
      try {
        const desktop = new Notification(`acp-local-ide · ${label}`, {
          body: shortPath(row?.cwd),
          tag: `acp-local-ide:${notice.id}`,
          silent: !notificationSettings.sound
        });
        desktop.onclick = () => {
          window.focus();
          const current = S.notifications?.find((item) => item.id === notice.id);
          if (current && rustNotificationsReady) openNotification(current).catch(showError);
        };
      } catch {
        toast(T.notificationUnsupported);
      }
    },
    Math.floor(Math.random() * 150)
  );
  rustPendingNotifications.set(notice.id, timer);
}

async function refreshRustNotifications(credential, current, append = false, notify = false, signal = undefined) {
  const before = append ? rustNotificationCursor : null;
  if (append && (!rustNotificationsReady || before === null)) return;
  const generation = ++rustNotificationGeneration;
  if (!append) {
    rustNotificationView++;
    rustNotificationsReady = false;
    for (const [id, timer] of rustPendingNotifications) {
      clearTimeout(timer);
      rustPendingNotifications.set(id, null);
    }
  }
  rustNotificationBusy = true;
  rustNotificationNotice.textContent = '通知を取得中…';
  rustNotificationMore.disabled = true;
  renderNotificationSettings();
  renderNotifications();
  try {
    const page = await api(
      '/api/notifications/list',
      { before, limit: 25 },
      {
        headers: { 'X-Copilot-Local-Token': credential, 'Content-Type': 'application/json' },
        ...(signal ? { signal } : {})
      }
    );
    if (generation !== rustNotificationGeneration || !current()) return;
    const checked = notificationPage(page, before, append ? rustNotificationRows : []);
    applyRustNotificationPreferences(checked.preferences);
    rustNotificationRows = checked.notifications;
    rustNotificationCursor = checked.nextBefore;
    rustDesktopEnabled = checked.desktopEnabled;
    S.notifications = checked.notifications.map((notice) => ({
      ...notice,
      rowId: notice.sessionId ?? undefined,
      sessionId: notice.agentSessionId,
      agentProfileId: notice.agentProfileId ?? undefined
    }));
    rustNotificationsReady = true;
    if (!append) {
      const pending = new Set(rustPendingNotifications.keys());
      for (const notice of S.notifications) {
        if (
          pending.has(notice.id) ||
          (notify && rustNotificationsInitialized && !rustKnownNotifications.has(notice.id))
        ) {
          scheduleRustDesktopNotice(notice, rustNotificationView);
          pending.delete(notice.id);
        }
        rememberRustNotice(rustKnownNotifications, notice.id);
      }
      for (const id of pending) rustPendingNotifications.delete(id);
    } else {
      for (const notice of S.notifications) rememberRustNotice(rustKnownNotifications, notice.id);
    }
    rustNotificationsInitialized = true;
    rustNotificationNotice.textContent = `デスクトップ通知: ${rustDesktopEnabled ? '有効' : '無効'}`;
    renderNotificationSettings();
    renderNotifications();
  } catch (error) {
    if (generation !== rustNotificationGeneration || !current()) return;
    rustNotificationsReady = false;
    for (const timer of rustPendingNotifications.values()) clearTimeout(timer);
    rustPendingNotifications.clear();
    rustNotificationNotice.textContent = `通知を取得できません: ${error.message}`;
    renderNotificationSettings();
    renderNotifications();
    throw error;
  } finally {
    if (generation === rustNotificationGeneration && current()) {
      rustNotificationBusy = false;
      renderNotificationSettings();
      renderNotifications();
    }
  }
}

const dialogRestores = new WeakMap();
function showModal(dialog, restore) {
  dialog.showModal();
  if (!dialogRestores.has(dialog)) {
    dialog.addEventListener('close', () => {
      if (dialog.open) return;
      const target = dialogRestores.get(dialog);
      dialogRestores.set(dialog, null);
      if (target?.isConnected && target.getClientRects().length && !target.closest('[inert]')) {
        target.focus({ preventScroll: true });
      }
    });
  }
  dialogRestores.set(dialog, restore);
}
function openDialog(id) {
  const restore = floatingReturn ?? document.activeElement;
  closeFloating(false);
  showModal($(id), restore);
  if (id === 'workspace-dialog') workspaceIntentGeneration++;
}
function newChat(preferredWorkspace = null) {
  if (pending || !['idle', 'offline'].includes(S.phase)) return;
  if (!S.workspaces.length) {
    openDialog('workspace-dialog');
    return;
  }
  viewIntentGeneration++;
  const paths = [...new Set(S.workspaces.filter(Boolean))];
  const selected = paths.includes(preferredWorkspace)
    ? preferredWorkspace
    : paths.includes(S.active?.cwd)
      ? S.active.cwd
      : paths[0];
  selectOptions(
    $('new-cwd'),
    paths.map((p) => ({ value: p, name: p })),
    selected,
    ''
  );
  $('rust-request-yolo').checked = false;
  $('rust-new-model').value = '';
  $('new-context').value = S.active?.requestedContext ?? 'inherit';
  openDialog('new-dialog');
}

function revealConversation() {
  closeFloating(false);
  if (inspector && (matchMedia('(max-width: 1000px)').matches || $('shell').classList.contains('inspector-expanded')))
    closeInspector(false);
  (previewSession ? $('chat-scroll') : $('prompt')).focus({ preventScroll: true });
}

async function previewHistory(row, canDisplay = null) {
  viewIntentGeneration++;
  historyIdentity(row);
  if (!rustSavedHistoryCurrent(row)) throw new Error('会話の一覧が変わりました。もう一度選択してください。');
  if (sessionIdentity(row) === sessionIdentity(S.active)) {
    returnToLive();
    return;
  }
  const request = ++viewRequest,
    loading = showSessionLoading();
  pendingPreviewTarget = row;
  closeFloating(false);
  try {
    const result = await api(historyUrl(row, null, null));
    if (request !== viewRequest || !rustSavedHistoryCurrent(row) || (canDisplay && !canDisplay())) return;
    const history = initialSavedHistory(result);
    previewSession = {
      ...row,
      items: timelineFromRecords(history.records),
      before: history.before,
      rustHistory: history
    };
    syncDraft();
    invalidateDiff();
    invalidateRustFiles();
    if (inspector === 'files') loadRustFiles().catch(showError);
    $('diff-note').textContent = '履歴を閲覧中';
    renderHeader();
    renderMessages();
    renderUsage();
    renderAcpPlan();
    renderPermissions();
    updateConfigControls();
    scheduleHistory();
    revealConversation();
  } finally {
    if (request === viewRequest) pendingPreviewTarget = null;
    hideSessionLoading(loading);
  }
}
function rustSavedHistoryCurrent(row) {
  if (!Array.isArray(S.sessions)) return false;
  const match = findSessionForReference(S.sessions, row);
  return !!match && !match.deleted && match.cwd === row.cwd && sessionIdentity(match) === sessionIdentity(row);
}
function returnToLive() {
  viewIntentGeneration++;
  cancelSessionLoading();
  viewRequest++;
  pendingPreviewTarget = null;
  previewSession = null;
  syncDraft();
  invalidateDiff();
  renderHeader();
  renderMessages();
  renderUsage();
  renderAcpPlan();
  renderPermissions();
  updateConfigControls();
  scheduleHistory();
  if (inspector === 'diff') loadDiff().catch(showError);
  if (inspector === 'files') loadRustFiles().catch(showError);
  revealConversation();
}
// The user has chosen to open a conversation. Leave the read-only preview before sending
// the request, so the expected sessions_changed event cannot be mistaken for
// an unrelated invalidation. Keep the loading state and view intent intact.
function leaveRustPreviewForOpen() {
  if (!previewSession && !pendingPreviewTarget) return;
  viewRequest++;
  pendingPreviewTarget = null;
  previewSession = null;
  syncDraft();
  invalidateDiff();
  renderHeader();
  renderMessages();
  renderUsage();
  renderAcpPlan();
  renderPermissions();
  updateConfigControls();
  scheduleHistory();
  if (inspector === 'diff') loadDiff().catch(showError);
  if (inspector === 'files') loadRustFiles().catch(showError);
  revealConversation();
}
async function loadOlder() {
  const row = viewed();
  if (!row?.before) return;
  if (row === previewSession) {
    const request = viewRequest,
      history = row.rustHistory;
    if (!rustSavedHistoryCurrent(row)) throw new Error('会話の一覧が変わりました。もう一度選択してください。');
    const result = await api(historyUrl(row, history.before, history.through));
    if (
      request !== viewRequest ||
      previewSession !== row ||
      row.rustHistory !== history ||
      !rustSavedHistoryCurrent(row)
    )
      return;
    const next = prependSavedHistory(history, result);
    const oldHeight = $('chat-scroll').scrollHeight,
      oldTop = $('chat-scroll').scrollTop;
    row.rustHistory = next;
    row.items = timelineFromRecords(next.records);
    row.before = next.before;
    renderMessages();
    $('chat-scroll').scrollTop = oldTop + $('chat-scroll').scrollHeight - oldHeight;
    return;
  }
  const request = viewRequest,
    records = rustTimelineRows,
    through = rustHistoryThrough,
    before = row.before;
  const result = await api(historyUrl(row, before, through));
  if (
    request !== viewRequest ||
    row !== viewed() ||
    records !== rustTimelineRows ||
    through !== rustHistoryThrough ||
    row.before !== before
  )
    return;
  const history = prependSavedHistory({ records, before, through }, result);
  const oldHeight = $('chat-scroll').scrollHeight,
    oldTop = $('chat-scroll').scrollTop;
  rustTimelineRows = history.records;
  row.items = timelineFromRecords(history.records);
  row.before = history.before;
  renderMessages();
  $('chat-scroll').scrollTop = oldTop + $('chat-scroll').scrollHeight - oldHeight;
}
async function resumeSession(row) {
  if (pending) return;
  return resumeRustSession(row);
}

function waitForRustOpened(opened, destination) {
  if (
    typeof opened?.sessionId !== 'string' ||
    !opened.sessionId ||
    typeof opened.epoch !== 'string' ||
    !opened.epoch ||
    (destination.session && opened.sessionId !== destination.session.agentSessionId)
  ) {
    throw new Error('開始した会話の対象を確認できません。');
  }
  return new Promise((resolve, reject) => {
    const check = () => {
      const active = S.active;
      if (active?.sessionId !== opened.sessionId || active.epoch !== opened.epoch) return;
      try {
        rustActiveTarget(active);
        if (
          active.cwd !== (destination.session?.workspace ?? destination.cwd) ||
          (destination.session &&
            (active.rowId !== destination.session.rowId ||
              active.agentProfileId !== destination.session.agentProfileId))
        ) {
          throw new Error('開始した会話の作業場所またはプロフィールを確認できません。');
        }
        clearTimeout(timer);
        rustStateWaiters.delete(check);
        resolve();
      } catch (error) {
        clearTimeout(timer);
        rustStateWaiters.delete(check);
        reject(error);
      }
    };
    const timer = setTimeout(() => {
      rustStateWaiters.delete(check);
      reject(new Error('開始後の会話状態を確認できません。会話一覧を確認してください。'));
    }, 10000);
    rustStateWaiters.add(check);
    check();
  });
}

async function openRustSession(
  destination,
  context,
  yoloRequested = false,
  fusionChange = null,
  requestedModel = null,
  contextRestartRevision = null
) {
  if (imageReading) throw new Error('画像の読み込みが終わってから会話を切り替えてください。');
  const active = S.active,
    target = active ? rustActiveTarget(active) : null;
  const activeIdentity = sessionIdentity(active),
    activeGeneration = rustActiveGeneration;
  const listGeneration = rustListGeneration,
    intent = viewIntentGeneration;
  const saved = destination.session;
  const workspace = saved?.workspace ?? destination.cwd,
    credential = token;
  const check = () => {
    if (
      !online ||
      (yoloRequested &&
        (intent !== viewIntentGeneration ||
          (!saved &&
            (!$('new-dialog').open ||
              $('new-cwd').value !== destination.cwd ||
              $('new-context').value !== context ||
              requestedStartupModel($('rust-new-model').value) !== requestedModel)))) ||
      activeGeneration !== rustActiveGeneration ||
      sessionIdentity(S.active) !== activeIdentity ||
      S.active?.epoch !== active?.epoch ||
      (fusionChange && S.active?.configRevision !== fusionChange.revision) ||
      (saved
        ? listGeneration !== rustListGeneration || !rustSavedHistoryCurrent(destination.row)
        : !S.workspaces.includes(destination.cwd))
    ) {
      throw new Error('会話または一覧が変わったため、開始を中止しました。');
    }
  };
  if (saved) {
    if (!rustSavedHistoryCurrent(destination.row))
      throw new Error('会話の一覧が変わりました。もう一度選択してください。');
  } else if (!S.workspaces.includes(destination.cwd))
    throw new Error('作業場所の一覧が変わりました。もう一度選択してください。');
  check();
  if (
    yoloRequested &&
    !confirm(
      `対象: ${saved ? `${destination.row.title || '保存済み会話'} (${saved.agentSessionId})` : '新しい会話'}\n作業場所: ${saved?.workspace ?? destination.cwd}\n\nこの会話の Copilot CLI に --yolo を要求します。ファイルの変更、コマンドの実行、通信などが確認なしで行われる可能性があります。実際の適用状態は未確認で、組織ポリシー等による承認は残る場合があります。この会話で要求しますか?`
    )
  )
    return null;
  check();
  leaveRustPreviewForOpen();
  const body = {
    target,
    ...(saved ? { session: saved } : { cwd: destination.cwd }),
    context,
    ...(fusionChange ? { fusionChange } : {}),
    ...(requestedModel ? { model: requestedModel } : {}),
    ...(contextRestartRevision !== null ? { contextRestartRevision } : {}),
    ...(yoloRequested ? { yoloRequested: true, yoloConsent: 'request-cli-yolo' } : {})
  };
  for (let attempt = 0; attempt < 5; attempt++) {
    check();
    let opened;
    try {
      opened = await api('/api/open', body);
    } catch (error) {
      if (!error.status)
        throw new Error('会話の開始結果を確認できません。再試行する前に会話一覧と現在の状態を確認してください。');
      const detail = error.details;
      if (detail?.kind === 'workspace_approval_required') {
        workspaceApprovalErrors.set(error, { workspace, credential });
      }
      // Only a confirmation can lead to another request. The engine normally
      // clears the old active session before a failed load, so checking that
      // old target for terminal errors would hide the actual failure reason.
      if (!saved || !['directory_changed', 'agent_deletion_review', 'branch_changed'].includes(detail?.kind))
        throw error;
      check();
      let message;
      if (
        detail.kind === 'directory_changed' &&
        typeof detail.path === 'string' &&
        detail.path === saved.workspace &&
        typeof detail.current?.dev === 'string' &&
        /^\d{1,20}$/.test(detail.current.dev) &&
        typeof detail.current?.ino === 'string' &&
        /^\d{1,20}$/.test(detail.current.ino)
      ) {
        message = `保存済みの作業場所を確認してください。\n${detail.path}\nこのフォルダーで会話を再開しますか?`;
        if (!confirm(message)) return null;
        check();
        body.confirmedDirectory = detail.current;
      } else if (
        detail.kind === 'agent_deletion_review' &&
        typeof detail.attemptId === 'string' &&
        detail.attemptId &&
        ['unknown', 'pending', 'reviewed_unknown', 'removed_from_list'].includes(detail.status)
      ) {
        message =
          detail.status === 'removed_from_list'
            ? 'エージェントは以前、一覧から削除したと応答しています。'
            : '以前の削除結果は未確認です。';
        if (
          !confirm(
            `${message}\n再開すると会話が再表示されたり再開が拒否されたりする可能性があります。アプリ側の履歴は保持されています。再開しますか?`
          )
        )
          return null;
        check();
        body.confirmedAgentDeletionAttempt = detail.attemptId;
      } else if (detail.kind === 'branch_changed' && typeof detail.current === 'string' && detail.current) {
        if (
          !confirm(
            `会話の記録: ${detail.recorded ?? '不明'}\n現在のブランチ: ${detail.current}\n\nこのブランチで再開しますか? ブランチの切替は行いません。`
          )
        )
          return null;
        check();
        body.confirmedBranch = detail.current;
      } else throw error;
      continue;
    }
    await waitForRustOpened(opened, destination);
    const followed = intent === viewIntentGeneration;
    if (followed) {
      const approvalError = displayedError && workspaceApprovalErrors.get(displayedError);
      const resumeError = savedSessionRecoveries.get(displayedError);
      if (
        token === credential &&
        ((approvalError?.workspace === workspace && approvalError.credential === credential) ||
          (resumeError?.row.cwd === workspace &&
            resumeError.credential === credential &&
            resumeError.boot === S.bootId))
      ) {
        displayedError = null;
        errorDialog.close();
      }
      returnToLive();
    }
    return { followed };
  }
  throw new Error('作業場所を再確認してください。');
}

async function resumeRustSession(row, yoloRequested = false, requestedModel = null) {
  if (pending || !online || !['idle', 'offline'].includes(S.phase)) return;
  const identity = sessionIdentity(row);
  if (
    identity &&
    S.phase === 'idle' &&
    S.connected &&
    !yoloRequested &&
    requestedModel === null &&
    sessionIdentity(S.active) === identity &&
    S.active.cwd === row.cwd
  ) {
    if (previewSession || pendingPreviewTarget) returnToLive();
    else revealConversation();
    return;
  }
  if (typeof row.cwd !== 'string' || !row.cwd.trim()) throw new Error('保存済み会話の作業場所を確認できません。');
  const destination = {
    row,
    session: { rowId: row.rowId, agentProfileId: row.agentProfileId, agentSessionId: row.sessionId, workspace: row.cwd }
  };
  const intent = viewIntentGeneration,
    credential = token;
  const loading = showSessionLoading();
  closeFloating(false);
  pending = true;
  updateConfigControls();
  try {
    await openRustSession(destination, 'inherit', yoloRequested, null, requestedModel);
  } catch (error) {
    // A rejected open may already have closed the previous agent. Return to a
    // freshly read, read-only history only while this is still the user's view.
    // Never repeat the open, and never replace a newer selection or a session
    // that became active despite the error.
    const canRestore = () =>
      online &&
      token === credential &&
      !previewSession &&
      !floating &&
      !document.querySelector('dialog[open]:not(#error-dialog)') &&
      rustSavedHistoryCurrent(row) &&
      sessionIdentity(S.active) !== sessionIdentity(row);
    let recoveryIntent = intent;
    if (error?.status && intent === viewIntentGeneration && canRestore()) {
      recoveryIntent++;
      try {
        await previewHistory(row, canRestore);
      } catch {
        /* Keep the original open error. */
      }
    }
    const canStartNewChat =
      (error?.status === 404 && error.details?.kind === 'agent_load_resource_not_found') ||
      (error?.status === 409 && error.details?.kind === 'agent_load_internal_error');
    if (
      canStartNewChat &&
      recoveryIntent === viewIntentGeneration &&
      online &&
      token === credential &&
      !floating &&
      !document.querySelector('dialog[open]:not(#error-dialog)') &&
      rustSavedHistoryCurrent(row) &&
      (!previewSession || sessionIdentity(previewSession) === sessionIdentity(row)) &&
      sessionIdentity(S.active) !== sessionIdentity(row)
    ) {
      savedSessionRecoveries.set(error, {
        row,
        credential,
        intent: recoveryIntent,
        generation: rustActiveGeneration,
        boot: S.bootId
      });
    }
    if (error?.details?.kind === 'agent_connection_lost' && !requestedModel) {
      error.message +=
        ' 起動時のモデル指定が必要な構成では、状態を確認してから履歴の「モデルを指定して再開」を選べます。履歴を表示できない場合は会話一覧の「履歴」から開いてください。';
    }
    throw error;
  } finally {
    hideSessionLoading(loading);
    pending = false;
    updateConfigControls();
  }
}

async function setConfig(event) {
  if (previewSession) return;
  const select = event.target,
    available = rustConfigChoice(select.id);
  if (
    select.id === 'model-select' &&
    select.value === '$fusion-retry' &&
    !available?.choices.some((choice) => choice.value === '$fusion-retry')
  ) {
    if (!select.disabled && rustCliFeatures()?.status === 'error') rustCliProbe = null;
    updateConfigControls();
    return;
  }
  const fusionSelect = select.id === 'model-select' && select.value === '$fusion';
  const fusionTier = select.id === 'effort-select' && select.dataset.configId === '$fusion-tier-restart';
  const fusionExit =
    select.id === 'model-select' &&
    S.active?.requestedFusion != null &&
    available?.choices.some((choice) => choice.value === select.value && choice.value !== 'fusion');
  if (fusionSelect || fusionTier || fusionExit) {
    const row = rustFusionRestartRow(),
      value = select.value,
      probe = rustCliFeatures();
    if (
      pending ||
      rustConfigBarrier ||
      !online ||
      !S.connected ||
      S.phase !== 'idle' ||
      select.disabled ||
      !row ||
      !Number.isSafeInteger(S.active?.configRevision) ||
      ((fusionSelect || fusionTier) && (probe?.status !== 'ready' || !probe.features.fusionModel)) ||
      (fusionTier && (!probe.features.fusionTierFlag || !['default', 'standard', 'high', 'max'].includes(value)))
    ) {
      updateConfigControls();
      throw new Error('Fusion または会話の状態が変わりました。現在の選択肢を確認してください。');
    }
    const revision = S.active.configRevision,
      identity = sessionIdentity(S.active),
      epoch = S.active.epoch;
    const intent = viewIntentGeneration;
    const change = fusionExit
      ? { mode: 'model', model: value, revision }
      : { mode: 'fusion', tier: fusionTier && value !== 'default' ? value : null, revision };
    if (!fusionExit && S.active.requestedFusion && S.active.requestedFusion.tier === change.tier) {
      updateConfigControls();
      return;
    }
    const description = fusionExit ? `モデル ${value}` : `Copilot Fusion${change.tier ? ` / ${change.tier}` : ''}`;
    if (
      !confirm(
        `会話: ${row.title || row.sessionId}\n作業場所: ${row.cwd}\n\n同じ会話を再起動して ${description} を CLI に要求します。実際に適用されるかは確認できません。CLI の --yolo は再指定しません。続けますか?`
      )
    ) {
      updateConfigControls();
      return;
    }
    if (
      !online ||
      !S.connected ||
      S.phase !== 'idle' ||
      pending ||
      rustConfigBarrier ||
      intent !== viewIntentGeneration ||
      sessionIdentity(S.active) !== identity ||
      S.active?.epoch !== epoch ||
      S.active?.configRevision !== revision ||
      !rustSavedHistoryCurrent(row) ||
      !rustFusionRestartRow()
    ) {
      updateConfigControls();
      throw new Error('会話または設定が変わったため、再起動を中止しました。');
    }
    const destination = {
      row,
      session: {
        rowId: row.rowId,
        agentProfileId: row.agentProfileId,
        agentSessionId: row.sessionId,
        workspace: row.cwd
      }
    };
    const loading = showSessionLoading();
    pending = true;
    updateConfigControls();
    try {
      await openRustSession(destination, 'inherit', false, change);
    } finally {
      hideSessionLoading(loading);
      pending = false;
      updateConfigControls();
    }
    return;
  }
  if (select.id === 'context-select' && select.dataset.configId === '$context-restart') {
    const row = rustContextRestartRow(),
      value = select.value;
    if (
      pending ||
      rustConfigBarrier ||
      !online ||
      !S.connected ||
      S.phase !== 'idle' ||
      select.disabled ||
      !row ||
      !Number.isSafeInteger(S.active?.configRevision) ||
      !['default', 'long_context'].includes(value)
    ) {
      updateConfigControls();
      throw new Error('設定または会話の状態が変わりました。現在の選択肢を確認してください。');
    }
    if (S.active.requestedContext === value) {
      updateConfigControls();
      return;
    }
    const identity = sessionIdentity(S.active),
      epoch = S.active.epoch,
      intent = viewIntentGeneration;
    const revision = S.active.configRevision;
    const requestedModel = S.active.requestedModel == null ? null : requestedStartupModel(S.active.requestedModel);
    const fusion = S.active.requestedFusion;
    const modelNotice = requestedModel
      ? `起動時に要求したモデル ${requestedModel} も再指定します。現在の適用モデルとは異なる可能性があります。`
      : fusion && typeof fusion === 'object'
        ? `保存済みの Fusion 要求${fusion.tier ? ` (${fusion.tier})` : ''} も再指定します。`
        : 'モデルは指定しません。';
    if (
      !confirm(
        `会話: ${row.title || row.sessionId}\n作業場所: ${row.cwd}\n\n同じ会話を再起動して ${value} を要求します。${modelNotice} 実際に適用されるかは確認できません。CLI の --yolo は再指定しません。続けますか?`
      )
    ) {
      updateConfigControls();
      return;
    }
    if (
      !online ||
      !S.connected ||
      S.phase !== 'idle' ||
      pending ||
      rustConfigBarrier ||
      intent !== viewIntentGeneration ||
      sessionIdentity(S.active) !== identity ||
      S.active?.epoch !== epoch ||
      S.active?.configRevision !== revision ||
      (S.active?.requestedModel ?? null) !== requestedModel ||
      !rustSavedHistoryCurrent(row) ||
      !rustContextRestartRow()
    ) {
      updateConfigControls();
      throw new Error('会話または一覧が変わったため、再起動を中止しました。');
    }
    const destination = {
      row,
      session: {
        rowId: row.rowId,
        agentProfileId: row.agentProfileId,
        agentSessionId: row.sessionId,
        workspace: row.cwd
      }
    };
    const loading = showSessionLoading();
    pending = true;
    updateConfigControls();
    try {
      await openRustSession(destination, value, false, null, requestedModel, revision);
    } finally {
      hideSessionLoading(loading);
      pending = false;
      updateConfigControls();
    }
    return;
  }
  if (
    pending ||
    rustConfigBarrier ||
    !online ||
    !S.connected ||
    S.phase !== 'idle' ||
    select.disabled ||
    !available ||
    select.dataset.configId !== available.config.id ||
    !available.choices.some((choice) => choice.value === select.value) ||
    !Number.isSafeInteger(S.active?.configRevision)
  ) {
    updateConfigControls();
    throw new Error('設定または会話の状態が変わりました。現在の選択肢を確認してください。');
  }
  const target = rustActiveTarget(S.active),
    revision = S.active.configRevision;
  if (available.config.currentValue === select.value) {
    updateConfigControls();
    return;
  }
  const body = { target, configId: available.config.id, value: select.value, revision };
  const barrier = { selectId: select.id, configId: body.configId, value: body.value, revision };
  rustConfigBarrier = barrier;
  pending = true;
  updateConfigControls();
  try {
    const result = await api('/api/config', body);
    if (result?.confirmed !== true)
      throw new Error('設定結果を確認できません。会話を開き直して状態を確認してください。');
  } catch (error) {
    if (rustConfigBarrier === barrier) {
      if (error.status) rustConfigBarrier = null;
      else barrier.selectId = null;
    }
    if (!error.status) throw new Error('設定結果を確認できません。会話を開き直して状態を確認してください。');
    throw error;
  } finally {
    pending = false;
    updateConfigControls();
  }
}

async function sendPrompt() {
  if (
    previewSession ||
    pending ||
    imageReading ||
    !online ||
    !S.connected ||
    !S.active ||
    (S.phase !== 'idle' && !canQueuePrompt())
  )
    return;
  const text = $('prompt').value;
  const references = rustReferences;
  if (!text.trim() && !attachments.length && !references.length) return;
  const submission = { draftKey: selectedDraft, revision: draftRevision, text, images: attachments, references };
  if (canQueuePrompt()) {
    enqueuePrompt(submission);
    return;
  }
  const target = rustActiveTarget(S.active);
  if (references.length && text.trim().startsWith('/') && !/^\/question\s/.test(text.trimStart())) {
    throw new Error('ファイル参照を付けたコマンドは実行できません。');
  }
  if (!attachments.length && text.trim() === '/diff') {
    showInspector('diff');
    clearSubmittedDraft(submission);
    return;
  }
  if (!attachments.length && text.trim() === '/new') {
    newChat();
    return;
  }
  if (!attachments.length && text.trim() === '/goal') {
    clearSubmittedDraft(submission);
    openFloating('goals');
    updateConfigControls();
    return;
  }
  if (!attachments.length && text.trim() === '/copy') {
    const message = S.active.items.findLast((i) => i.kind === 'assistant');
    if (message) await copy(message.text);
    clearSubmittedDraft(submission);
    updateConfigControls();
    return;
  }
  pending = true;
  updateConfigControls();
  try {
    await sendRustPrompt(submission, target);
  } finally {
    pending = false;
    updateConfigControls();
  }
}

function makePromptBody(submission, target, operationId, confirmedBranch) {
  const { text, images, references } = submission;
  return {
    target,
    text,
    images: images.map(({ mimeType, data }) => ({ mimeType, data })),
    operationId,
    references,
    ...(confirmedBranch === undefined || confirmedBranch === null ? {} : { confirmedBranch })
  };
}

async function sendRustPrompt(submission, target) {
  const identity = sessionIdentity(S.active),
    generation = draftGeneration;
  const current = () =>
    !previewSession &&
    online &&
    S.connected &&
    S.phase === 'idle' &&
    sessionIdentity(S.active) === identity &&
    S.active?.epoch === target.epoch &&
    selectedDraft === submission.draftKey &&
    draftGeneration === generation &&
    draftRevision === submission.revision &&
    $('prompt').value === submission.text &&
    attachments === submission.images &&
    rustReferences === submission.references;
  const digest = await submissionDigest(crypto, submission.text, submission.images, submission.references);
  if (!current()) throw new Error('会話または下書きが変わったため送信を中止しました。');
  let operation = readPendingSubmission(sessionStorage);
  if (
    operation &&
    (operation.invalid ||
      operation.identity !== identity ||
      operation.epoch !== target.epoch ||
      operation.digest !== digest)
  ) {
    if (
      !confirm(
        '前の送信結果は未確認で、既に実行された可能性があります。会話と作業先を確認してください。未確認の操作 ID を破棄して、この内容を新たに送信しますか?'
      )
    )
      return;
    if (!current()) throw new Error('会話または下書きが変わったため送信を中止しました。');
    writePendingSubmission(sessionStorage, null);
    operation = null;
  }
  if (!operation) {
    operation = { version: 1, identity, epoch: target.epoch, digest, operationId: crypto.randomUUID() };
    writePendingSubmission(sessionStorage, operation);
  }
  const body = makePromptBody(submission, target, operation.operationId, operation.confirmedBranch);
  try {
    let result;
    try {
      result = await api('/api/prompt', body);
    } catch (error) {
      if (error.details?.kind !== 'branch_changed') throw error;
      if (typeof error.details.current !== 'string' || !error.details.current)
        throw new Error('現在のブランチを確認できません。会話を開き直してください。');
      if (!confirm(`${error.details.recorded ?? '-'} → ${error.details.current}\n現在のブランチで送信しますか?`)) {
        writePendingSubmission(sessionStorage, null);
        return;
      }
      if (!current()) throw new Error('会話または下書きが変わったため送信を中止しました。');
      operation = { ...operation, confirmedBranch: error.details.current };
      writePendingSubmission(sessionStorage, operation);
      result = await api('/api/prompt', { ...body, confirmedBranch: operation.confirmedBranch });
    }
    if (typeof result?.turnId !== 'string' || !result.turnId || typeof result.alreadyRecorded !== 'boolean') {
      throw new Error('送信結果を確認できません。');
    }
    if (!clearSubmittedDraft(submission)) throw new Error('入力または参照下書きを消去できません。');
    writePendingSubmission(sessionStorage, null);
    if (selectedDraft === submission.draftKey) $('chat-scroll').scrollTop = $('chat-scroll').scrollHeight;
    if (result.alreadyRecorded)
      showError(
        new Error('同じ操作は既に記録されています。実行・完了を意味しません。会話と作業先で結果を確認してください。')
      );
  } catch (error) {
    if (submissionRejectedBeforeSend(error)) {
      writePendingSubmission(sessionStorage, null);
      throw error;
    }
    throw new Error(
      `${error.message} 送信結果は未確認です。同じ会話・内容・画像・参照で再送すると同じ操作 ID で確認します。`
    );
  }
}

function closeCommandMenu() {
  $('commands').hidden = true;
  const prompt = $('prompt');
  if (prompt.getAttribute('aria-activedescendant')?.startsWith('command-')) {
    prompt.removeAttribute('aria-activedescendant');
  }
}

function commandMenu() {
  const prompt = $('prompt'),
    menu = $('commands'),
    text = prompt.value;
  if (menu.contains(document.activeElement)) prompt.focus({ preventScroll: true });
  closeCommandMenu();
  if (attachments.length || rustReferences.length || !/^\/[^\s]*$/.test(text)) {
    return;
  }
  const local = [
    { name: 'diff', description: '作業ディレクトリの差分を表示' },
    { name: 'copy', description: '最後の回答をコピー' },
    { name: 'new', description: T.newChat },
    { name: 'goal', description: 'Task FocusのGoalを取り込む' }
  ];
  if (S.agent?.name === 'Copilot')
    local.push({ name: 'question', input: true, description: '進める前に Copilot に確認質問を依頼する' });
  const commands = [
    ...new Map(
      [
        ...(S.active?.commands ?? []).filter((c) => c && typeof c.name === 'string' && rustCommandAllowed(c.name)),
        ...local
      ].map((c) => [c.name, c])
    ).values()
  ]
    .filter((c) => c.name.toLowerCase().startsWith(text.slice(1).toLowerCase()))
    .slice(0, 30);
  menu.replaceChildren();
  for (const [index, command] of commands.entries()) {
    const button = el('button', 'command-item');
    button.setAttribute('role', 'option');
    button.id = `command-${index}`;
    button.tabIndex = -1;
    button.setAttribute('aria-selected', 'false');
    button.append(el('strong', '', `/${rustCommandLabel(command.name)}`));
    if (command.description) button.title = command.description;
    button.addEventListener('click', () => {
      $('prompt').value = rustCommandInsertion(command.name, !!command.input || command.name === 'rename');
      $('prompt').dispatchEvent(new Event('input', { bubbles: true }));
      closeCommandMenu();
      $('prompt').focus();
      updateConfigControls();
    });
    menu.append(button);
  }
  menu.hidden = !commands.length;
}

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
function closeUsagePopover(restoreFocus = false) {
  if (floating === 'usage') closeFloating(restoreFocus);
}
function toggleUsagePopover() {
  toggleFloating('usage');
}
function showInspector(tab) {
  if (tab !== 'diff' && tab !== 'files') return Promise.resolve();
  invalidateDiff();
  invalidateRustFiles();
  inspector = tab;
  $('inspector').hidden = false;
  $('shell').classList.add('with-inspector');
  $('diff-panel').hidden = tab !== 'diff';
  $('refresh-diff').hidden = tab !== 'diff';
  $('rust-files-refresh').hidden = tab !== 'files';
  $('diff-toggle').classList.toggle('is-active', tab === 'diff');
  $('diff-toggle').setAttribute('aria-expanded', String(tab === 'diff'));
  $('rust-files-panel').hidden = tab !== 'files';
  $('rust-files-toggle').classList.toggle('is-active', tab === 'files');
  $('rust-files-toggle').setAttribute('aria-expanded', String(tab === 'files'));
  $('inspector-heading').replaceChildren(
    icon(tab === 'files' ? 'folder' : 'diff'),
    el('span', '', tab === 'files' ? 'ファイル' : 'Git の差分')
  );
  syncPanels();
  const task = tab === 'files' ? loadRustFiles() : loadDiff();
  task.catch(showError);
  return task;
}

function invalidateRustFiles() {
  rustFilesGeneration++;
  rustFilesView++;
  rustFileReadGeneration++;
  rustDraftListGeneration++;
  rustDraftListBusy = false;
  rustDraftListCursor = null;
  rustDraftListCount = 0;
  $('rust-drafts-list').replaceChildren();
  $('rust-drafts-more').hidden = true;
  $('rust-drafts-status').textContent = '';
  clearRustFileSearch();
  hideRustEditor();
  $('rust-files-list').replaceChildren();
  $('rust-files-notice').textContent = '';
  $('rust-file-title').textContent = '';
  $('rust-file-content').textContent = '';
  $('rust-file-content').hidden = true;
}

function hideRustEditor() {
  clearTimeout(rustEditorTimer);
  rustEditorTimer = null;
  rustEditor = null;
  $('rust-file-editor').hidden = true;
  $('rust-file-text').value = '';
  $('rust-file-disk').textContent = '';
  $('rust-file-disk').hidden = true;
}

function rustFileScope() {
  if (!online || !S.active || previewSession) return null;
  const target = rustActiveTarget(S.active),
    identity = sessionIdentity(S.active),
    cwd = S.active.cwd;
  const workspace = rustWorkspaces.find((row) => row.path === cwd);
  if (!workspace) return null;
  const generation = rustActiveGeneration;
  const current = () =>
    online &&
    inspector === 'files' &&
    !previewSession &&
    generation === rustActiveGeneration &&
    sessionIdentity(S.active) === identity &&
    S.active?.epoch === target.epoch &&
    S.active?.cwd === cwd &&
    rustWorkspaces.some((row) => row.id === workspace.id && row.path === cwd);
  return { target, workspaceId: workspace.id, rowId: S.active.rowId, profileId: S.active.agentProfileId, current };
}

function saveRustReferences(next) {
  if (!selectedDraft || !validReferences(next)) throw new Error('参照を確認できません。');
  rustReferences = next.map(({ workspaceId, path, version }) => ({ workspaceId, path, version }));
  draftRevision++;
  const draft = drafts.get(selectedDraft) ?? { text: $('prompt').value, images: attachments };
  draft.references = rustReferences;
  draft.revision = draftRevision;
  drafts.set(selectedDraft, draft);
  renderRustReferences();
  updateConfigControls();
}

function renderRustReferences() {
  const tray = $('rust-references'),
    status = $('rust-reference-status'),
    list = $('rust-reference-list');
  list.replaceChildren();
  tray.hidden = !rustReferences.length;
  status.textContent = '';
  for (const [index, reference] of rustReferences.entries()) {
    const item = el('span', 'rust-reference');
    item.append(el('span', '', reference.path));
    const remove = el('button', 'subtle', '削除');
    remove.type = 'button';
    remove.setAttribute('aria-label', `${reference.path} の参照を削除`);
    remove.disabled = !!previewSession || pending;
    remove.addEventListener('click', () => {
      if (previewSession || pending) return;
      try {
        const wasAtLimit = rustReferences.length === 8;
        saveRustReferences(rustReferences.filter((_, i) => i !== index));
        if (wasAtLimit) clearRustMentions();
      } catch (error) {
        showError(error);
      }
    });
    item.append(remove);
    list.append(item);
  }
}

function rustMentionScope() {
  if (!online || !S.connected || !S.active || previewSession || pending) return null;
  const identity = sessionIdentity(S.active),
    target = rustActiveTarget(S.active),
    cwd = S.active.cwd;
  const workspace = rustWorkspaces.find((row) => row.path === cwd),
    generation = rustActiveGeneration;
  if (!workspace || selectedDraft !== identity) return null;
  return {
    target,
    workspaceId: workspace.id,
    current: () =>
      online &&
      S.connected &&
      !previewSession &&
      !pending &&
      generation === rustActiveGeneration &&
      selectedDraft === identity &&
      sessionIdentity(S.active) === identity &&
      S.active?.epoch === target.epoch &&
      S.active?.cwd === cwd &&
      rustWorkspaces.some((row) => row.id === workspace.id && row.path === cwd)
  };
}

function clearRustMentions() {
  rustMentionGeneration++;
  clearTimeout(rustMentionTimer);
  rustMentionTimer = null;
  const job = rustMentionJob;
  rustMentionJob = null;
  $('rust-mentions').hidden = true;
  $('rust-mentions').classList.remove('reference-limit');
  $('rust-mention-results').replaceChildren();
  $('rust-mention-status').textContent = '';
  $('prompt').removeAttribute('aria-activedescendant');
  $('prompt').setAttribute('aria-controls', 'commands');
  if (job) {
    job.controller.abort();
    void api('/api/files/search/cancel', { target: job.scope.target, searchId: job.id }).catch((error) => {
      showError(new Error(`ファイル候補検索の中止を確認できません: ${error.message}`));
    });
  }
}

function scheduleRustMentions() {
  clearRustMentions();
  const input = $('prompt'),
    match = mentionAtCaret(input.value, input.selectionStart, input.selectionEnd, rustMentionComposing);
  const scope = rustMentionScope();
  if (!match || !scope) return;
  $('commands').hidden = true;
  $('rust-mentions').hidden = false;
  if (rustReferences.length >= 8) {
    $('rust-mentions').classList.add('reference-limit');
    $('rust-mention-status').textContent = 'ファイル参照は8件までです。';
    return;
  }
  const generation = rustMentionGeneration,
    original = input.value;
  const current = () =>
    generation === rustMentionGeneration &&
    scope.current() &&
    input.value === original &&
    input.selectionStart === match.end &&
    input.selectionEnd === match.end &&
    !rustMentionComposing;
  $('rust-mention-status').textContent = 'ファイル候補を検索中…';
  rustMentionTimer = setTimeout(() => {
    if (!current()) return;
    const job = { id: crypto.randomUUID(), scope, controller: new AbortController() };
    rustMentionJob = job;
    void (async () => {
      try {
        const page = await api(
          '/api/files/search',
          {
            target: scope.target,
            workspaceId: scope.workspaceId,
            searchId: job.id,
            query: match.query,
            mode: 'name',
            after: null,
            limit: 8
          },
          { signal: job.controller.signal }
        );
        if (!current() || rustMentionJob !== job) return;
        if (
          !page ||
          !Array.isArray(page.results) ||
          page.results.length > 8 ||
          !Number.isSafeInteger(page.examinedFiles) ||
          page.examinedFiles < 0 ||
          !Number.isSafeInteger(page.skippedFiles) ||
          page.skippedFiles < 0 ||
          typeof page.incomplete !== 'boolean' ||
          !(
            page.nextAfter === null ||
            (validRustRelativePath(page.nextAfter) && new TextEncoder().encode(page.nextAfter).length <= 4096)
          )
        ) {
          throw new Error('ファイル候補を確認できません。');
        }
        let previous = null;
        for (const result of page.results) {
          if (
            !result ||
            !validRustRelativePath(result.path) ||
            new TextEncoder().encode(result.path).length > 4096 ||
            result.line !== null ||
            result.snippet !== null ||
            (previous !== null && compareFileNames(previous, result.path) >= 0)
          ) {
            throw new Error('ファイル候補の順序または内容を確認できません。');
          }
          previous = result.path;
        }
        if (page.nextAfter !== null && previous !== null && compareFileNames(previous, page.nextAfter) > 0)
          throw new Error('ファイル候補の続きを確認できません。');
        $('rust-mention-status').textContent =
          `${page.results.length} 件${page.incomplete || page.nextAfter ? '（一部のみ）' : ''}。保存済みファイルを選択します。`;
        for (const [index, result] of page.results.entries()) {
          const button = el('button', 'command-item', result.path);
          button.type = 'button';
          button.id = `rust-mention-${index}`;
          button.setAttribute('role', 'option');
          button.setAttribute('aria-selected', 'false');
          button.tabIndex = -1;
          button.addEventListener('mousedown', (event) => event.preventDefault());
          button.addEventListener('click', () => {
            if (!current() || button.disabled) return;
            button.disabled = true;
            void (async () => {
              try {
                const file = validateRustFile(
                  await api('/api/files/read', {
                    target: scope.target,
                    workspaceId: scope.workspaceId,
                    path: result.path
                  })
                );
                if (!current()) return;
                const updated = removeSelectedMention(input.value, match);
                if (updated === null) return;
                const next = [
                  ...rustReferences.filter(
                    (ref) => !(ref.workspaceId === scope.workspaceId && ref.path === result.path)
                  ),
                  { workspaceId: scope.workspaceId, path: result.path, version: file.version }
                ];
                saveRustReferences(next);
                input.value = updated;
                clearRustMentions();
                input.focus();
                input.setSelectionRange(match.start, match.start);
                input.dispatchEvent(new Event('input', { bubbles: true }));
              } catch (error) {
                if (current()) showError(error);
              } finally {
                button.disabled = false;
              }
            })();
          });
          $('rust-mention-results').append(button);
        }
        if (page.results.length) $('prompt').setAttribute('aria-controls', 'rust-mentions');
      } catch (error) {
        if (current() && error.name !== 'AbortError') {
          $('rust-mention-status').textContent = `ファイル候補を取得できません: ${error.message}`;
        }
      } finally {
        if (rustMentionJob === job) rustMentionJob = null;
      }
    })();
  }, 300);
}

function compareFileNames(a, b) {
  const left = new TextEncoder().encode(a),
    right = new TextEncoder().encode(b);
  for (let i = 0; i < Math.min(left.length, right.length); i++) if (left[i] !== right[i]) return left[i] - right[i];
  return left.length - right.length;
}

function clearRustFileSearch() {
  rustFileSearchGeneration++;
  const job = rustFileSearchJob;
  rustFileSearchJob = null;
  rustFileSearchCursor = null;
  rustFileSearchCount = 0;
  rustFileSearchPartial = false;
  rustFileSearchSkipped = 0;
  $('rust-file-search-results').replaceChildren();
  $('rust-file-search-status').textContent = '';
  $('rust-file-search-more').hidden = true;
  $('rust-file-search-cancel').hidden = true;
  if (job) {
    job.controller.abort();
    void api('/api/files/search/cancel', { target: job.scope.target, searchId: job.id }).catch((error) => {
      showError(new Error(`検索の中止を確認できません: ${error.message}`));
    });
  }
}

function validRustRelativePath(path) {
  return (
    typeof path === 'string' &&
    !!path &&
    !/[\\\0]/.test(path) &&
    !path.split('/').some((part) => !part || part === '.' || part === '..')
  );
}

function rustSearchPosition(value, mode) {
  if (mode === 'name') {
    if (!validRustRelativePath(value) || new TextEncoder().encode(value).length > 4096)
      throw new Error('ファイル検索の続きを確認できません。');
    return { path: value, line: null };
  }
  if (typeof value !== 'string' || new TextEncoder().encode(value).length > 32768)
    throw new Error('ファイル検索の続きを確認できません。');
  let cursor;
  try {
    cursor = JSON.parse(value);
  } catch {
    throw new Error('ファイル検索の続きを確認できません。');
  }
  if (
    !cursor ||
    typeof cursor !== 'object' ||
    Array.isArray(cursor) ||
    Object.keys(cursor).sort().join(',') !== 'fileVersion,line,path,queryHash,version' ||
    cursor.version !== 1 ||
    !validRustRelativePath(cursor.path) ||
    new TextEncoder().encode(cursor.path).length > 4096 ||
    typeof cursor.queryHash !== 'string' ||
    !/^[a-f0-9]{64}$/.test(cursor.queryHash) ||
    !(cursor.line === null
      ? cursor.fileVersion === null
      : Number.isSafeInteger(cursor.line) &&
        cursor.line >= 1 &&
        cursor.line <= 1024 * 1024 &&
        typeof cursor.fileVersion === 'string' &&
        /^[a-f0-9]{64}$/.test(cursor.fileVersion))
  ) {
    throw new Error('ファイル検索の続きを確認できません。');
  }
  return { path: cursor.path, line: cursor.line };
}

function compareRustSearchPositions(left, right) {
  const path = compareFileNames(left.path, right.path);
  if (path) return path;
  if (left.line === right.line) return 0;
  if (left.line === null) return 1;
  if (right.line === null) return -1;
  return left.line - right.line;
}

async function searchRustFiles(append) {
  const scope = rustFileScope(),
    query = $('rust-file-search-query').value,
    mode = $('rust-file-search-mode').value;
  if (!scope) throw new Error('接続中の会話と作業場所を確認してください。');
  if (!query.trim() || new TextEncoder().encode(query).length > 256)
    throw new Error('検索語は 256 バイト以内で入力してください。');
  if (!['name', 'content'].includes(mode)) throw new Error('検索対象を確認してください。');
  if (rustFileSearchJob || (append && rustFileSearchCursor === null)) return;
  if (!append) clearRustFileSearch();
  const generation = rustFileSearchGeneration,
    after = append ? rustFileSearchCursor : null;
  const job = { id: crypto.randomUUID(), scope, controller: new AbortController() };
  rustFileSearchJob = job;
  const current = () =>
    rustFileSearchJob === job &&
    generation === rustFileSearchGeneration &&
    scope.current() &&
    $('rust-file-search-query').value === query &&
    $('rust-file-search-mode').value === mode;
  $('rust-file-search-cancel').hidden = false;
  $('rust-file-search-more').hidden = true;
  $('rust-file-search-status').textContent = '検索中…';
  try {
    const page = await api(
      '/api/files/search',
      { target: scope.target, workspaceId: scope.workspaceId, searchId: job.id, query, mode, after, limit: 50 },
      { signal: job.controller.signal }
    );
    if (!current()) return;
    if (
      !page ||
      !Array.isArray(page.results) ||
      page.results.length > 50 ||
      !Number.isSafeInteger(page.examinedFiles) ||
      page.examinedFiles < 0 ||
      !Number.isSafeInteger(page.skippedFiles) ||
      page.skippedFiles < 0 ||
      typeof page.incomplete !== 'boolean' ||
      !(page.nextAfter === null || typeof page.nextAfter === 'string')
    ) {
      throw new Error('ファイル検索の結果を確認できません。');
    }
    const afterPosition = after === null ? null : rustSearchPosition(after, mode);
    let previous = afterPosition;
    for (const result of page.results) {
      if (
        !result ||
        !validRustRelativePath(result.path) ||
        new TextEncoder().encode(result.path).length > 4096 ||
        (mode === 'name'
          ? result.line !== null || result.snippet !== null || result.fileVersion != null
          : !Number.isSafeInteger(result.line) ||
            result.line < 1 ||
            result.line > 1024 * 1024 ||
            typeof result.fileVersion !== 'string' ||
            !/^[a-f0-9]{64}$/.test(result.fileVersion) ||
            typeof result.snippet !== 'string' ||
            result.snippet.length > 600)
      ) {
        throw new Error('ファイル検索の順序または内容を確認できません。');
      }
      const position = { path: result.path, line: result.line };
      if (previous !== null && compareRustSearchPositions(previous, position) >= 0)
        throw new Error('ファイル検索の順序または内容を確認できません。');
      previous = position;
    }
    if (page.nextAfter !== null) {
      const nextPosition = rustSearchPosition(page.nextAfter, mode);
      if (
        (afterPosition !== null && compareRustSearchPositions(afterPosition, nextPosition) >= 0) ||
        (previous !== null && compareRustSearchPositions(previous, nextPosition) > 0)
      ) {
        throw new Error('ファイル検索の続きを確認できません。');
      }
    }
    const nodes = document.createDocumentFragment();
    for (const result of page.results) {
      const path = visiblePermissionText(result.path).replace(/\n/g, '\\n').replace(/\t/g, '\\t');
      const label = result.line === null ? path : `${path}:${result.line}\n${visiblePermissionText(result.snippet)}`;
      const button = el('button', 'untracked-file', label);
      button.type = 'button';
      button.addEventListener('click', () => {
        if (generation === rustFileSearchGeneration && scope.current())
          void readRustFile(
            scope,
            result.path,
            result.line === null
              ? null
              : {
                  line: result.line,
                  fileVersion: result.fileVersion,
                  current: () => generation === rustFileSearchGeneration && scope.current() && button.isConnected,
                  shouldFocus: () => document.activeElement === button
                }
          ).catch(showError);
      });
      nodes.append(button);
    }
    $('rust-file-search-results').append(nodes);
    rustFileSearchCursor = page.nextAfter;
    $('rust-file-search-more').hidden = page.nextAfter === null;
    rustFileSearchCount += page.results.length;
    rustFileSearchPartial ||= page.incomplete;
    rustFileSearchSkipped += page.skippedFiles;
    $('rust-file-search-status').textContent =
      `${rustFileSearchCount} 件を表示。${rustFileSearchPartial ? '上限や読み取れない場所があり、検索は一部のみです。' : ''}${rustFileSearchSkipped ? ` 各ページで延べ ${rustFileSearchSkipped} 件を確認できませんでした。` : ''}`;
  } catch (error) {
    if (!current() || error.name === 'AbortError') return;
    if (error.details?.kind === 'search_cursor_changed') rustFileSearchCursor = null;
    $('rust-file-search-status').textContent = `検索結果を取得できません: ${error.message}`;
    $('rust-file-search-more').hidden = rustFileSearchCursor === null;
    throw error;
  } finally {
    if (rustFileSearchJob === job) {
      rustFileSearchJob = null;
      $('rust-file-search-cancel').hidden = true;
    }
  }
}

async function loadRustDrafts(append) {
  const scope = rustFileScope();
  if (!scope) throw new Error('接続中の会話と作業場所を確認してください。');
  if (append && (rustDraftListBusy || rustDraftListCursor === null)) return;
  if (!append) {
    rustDraftListGeneration++;
    rustDraftListBusy = false;
    rustDraftListCursor = null;
    rustDraftListCount = 0;
    $('rust-drafts-list').replaceChildren();
  }
  const generation = rustDraftListGeneration,
    after = append ? rustDraftListCursor : null;
  const current = () => generation === rustDraftListGeneration && scope.current();
  rustDraftListBusy = true;
  $('rust-drafts-more').hidden = true;
  $('rust-drafts-status').textContent = '保存済み下書きを読み込み中…';
  try {
    const page = await api('/api/drafts/list', {
      target: scope.target,
      workspaceId: scope.workspaceId,
      after,
      limit: 100
    });
    if (!current()) return;
    if (
      !page ||
      !Array.isArray(page.entries) ||
      page.entries.length > 100 ||
      !(page.nextAfter === null || validRustRelativePath(page.nextAfter))
    )
      throw new Error('下書き一覧を確認できません。');
    let previous = after;
    for (const entry of page.entries) {
      if (
        !entry ||
        !validRustRelativePath(entry.path) ||
        new TextEncoder().encode(entry.path).length > 4096 ||
        !Number.isSafeInteger(entry.revision) ||
        entry.revision < 1 ||
        (previous !== null && compareFileNames(previous, entry.path) >= 0)
      )
        throw new Error('下書き一覧の順序または内容を確認できません。');
      previous = entry.path;
    }
    if (page.nextAfter !== null && (!page.entries.length || page.nextAfter !== previous))
      throw new Error('下書き一覧の続きを確認できません。');
    const nodes = document.createDocumentFragment();
    for (const entry of page.entries) {
      const button = el('button', 'untracked-file', entry.path);
      button.type = 'button';
      button.addEventListener('click', () => {
        if (current()) void readRustFile(scope, entry.path).catch(showError);
      });
      nodes.append(button);
    }
    $('rust-drafts-list').append(nodes);
    rustDraftListCursor = page.nextAfter;
    rustDraftListCount += page.entries.length;
    $('rust-drafts-more').hidden = page.nextAfter === null;
    $('rust-drafts-status').textContent =
      `${rustDraftListCount} 件を表示${page.nextAfter === null ? '。' : '（続きがあります）。'} 一覧は更新時点の内容です。`;
  } catch (error) {
    if (!current()) return;
    $('rust-drafts-status').textContent = `下書き一覧を取得できません: ${error.message}`;
    $('rust-drafts-more').hidden = rustDraftListCursor === null;
    throw error;
  } finally {
    if (current()) rustDraftListBusy = false;
  }
}

async function loadRustFiles(after = null) {
  if (after === null) invalidateRustFiles();
  const request = ++rustFilesGeneration,
    view = rustFilesView,
    directory = rustFileDirectory,
    scope = rustFileScope();
  $('rust-files-path').textContent = directory || '/';
  $('rust-files-parent').disabled = !directory || !scope;
  if (!scope) {
    $('rust-files-notice').textContent = previewSession
      ? '履歴を閲覧中はファイルを操作できません。'
      : '接続中の会話と作業場所を確認してください。';
    return;
  }
  const viewCurrent = () => view === rustFilesView && directory === rustFileDirectory && scope.current();
  const current = () => request === rustFilesGeneration && viewCurrent();
  $('rust-files-notice').textContent = 'ファイル一覧を読み込み中…';
  let page;
  try {
    page = await api('/api/files/list', {
      target: scope.target,
      workspaceId: scope.workspaceId,
      path: directory,
      after,
      limit: 100
    });
  } catch (error) {
    if (!current()) return;
    $('rust-files-notice').textContent = `一覧を取得できません: ${error.message}`;
    throw error;
  }
  if (!current()) return;
  try {
    if (
      !page ||
      !Array.isArray(page.entries) ||
      page.entries.length > 100 ||
      !Number.isSafeInteger(page.unsupportedNames) ||
      page.unsupportedNames < 0 ||
      !(page.nextAfter === null || typeof page.nextAfter === 'string')
    )
      throw new Error('ファイル一覧を確認できません。');
    let previous = after;
    for (const entry of page.entries) {
      if (
        !entry ||
        typeof entry.name !== 'string' ||
        !entry.name ||
        entry.name === '.' ||
        entry.name === '..' ||
        /[\/\0]/.test(entry.name) ||
        !['file', 'directory', 'link', 'unsupported', 'unavailable'].includes(entry.kind) ||
        (previous !== null && compareFileNames(previous, entry.name) >= 0)
      )
        throw new Error('ファイル一覧の順序または名前を確認できません。');
      previous = entry.name;
    }
    if (page.nextAfter !== null && (!page.entries.length || page.nextAfter !== previous))
      throw new Error('ファイル一覧の続きを確認できません。');
  } catch (error) {
    $('rust-files-notice').textContent = error.message;
    throw error;
  }
  $('rust-files-list').querySelector('[data-more]')?.remove();
  for (const entry of page.entries) {
    const button = el(
      'button',
      'untracked-file',
      `${entry.kind === 'directory' ? '▸ ' : entry.kind === 'file' ? '' : '— '}${entry.name}`
    );
    button.type = 'button';
    button.disabled = !['file', 'directory'].includes(entry.kind);
    const path = directory ? `${directory}/${entry.name}` : entry.name;
    button.addEventListener('click', () => {
      if (!viewCurrent()) return;
      if (entry.kind === 'directory') {
        rustFileDirectory = path;
        void loadRustFiles().catch(showError);
      } else void readRustFile(scope, path).catch(showError);
    });
    $('rust-files-list').append(button);
  }
  if (page.nextAfter !== null) {
    const more = el('button', 'subtle', 'さらに表示');
    more.type = 'button';
    more.dataset.more = 'true';
    more.addEventListener('click', () => {
      if (!viewCurrent() || more.disabled) return;
      more.disabled = true;
      void loadRustFiles(page.nextAfter).catch((error) => {
        if (more.isConnected) more.disabled = false;
        showError(error);
      });
    });
    $('rust-files-list').append(more);
  }
  $('rust-files-notice').textContent = page.unsupportedNames
    ? `表示できないファイル名: ${page.unsupportedNames} 件`
    : '';
}

async function readRustFile(scope, path, searchLocation = null) {
  const request = ++rustFileReadGeneration,
    directory = rustFileDirectory;
  const current = () =>
    request === rustFileReadGeneration &&
    directory === rustFileDirectory &&
    scope.current() &&
    (!searchLocation || searchLocation.current());
  hideRustEditor();
  $('rust-file-title').textContent = `${path} を読み込み中…`;
  $('rust-file-content').hidden = true;
  $('rust-file-content').textContent = '';
  const key = `acp-local-ide-existing-file:${JSON.stringify([scope.profileId, scope.rowId, scope.target.sessionId, scope.workspaceId, path])}`;
  const body = { target: scope.target, workspaceId: scope.workspaceId, path };
  let file, saved;
  try {
    const pending = [rustEditorWrites.get(key), rustEditorOperations.get(key)].filter(Boolean);
    if (pending.length) await Promise.allSettled(pending);
    if (!current()) return;
    const [fileResult, draftResult] = await Promise.allSettled([
      api('/api/files/read', body),
      api('/api/drafts/read', body)
    ]);
    if (!current()) return;
    if (fileResult.status === 'rejected') {
      showUnavailableRustFile(scope, path, key, fileResult.reason, draftResult);
      return;
    }
    if (draftResult.status === 'rejected') throw draftResult.reason;
    file = fileResult.value;
    saved = draftResult.value;
  } catch (error) {
    if (!current()) return;
    $('rust-file-title').textContent = `${path} を読み取れません: ${error.message}`;
    throw error;
  }
  if (!current()) return;
  let draft;
  try {
    validateRustFile(file);
    draft = validateRustFileDraft(saved?.draft, scope, path);
  } catch (error) {
    $('rust-file-title').textContent = `${path} を確認できません: ${error.message}`;
    throw error;
  }
  $('rust-file-title').textContent = path;
  $('rust-file-content').textContent = file.text;
  $('rust-file-content').hidden = false;
  const mixedLineEndings = file.text.includes('\r') && /[\r\n]/.test(file.text.replaceAll('\r\n', ''));
  const originalText = file.text.replaceAll('\r\n', '\n');
  const item = {
    scope,
    path,
    key,
    body,
    text: draft?.text ?? originalText,
    persistedText: draft?.text ?? originalText,
    baseVersion: draft ? draft.baseVersion : file.version,
    revision: draft?.revision ?? null,
    blocked: false,
    busy: false,
    recovery: null,
    reviewed: null,
    backupFailed: false,
    writing: null
  };
  let backup = null;
  try {
    const raw = sessionStorage.getItem(key);
    if (raw !== null) {
      const value = JSON.parse(raw);
      if (!validRustFileBackup(value)) throw new Error('invalid backup');
      backup = value;
    }
  } catch {
    item.blocked = true;
    item.recovery = { invalid: true };
  }
  const memory = rustEditorMemory.get(key);
  if (memory) backup = { text: memory.text, baseVersion: memory.baseVersion, revision: memory.revision };
  if (backup && (backup.text !== item.text || backup.baseVersion !== item.baseVersion)) {
    item.recovery = backup;
    item.blocked = true;
  }
  if (mixedLineEndings || item.text.includes('\r') || backup?.text.includes('\r')) {
    $('rust-file-title').textContent = `${path} — 混在した改行コードを安全に編集できないため閲覧専用です。`;
    if (searchLocation) $('rust-file-title').textContent += ' 検索結果の行へは移動していません。';
    return;
  }
  rustEditor = item;
  $('rust-file-content').hidden = true;
  $('rust-file-editor').hidden = false;
  $('rust-file-text').value = item.recovery && !item.recovery.invalid ? item.recovery.text : item.text;
  if (draft && draft.baseVersion !== file.version) showRustDiskReview(item, file);
  renderRustEditor(
    item,
    item.recovery
      ? 'このタブに未保存内容があります。復元前に保存済み下書きを確認してください。'
      : item.reviewed
        ? 'ディスク版が下書きの基準から変わっています。内容を確認してください。'
        : '下書き'
  );
  if (searchLocation && current()) {
    const position = searchLineOffset({
      diskText: file.text,
      displayedText: $('rust-file-text').value,
      actualVersion: file.version,
      expectedVersion: searchLocation.fileVersion,
      line: searchLocation.line
    });
    if (position.status === 'ready' && !item.blocked && !item.reviewed) {
      positionSearchLine($('rust-file-text'), searchLocation.line, position.offset, searchLocation.shouldFocus());
      $('rust-file-status').textContent = `検索結果の ${searchLocation.line} 行目にカーソルを移しました。`;
    } else {
      $('rust-file-status').textContent +=
        position.status === 'changed'
          ? ' 検索後にファイルが変わったため行へ移動していません。再検索してください。'
          : ' 検索結果は保存済みファイルの行です。下書きの確認が必要なため行へ移動していません。';
    }
  }
}

async function rustFileState(body) {
  const result = await api('/api/files/state', body);
  if (!result || !['missing', 'regular', 'unsupported'].includes(result.state)) {
    throw new Error('作成先の状態を確認できません。');
  }
  return result.state;
}

async function createRustFileDraft(scope, path) {
  const request = ++rustFileReadGeneration,
    directory = rustFileDirectory;
  const current = () => request === rustFileReadGeneration && directory === rustFileDirectory && scope.current();
  hideRustEditor();
  $('rust-file-title').textContent = `${path} の作成先を確認中…`;
  $('rust-file-content').hidden = true;
  $('rust-file-content').textContent = '';
  const key = `acp-local-ide-existing-file:${JSON.stringify([scope.profileId, scope.rowId, scope.target.sessionId, scope.workspaceId, path])}`;
  const body = { target: scope.target, workspaceId: scope.workspaceId, path };
  const pending = [rustEditorWrites.get(key), rustEditorOperations.get(key)].filter(Boolean);
  if (pending.length) await Promise.allSettled(pending);
  if (!current()) return;
  let state, draft;
  try {
    const [fileState, saved] = await Promise.all([rustFileState(body), api('/api/drafts/read', body)]);
    if (!current()) return;
    state = fileState;
    draft = validateRustFileDraft(saved?.draft, scope, path);
    if (state !== 'missing') throw new Error('同じ名前のファイルまたは項目が既に存在します。上書きしません。');
    if (draft && draft.baseVersion !== null)
      throw new Error('既存ファイルを基準にした下書きがあります。パスで確認してください。');
  } catch (error) {
    if (!current()) return;
    $('rust-file-title').textContent = `${path} を新規作成できません: ${error.message}`;
    throw error;
  }
  const item = {
    scope,
    path,
    key,
    body,
    text: draft?.text ?? '',
    persistedText: draft?.text ?? null,
    baseVersion: null,
    revision: draft?.revision ?? null,
    blocked: false,
    busy: false,
    recovery: null,
    reviewed: null,
    backupFailed: false,
    writing: null
  };
  let backup = null;
  try {
    const raw = sessionStorage.getItem(key);
    if (raw !== null) {
      backup = JSON.parse(raw);
      if (!validRustFileBackup(backup)) throw new Error('invalid backup');
    }
  } catch {
    item.blocked = true;
    item.recovery = { invalid: true };
  }
  const memory = rustEditorMemory.get(key);
  if (memory) backup = { text: memory.text, baseVersion: memory.baseVersion, revision: memory.revision };
  if (backup && (backup.text !== item.text || backup.baseVersion !== item.baseVersion)) {
    item.recovery = backup;
    item.blocked = true;
  }
  if (item.text.includes('\r') || backup?.text.includes('\r')) {
    $('rust-file-title').textContent = `${path} — 改行コードを安全に編集できません。パスで下書きを確認してください。`;
    return;
  }
  rustEditor = item;
  $('rust-file-title').textContent = `${path} — 新規ファイル`;
  $('rust-file-editor').hidden = false;
  $('rust-file-text').value = item.recovery && !item.recovery.invalid ? item.recovery.text : item.text;
  renderRustEditor(
    item,
    item.recovery ? 'このタブに未保存内容があります。復元前に保存済み下書きを確認してください。' : '下書き'
  );
  if (!draft && !item.blocked) {
    item.busy = true;
    renderRustEditor(item);
    try {
      backupRustEditor(item);
      await flushRustEditor(item);
    } finally {
      item.busy = false;
      renderRustEditor(item);
    }
  }
}

function showUnavailableRustFile(scope, path, key, error, draftResult) {
  $('rust-file-title').textContent = `${path} を読み取れません: ${error.message}。下書きは閲覧とコピーのみ可能です。`;
  const sections = [];
  if (draftResult.status === 'rejected') {
    sections.push(`保存済み下書きを取得できません: ${draftResult.reason.message}`);
  } else {
    try {
      const draft = validateRustFileDraft(draftResult.value?.draft, scope, path);
      sections.push(draft ? `保存済み下書き:\n${draft.text}` : '保存済み下書きはありません。');
    } catch (draftError) {
      sections.push(`保存済み下書きを確認できません: ${draftError.message}`);
    }
  }
  try {
    const raw = sessionStorage.getItem(key);
    if (raw !== null) {
      const backup = JSON.parse(raw);
      if (!validRustFileBackup(backup)) throw new Error('形式が不正です');
      sections.push(`このタブの一時コピー:\n${backup.text}`);
    }
  } catch (backupError) {
    sections.push(`このタブの一時コピーを確認できません: ${backupError.message}。コピーは削除していません。`);
  }
  const memory = rustEditorMemory.get(key);
  if (memory) sections.push(`このタブのメモリー内の内容:\n${memory.text}`);
  $('rust-file-content').textContent = sections.join('\n\n');
  $('rust-file-content').hidden = false;
}

function validateRustFile(file) {
  if (
    !file ||
    typeof file.text !== 'string' ||
    !/^[a-f0-9]{64}$/.test(file.version) ||
    !Number.isSafeInteger(file.bytes) ||
    file.bytes < 0 ||
    typeof file.hasBom !== 'boolean' ||
    typeof file.executable !== 'boolean'
  ) {
    throw new Error('ファイルの内容を確認できません。');
  }
  return file;
}

function validateRustFileDraft(draft, scope, path) {
  if (draft === null) return null;
  if (
    !draft ||
    draft.sessionId !== scope.rowId ||
    draft.workspaceId !== scope.workspaceId ||
    draft.relativePath !== path ||
    typeof draft.text !== 'string' ||
    !(draft.baseVersion === null || /^[a-f0-9]{64}$/.test(draft.baseVersion)) ||
    !Number.isSafeInteger(draft.revision) ||
    draft.revision < 1
  )
    throw new Error('保存済み下書きを確認できません。');
  return draft;
}

function validRustFileBackup(value) {
  return (
    !!value &&
    typeof value.text === 'string' &&
    (value.baseVersion === null || /^[a-f0-9]{64}$/.test(value.baseVersion)) &&
    (value.revision === null || (Number.isSafeInteger(value.revision) && value.revision > 0))
  );
}

function rustEditorCurrent(item) {
  return rustEditor === item && item.scope.current();
}
function renderRustEditor(item, message) {
  if (!rustEditorCurrent(item)) return;
  if (message !== undefined) $('rust-file-status').textContent = message;
  $('rust-file-text').readOnly = item.blocked || item.busy;
  $('rust-file-save').disabled = item.blocked || item.busy || !!item.reviewed;
  $('rust-file-review').disabled = item.busy;
  $('rust-file-rebase').hidden = !item.reviewed;
  $('rust-file-rebase').disabled = item.blocked || item.busy;
  $('rust-file-recover').hidden = !item.recovery;
  $('rust-file-recover').disabled = item.busy;
  $('rust-file-recover').textContent = item.recovery?.invalid
    ? '読めないタブの一時コピーを破棄'
    : item.recoveryReviewed
      ? '確認してタブの内容を復元'
      : 'タブの内容の復元を確認';
  $('rust-file-delete').disabled = item.blocked || item.busy;
}

function backupRustEditor(item) {
  rustEditorMemory.set(item.key, item);
  try {
    sessionStorage.setItem(
      item.key,
      JSON.stringify({ text: item.text, revision: item.revision, baseVersion: item.baseVersion })
    );
    item.backupFailed = false;
  } catch {
    item.backupFailed = true;
    item.blocked = true;
    item.recovery = { text: item.text, revision: item.revision, baseVersion: item.baseVersion };
    renderRustEditor(item, 'タブの一時保存に失敗しました。内容はこの画面に残っています。コピーして保護してください。');
    throw new Error('ファイル下書きのタブ内保存に失敗しました。');
  }
}

function rustFileEdited() {
  const item = rustEditor;
  if (!item || item.blocked || item.busy || !rustEditorCurrent(item)) return;
  item.text = $('rust-file-text').value;
  try {
    backupRustEditor(item);
  } catch (error) {
    showError(error);
    return;
  }
  renderRustEditor(item, '未保存の変更があります。下書きを保存します…');
  clearTimeout(rustEditorTimer);
  rustEditorTimer = setTimeout(() => {
    void flushRustEditor(item).catch(showError);
  }, 400);
}

async function flushRustEditor(item) {
  clearTimeout(rustEditorTimer);
  rustEditorTimer = null;
  if (!rustEditorCurrent(item) || item.blocked) throw new Error('下書きの対象または復元状態を確認してください。');
  if (item.writing) {
    await item.writing;
    return flushRustEditor(item);
  }
  if (item.persistedText === item.text) {
    try {
      sessionStorage.removeItem(item.key);
      rustEditorMemory.delete(item.key);
      item.backupFailed = false;
    } catch {
      item.backupFailed = true;
      throw new Error('タブ内の一時コピーを消せませんでした。');
    }
    return;
  }
  const text = item.text,
    revision = item.revision,
    baseVersion = item.baseVersion;
  const operation = (async () => {
    try {
      const result = validateRustFileDraft(
        await api('/api/drafts/write', { ...item.body, text, baseVersion, expectedRevision: revision }),
        item.scope,
        item.path
      );
      if (
        !result ||
        result.text !== text ||
        result.baseVersion !== baseVersion ||
        result.revision !== (revision ?? 0) + 1
      )
        throw new Error('下書きの保存結果を確認できません。');
      item.revision = result.revision;
      item.persistedText = text;
      let cleanupFailed = false;
      if (item.text === text) {
        try {
          sessionStorage.removeItem(item.key);
          rustEditorMemory.delete(item.key);
          item.backupFailed = false;
        } catch {
          item.backupFailed = true;
          cleanupFailed = true;
        }
      } else backupRustEditor(item);
      renderRustEditor(
        item,
        cleanupFailed
          ? '下書きは保存されましたが、タブ内の一時コピーを消せませんでした。'
          : item.text === text
            ? '下書きを保存しました。'
            : '新しい変更を保存します…'
      );
    } catch (error) {
      item.blocked = true;
      item.recovery = { text: item.text, baseVersion: item.baseVersion, revision: item.revision };
      rustEditorMemory.set(item.key, item);
      renderRustEditor(item, '下書きの競合または保存結果が未確認です。タブの内容を保持し、復元前に確認してください。');
      throw error;
    }
  })();
  item.writing = operation;
  rustEditorWrites.set(item.key, operation);
  try {
    await operation;
  } finally {
    item.writing = null;
    if (rustEditorWrites.get(item.key) === operation) rustEditorWrites.delete(item.key);
  }
  if (rustEditorCurrent(item) && item.text !== item.persistedText) await flushRustEditor(item);
}

function showRustDiskReview(item, file) {
  item.reviewed = { version: file.version, text: file.text };
  if (!rustEditorCurrent(item)) return;
  $('rust-file-disk').textContent = file.text;
  $('rust-file-disk').hidden = false;
  renderRustEditor(item, 'ディスク版を表示しています。下書きと異なる場合は確認してから適用してください。');
}

async function reviewRustFile() {
  const item = rustEditor;
  if (!item || item.busy || !rustEditorCurrent(item)) return;
  item.busy = true;
  renderRustEditor(item);
  try {
    if (item.baseVersion === null && (await rustFileState(item.body)) === 'missing') {
      if (!rustEditorCurrent(item)) return;
      item.reviewed = null;
      $('rust-file-disk').hidden = true;
      renderRustEditor(item, 'ファイルはまだ存在しません。');
      return;
    }
    const file = validateRustFile(await api('/api/files/read', item.body));
    if (rustEditorCurrent(item)) showRustDiskReview(item, file);
  } finally {
    item.busy = false;
    renderRustEditor(item);
  }
}

async function rebaseRustFile() {
  const item = rustEditor,
    reviewed = item?.reviewed;
  if (!item || !reviewed || item.blocked || item.busy || !rustEditorCurrent(item)) return;
  if (!confirm('表示したディスク版に現在の下書き全体を適用する準備をします。ファイルへの保存は別操作です。続けますか?'))
    return;
  if (!rustEditorCurrent(item) || item.reviewed !== reviewed) return;
  item.busy = true;
  renderRustEditor(item);
  try {
    await flushRustEditor(item);
    if (!rustEditorCurrent(item)) return;
    const file = validateRustFile(await api('/api/files/read', item.body));
    if (!rustEditorCurrent(item)) return;
    if (file.version !== reviewed.version) {
      showRustDiskReview(item, file);
      throw new Error('確認後にディスク版が変更されました。もう一度確認してください。');
    }
    backupRustEditor(item);
    const revision = item.revision,
      text = item.text;
    let result;
    try {
      result = validateRustFileDraft(
        await api('/api/drafts/write', { ...item.body, text, baseVersion: file.version, expectedRevision: revision }),
        item.scope,
        item.path
      );
      if (
        !result ||
        result.text !== text ||
        result.baseVersion !== file.version ||
        result.revision !== (revision ?? 0) + 1
      )
        throw new Error('下書きの更新結果を確認できません。');
    } catch (error) {
      item.blocked = true;
      item.recovery = { text, baseVersion: item.baseVersion, revision };
      renderRustEditor(item, '下書きの更新結果は未確認です。保存済み下書きを確認してください。');
      throw error;
    }
    if (!rustEditorCurrent(item)) return;
    item.revision = result.revision;
    item.baseVersion = result.baseVersion;
    item.persistedText = text;
    try {
      sessionStorage.removeItem(item.key);
      rustEditorMemory.delete(item.key);
    } catch {
      item.backupFailed = true;
      throw new Error('下書きは更新されましたが、タブ内の一時コピーを消せませんでした。');
    }
    item.reviewed = null;
    if (rustEditorCurrent(item)) {
      $('rust-file-disk').hidden = true;
      $('rust-file-disk').textContent = '';
      renderRustEditor(
        item,
        '確認したディスク版に下書きを適用する準備ができました。ファイルはまだ変更されていません。'
      );
    }
  } finally {
    item.busy = false;
    renderRustEditor(item);
  }
}

async function saveRustFile() {
  const item = rustEditor;
  if (!item || item.blocked || item.busy || item.reviewed || !rustEditorCurrent(item)) return;
  item.busy = true;
  renderRustEditor(item);
  try {
    await flushRustEditor(item);
    if (!rustEditorCurrent(item)) return;
    if (item.revision === null) {
      renderRustEditor(item, '保存する変更はありません。');
      return;
    }
    const text = item.text,
      revision = item.revision;
    backupRustEditor(item);
    let file;
    try {
      file = validateRustFile(await api('/api/files/save', { ...item.body, revision }));
    } catch (error) {
      item.blocked = true;
      item.recovery = { text, baseVersion: item.baseVersion, revision };
      renderRustEditor(
        item,
        'ファイルへの保存結果は未確認です。自動再試行せず、ディスク版と下書きを確認してください。'
      );
      throw error;
    }
    if (!rustEditorCurrent(item)) return;
    const expected = text.replaceAll('\r\n', '\n');
    const actual = file.text.replaceAll('\r\n', '\n');
    if (actual !== expected && !(file.hasBom && actual === `\uFEFF${expected}`)) {
      item.blocked = true;
      item.recovery = { text, baseVersion: item.baseVersion, revision };
      showRustDiskReview(item, file);
      throw new Error('保存後のファイル内容が下書きと一致しません。ディスク版を確認してください。');
    }
    let draft;
    try {
      draft = validateRustFileDraft(
        await api('/api/drafts/write', { ...item.body, text, baseVersion: file.version, expectedRevision: revision }),
        item.scope,
        item.path
      );
      if (!draft || draft.text !== text || draft.baseVersion !== file.version || draft.revision !== revision + 1)
        throw new Error('保存後の下書き状態を確認できません。');
    } catch (error) {
      item.blocked = true;
      item.recovery = { text, baseVersion: item.baseVersion, revision };
      renderRustEditor(item, 'ファイルは保存されましたが、下書きの更新結果は未確認です。両方を確認してください。');
      throw error;
    }
    if (!rustEditorCurrent(item)) return;
    item.revision = draft.revision;
    item.baseVersion = file.version;
    item.persistedText = text;
    try {
      sessionStorage.removeItem(item.key);
      rustEditorMemory.delete(item.key);
    } catch {
      item.backupFailed = true;
      throw new Error('ファイルは保存されましたが、タブ内の一時コピーを消せませんでした。');
    }
    renderRustEditor(item, 'ファイルを保存しました。下書きも保持しています。');
  } finally {
    item.busy = false;
    renderRustEditor(item);
  }
}

async function recoverRustFile() {
  const item = rustEditor,
    recovery = item?.recovery;
  if (!item || !recovery || item.busy || !rustEditorCurrent(item)) return;
  if (recovery.invalid) {
    if (!confirm('読み取れないこのタブの一時コピーを破棄しますか? 保存済みの下書きとファイルは残ります。')) return;
    if (!rustEditorCurrent(item) || item.recovery !== recovery) return;
    try {
      sessionStorage.removeItem(item.key);
    } catch {
      throw new Error('タブ内の一時コピーを破棄できません。');
    }
    const memory = rustEditorMemory.get(item.key);
    item.recovery = memory ? { text: memory.text, baseVersion: memory.baseVersion, revision: memory.revision } : null;
    item.blocked = !!item.recovery;
    renderRustEditor(
      item,
      item.recovery ? 'メモリー内の内容を復元する前に確認してください。' : 'タブの一時コピーを破棄しました。'
    );
    return;
  }
  item.busy = true;
  renderRustEditor(item);
  try {
    const latest = validateRustFileDraft((await api('/api/drafts/read', item.body))?.draft, item.scope, item.path);
    if (!rustEditorCurrent(item) || item.recovery !== recovery) return;
    if (!item.recoveryReviewed) {
      item.recoveryReviewed = latest ?? { missing: true };
      $('rust-file-disk').textContent = latest ? `保存済み下書き:\n${latest.text}` : '保存済み下書きはありません。';
      $('rust-file-disk').hidden = false;
      renderRustEditor(item, '保存済み下書きを表示しました。置き換える内容を確認してから復元してください。');
      return;
    }
    const reviewed = item.recoveryReviewed;
    const same = latest
      ? !reviewed.missing &&
        latest.revision === reviewed.revision &&
        latest.text === reviewed.text &&
        latest.baseVersion === reviewed.baseVersion
      : !!reviewed.missing;
    if (!same) {
      item.recoveryReviewed = null;
      throw new Error('保存済み下書きが変更されました。もう一度確認してください。');
    }
    if (!confirm('表示した保存済み下書きをこのタブの内容で置き換えますか? ファイルは変更しません。')) return;
    if (!rustEditorCurrent(item) || item.recovery !== recovery) return;
    item.text = recovery.text;
    item.baseVersion = recovery.baseVersion;
    item.revision = latest?.revision ?? null;
    item.persistedText = latest && latest.baseVersion === recovery.baseVersion ? latest.text : null;
    item.blocked = false;
    item.recovery = null;
    item.recoveryReviewed = null;
    $('rust-file-text').value = item.text;
    backupRustEditor(item);
    await flushRustEditor(item);
    if (!rustEditorCurrent(item)) return;
    if (item.baseVersion === null && (await rustFileState(item.body)) === 'missing') {
      if (!rustEditorCurrent(item)) return;
      item.reviewed = null;
      $('rust-file-disk').hidden = true;
      renderRustEditor(item, 'タブの内容を新規ファイルの下書きに復元しました。');
      return;
    }
    const file = validateRustFile(await api('/api/files/read', item.body));
    if (!rustEditorCurrent(item)) return;
    if (file.version !== item.baseVersion) showRustDiskReview(item, file);
    else {
      item.reviewed = null;
      $('rust-file-disk').hidden = true;
      renderRustEditor(item, 'タブの内容を下書きに復元しました。');
    }
  } finally {
    item.busy = false;
    renderRustEditor(item);
  }
}

async function deleteRustFileDraft() {
  const item = rustEditor;
  if (!item || item.blocked || item.busy || !rustEditorCurrent(item)) return;
  item.busy = true;
  renderRustEditor(item);
  try {
    await flushRustEditor(item);
    if (!rustEditorCurrent(item)) return;
    if (item.revision === null) {
      renderRustEditor(item, '保存済み下書きはありません。');
      return;
    }
    const revision = item.revision;
    if (
      !confirm(
        `「${item.path}」のアプリ内下書きとこのタブの一時コピーを削除します。保存済みファイルやバックアップは残り、完全消去は保証されません。続けますか?`
      )
    )
      return;
    if (!rustEditorCurrent(item) || item.revision !== revision) return;
    let result;
    try {
      result = await api('/api/drafts/delete', { ...item.body, revision });
    } catch (error) {
      item.blocked = true;
      renderRustEditor(item, '下書きの削除結果は未確認です。自動再試行せず確認してください。');
      throw error;
    }
    if (!result || result.deleted !== true) {
      item.blocked = true;
      throw new Error('下書きの削除結果を確認できません。');
    }
    if (!rustEditorCurrent(item)) return;
    try {
      sessionStorage.removeItem(item.key);
      rustEditorMemory.delete(item.key);
    } catch {
      throw new Error('下書きは削除されましたが、タブ内の一時コピーを消せませんでした。');
    }
    if (rustEditorCurrent(item)) {
      hideRustEditor();
      $('rust-file-title').textContent = `${item.path} — 下書きを削除しました。再度開くとファイルを読み込みます。`;
    }
  } finally {
    item.busy = false;
    renderRustEditor(item);
  }
}

async function loadDiff() {
  invalidateDiff();
  if (!S.active || previewSession) {
    $('diff-note').textContent = previewSession ? '\u5c65\u6b74\u3092\u95b2\u89a7\u4e2d' : T.noSession;
    return;
  }
  return loadRustDiff();
}

async function loadRustDiff() {
  const request = diffRequest,
    target = rustActiveTarget(S.active),
    identity = sessionIdentity(S.active);
  const cwd = S.active.cwd,
    workspace = rustWorkspaces.find((row) => row.path === cwd);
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
  const current = () =>
    request === diffRequest &&
    !signal.aborted &&
    !previewSession &&
    sessionIdentity(S.active) === identity &&
    S.active?.epoch === target.epoch &&
    S.active?.cwd === cwd &&
    rustWorkspaces.some((row) => row.id === workspace.id && row.path === cwd) &&
    $('diff-scope').value === scope &&
    (scope !== 'branch' || $('diff-base').value === base);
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
      const kind = line.startsWith('@@') ? 'hunk' : line.startsWith('+') ? 'add' : line.startsWith('-') ? 'remove' : '';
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
  if (!list.files.length && !list.incomplete) notes.unshift(T.noChanges);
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

function openManage(selected) {
  const identity = sessionIdentity(selected);
  const row = findSessionForReference(S.sessions, selected);
  if (!row || row.deleted || sessionIdentity(row) !== identity)
    throw new Error('会話の管理対象が変わりました。もう一度選択してください。');
  if (!row.labelsValid || row.labelsRevision === null) throw new Error('保存された管理情報を確認できません。');
  rustManageEdit = {
    identity,
    rowId: row.rowId,
    agentProfileId: row.agentProfileId,
    agentSessionId: row.sessionId,
    revision: row.labelsRevision,
    alias: row.alias ?? '',
    archived: row.archived,
    saving: false
  };
  $('session-alias').value = row.alias ?? '';
  $('session-identity').textContent = `${row.sessionId}\n${row.cwd}\n${(row.branches ?? []).join(', ')}`;
  $('archive-session').textContent = row.archived ? T.unarchive : T.archive;
  $('session-alias').disabled = false;
  $('manage-form').querySelector('[type="submit"]').disabled = false;
  $('archive-session').disabled = false;
  $('delete-session').disabled = true;
  if (!$('rust-agent-delete-status')) {
    const notice = el('p', 'muted');
    notice.id = 'rust-agent-delete-status';
    const review = el('button', 'subtle', '削除結果の確認を記録');
    review.id = 'rust-agent-delete-review';
    review.type = 'button';
    const localDelete = el('button', 'danger', 'アプリ内の会話データを削除');
    localDelete.id = 'rust-local-delete';
    localDelete.type = 'button';
    review.addEventListener('click', guard(reviewRustAgentDeletion));
    localDelete.addEventListener('click', guard(deleteRustLocalSession));
    $('manage-form').querySelector('.management-actions').append(localDelete);
    $('manage-form').querySelector('.management-actions').after(notice, review);
  }
  openDialog('manage-dialog');
  updateRustManageDelete();
}

function rustManagedRow(edit) {
  if (!edit || !$('manage-dialog').open || rustManageEdit !== edit) return null;
  return (
    S.sessions.find(
      (row) =>
        row.rowId === edit.rowId &&
        row.agentProfileId === edit.agentProfileId &&
        row.sessionId === edit.agentSessionId &&
        sessionIdentity(row) === edit.identity
    ) ?? null
  );
}

function updateRustManageDelete() {
  const edit = rustManageEdit,
    row = rustManagedRow(edit),
    deletion = row?.agentDeletion;
  $('manage-saved-replays').disabled = !online || !row || !rustSavedHistoryCurrent(row);
  const capability = S.capabilities?.sessionCapabilities?.delete;
  const supported = capability !== null && typeof capability === 'object' && !Array.isArray(capability);
  const eligible =
    row &&
    row.labelsValid &&
    deletion !== undefined &&
    online &&
    S.connected &&
    S.phase === 'idle' &&
    supported &&
    row.rowId !== S.active?.rowId &&
    row.agentProfileId === S.active?.agentProfileId &&
    typeof row.cwd === 'string' &&
    row.cwd &&
    row.cwd === S.active?.cwd;
  $('delete-session').disabled =
    !eligible ||
    edit?.saving ||
    edit?.deleteUncertain ||
    (deletion !== null && deletion?.status !== 'reviewed_unknown');
  $('rust-local-delete').disabled =
    !row ||
    !online ||
    edit?.saving ||
    row.rowId === S.active?.rowId ||
    !['idle', 'offline'].includes(S.phase) ||
    edit?.localDeleteUncertain;
  const review = $('rust-agent-delete-review');
  review.hidden = !['pending', 'unknown'].includes(deletion?.status);
  review.disabled = !online || !row || edit?.saving || !['idle', 'offline'].includes(S.phase);
  $('rust-agent-delete-status').textContent =
    !row || !row.labelsValid || deletion === undefined
      ? '会話または削除履歴を確認できません。閉じて一覧を確認してください。'
      : edit?.deleteUncertain
        ? '削除結果を確認できません。自動再試行せず、閉じて最新の一覧を確認してください。'
        : deletion?.status === 'removed_from_list'
          ? 'エージェントは一覧からの削除に成功したと応答しました。保存データの消去範囲は不明です。'
          : deletion?.status === 'reviewed_unknown'
            ? '以前の削除結果は不明のままです。確認した記録があり、必要なら改めて削除を依頼できます。'
            : deletion
              ? '以前の削除結果は未確認です。自動再試行せず、エージェント側の一覧を確認してください。'
              : !supported
                ? '現在のエージェントは会話削除への対応を通知していません。'
                : '同じ作業場所で開いていない会話を対象にできます。アプリ内の履歴は残ります。';
}

function setRustManageBusy(edit, busy) {
  edit.saving = busy;
  if (rustManageEdit !== edit) return;
  for (const control of [$('session-alias'), $('archive-session'), $('manage-form').querySelector('[type="submit"]')])
    control.disabled = busy;
  updateRustManageDelete();
}

async function refreshRustManageLists() {
  const credential = token;
  await refreshRustLists(credential, () => online && token === credential);
}

async function deleteRustAgentSession() {
  const edit = rustManageEdit,
    row = rustManagedRow(edit),
    active = S.active,
    generation = rustActiveGeneration;
  if (!row || edit.saving || $('delete-session').disabled) return;
  const target = rustActiveTarget(active);
  if (
    !confirm(
      `エージェント側の会話: ${row.alias || row.title || row.sessionId}\n会話 ID: ${row.sessionId}\n作業場所: ${row.cwd}\n\nエージェントにこの会話を一覧から削除するよう依頼します。非表示または実データの削除になる場合があり、元に戻せない可能性があります。アプリ内の履歴や添付は残ります。GitHub やバックアップ上の保存状態は確認できません。実行しますか？`
    )
  )
    return;
  if (generation !== rustActiveGeneration || rustManagedRow(edit) !== row || $('delete-session').disabled) {
    throw new Error('会話または削除対象が変わったため中止しました。');
  }
  setRustManageBusy(edit, true);
  try {
    const result = await api('/api/agent/sessions/delete', {
      target,
      session: {
        rowId: row.rowId,
        agentProfileId: row.agentProfileId,
        agentSessionId: row.sessionId,
        confirmSessionId: row.sessionId
      }
    });
    if (result?.removedFromAgentList !== true || result?.localDataDeleted !== false)
      throw new Error('削除結果を確認できません。');
    edit.deleteUncertain = true;
    await refreshRustManageLists();
    const updated = rustManagedRow(edit);
    if (updated?.agentDeletion?.status === 'removed_from_list') edit.deleteUncertain = false;
    toast('エージェントは一覧からの削除に成功したと応答しました。アプリ内の記録は残っています。');
  } catch (error) {
    edit.deleteUncertain = true;
    try {
      await refreshRustManageLists();
    } catch (refreshError) {
      throw new Error(`削除結果を確認できません。一覧も取得できません: ${refreshError.message}`);
    }
    throw new Error(`削除結果を確認してください。自動再試行しません: ${error.message}`);
  } finally {
    setRustManageBusy(edit, false);
  }
}

async function reviewRustAgentDeletion() {
  const edit = rustManageEdit,
    row = rustManagedRow(edit),
    attempt = row?.agentDeletion;
  if (
    !row ||
    edit.saving ||
    $('rust-agent-delete-review').disabled ||
    !['pending', 'unknown'].includes(attempt?.status)
  )
    return;
  if (
    !confirm(
      `会話 ${row.alias || row.title || row.sessionId} の以前の削除結果は不明です。エージェント側の一覧を確認し、結果が不明のままであることを理解した記録を残しますか？ この操作自体は削除を再試行しません。`
    )
  )
    return;
  if (rustManagedRow(edit) !== row || row.agentDeletion?.attemptId !== attempt.attemptId)
    throw new Error('対象が変わったため確認を中止しました。');
  setRustManageBusy(edit, true);
  try {
    const result = await api('/api/agent/sessions/delete/review', {
      rowId: row.rowId,
      agentProfileId: row.agentProfileId,
      agentSessionId: row.sessionId,
      attemptId: attempt.attemptId,
      acknowledgement: 'agent-state-reviewed'
    });
    if (result?.reviewRecorded !== true || result?.agentOutcome !== 'unknown')
      throw new Error('確認記録の結果を確認できません。');
    await refreshRustManageLists();
    if (rustManagedRow(edit)?.agentDeletion?.status === 'reviewed_unknown') edit.deleteUncertain = false;
  } finally {
    setRustManageBusy(edit, false);
  }
}

async function deleteRustLocalSession() {
  const edit = rustManageEdit,
    row = rustManagedRow(edit);
  if (!row || edit.saving || $('rust-local-delete').disabled) return;
  const listGeneration = rustListGeneration,
    activeGeneration = rustActiveGeneration;
  const current = () =>
    rustManagedRow(edit) &&
    rustListGeneration === listGeneration &&
    rustActiveGeneration === activeGeneration &&
    online &&
    ['idle', 'offline'].includes(S.phase) &&
    S.active?.rowId !== row.rowId;
  setRustManageBusy(edit, true);
  let sent = false,
    confirmed = false;
  const mediaDeletion = {};
  const finishMediaDeletion = () => {
    if (rustMediaDeletions.delete(mediaDeletion)) {
      rustMediaGeneration++;
      rustMediaPending = null;
      renderRustMediaCleanup();
    }
  };
  try {
    const preview = await api('/api/sessions/delete/preview', {
      rowId: row.rowId,
      agentProfileId: row.agentProfileId,
      agentSessionId: row.sessionId
    });
    const mediaSummary = localDeletionMediaSummary(preview, {
      rowId: row.rowId,
      agentProfileId: row.agentProfileId,
      agentSessionId: row.sessionId
    });
    if (!current()) throw new Error('会話または一覧が変わったため削除を中止しました。');
    const dirty = $('session-alias').value !== edit.alias;
    const message = `会話: ${row.alias || row.title || row.sessionId}\n会話 ID: ${row.sessionId}\n作業場所: ${row.cwd || '不明'}\n\nこのアプリの会話記録 ${preview.eventCount} 件、移行済みの旧記録 ${preview.legacyRecordCount} 件、ファイル下書き ${preview.draftCount} 件、通知 ${preview.notificationCount} 件を削除します。${mediaSummary}会話に結び付けられなかった旧記録は保持します。${dirty ? '編集中の会話名も破棄されます。' : ''}\n\n保存済みファイル、Copilot CLI や GitHub 側の会話、ほかのタブ、Goal、移行元とバックアップは削除しません。再作成防止のため会話 ID のハッシュが残ります。SQLite や OS 上のコピーの完全消去は保証されません。削除しますか？`;
    if (!confirm(message)) return;
    if (!current()) throw new Error('会話または一覧が変わったため削除を中止しました。');
    sent = true;
    rustMediaDeletions.add(mediaDeletion);
    rustMediaGeneration++;
    rustMediaPending = null;
    invalidateRustMediaAudit();
    renderRustMediaCleanup();
    const result = await api('/api/sessions/delete', { preview });
    if (
      result?.deleted !== true ||
      result?.agentDeleted !== false ||
      !(
        result.pendingMediaCleanup === null ||
        (Number.isSafeInteger(result.pendingMediaCleanup) && result.pendingMediaCleanup >= 0)
      )
    ) {
      throw new Error('削除結果を確認できません。');
    }
    confirmed = true;
    finishMediaDeletion();
    if (rustManageEdit === edit && $('manage-dialog').open) $('manage-dialog').close();
    try {
      await refreshRustManageLists();
    } catch (error) {
      throw new Error(`アプリ内の会話データは削除されましたが、一覧を更新できません: ${error.message}`);
    }
    if (result.pendingMediaCleanup === 0)
      toast(
        preview.legacyMediaRetained
          ? '会話データを削除しました。移行済み記録の共有関係を確認できないため、画像ファイルは保持しています。'
          : 'アプリ内の会話データを削除しました。CLI 側やバックアップは残っています。'
      );
    else
      showError(
        new Error(
          '会話データは削除されましたが、画像の削除は未完了または未確認です。CLI 側やバックアップは残っています。'
        )
      );
  } catch (error) {
    if (sent && !confirmed) {
      edit.localDeleteUncertain = true;
      throw new Error(
        `アプリ内データの削除結果を確認できません。再試行せず、会話一覧と画像の状態を確認してください: ${error.message}`
      );
    }
    throw error;
  } finally {
    finishMediaDeletion();
    setRustManageBusy(edit, false);
  }
}

async function saveRustSessionLabels(archiving) {
  const edit = rustManageEdit;
  if (!edit || edit.saving) return;
  const row = S.sessions.find((item) => sessionIdentity(item) === edit.identity);
  if (
    !online ||
    !row ||
    !row.labelsValid ||
    row.labelsRevision !== edit.revision ||
    (row.alias ?? '') !== edit.alias ||
    row.archived !== edit.archived
  ) {
    throw new Error('会話の管理情報が変わりました。入力内容を確認し、閉じて最新の状態を開き直してください。');
  }
  const body = {
    rowId: edit.rowId,
    agentProfileId: edit.agentProfileId,
    agentSessionId: edit.agentSessionId,
    revision: edit.revision,
    alias: archiving ? edit.alias : $('session-alias').value,
    archived: archiving ? !edit.archived : edit.archived
  };
  setRustManageBusy(edit, true);
  try {
    try {
      await api('/api/sessions/labels', body);
    } catch (error) {
      if (error.details?.kind === 'session_labels_changed')
        throw new Error('会話の管理情報が変わりました。入力内容を確認し、閉じて最新の状態を開き直してください。');
      if (!error.status)
        throw new Error('会話の管理情報の保存結果を確認できません。閉じて最新の状態を確認してください。');
      throw error;
    }
    const credential = token;
    await refreshRustLists(credential, () => online && token === credential);
    if (rustManageEdit === edit && $('manage-dialog').open) $('manage-dialog').close();
  } finally {
    setRustManageBusy(edit, false);
  }
}

function exportDialog(all = false) {
  $('export-scope').value = all ? 'all' : 'current';
  $('export-format').value = 'jsonl';
  $('export-cli').checked = false;
  $('export-cli').disabled = true;
  if (!$('rust-legacy-export-option')) {
    const option = el('option', '', '旧 Node 版に近い JSONL');
    option.value = 'legacy-jsonl';
    option.id = 'rust-legacy-export-option';
    $('export-format').append(option);
  }
  exportIntentGeneration++;
  updateExport();
  openDialog('export-dialog');
}
function updateExport() {
  const all = $('export-scope').value === 'all',
    format = $('export-format');
  format.disabled = false;
  format.querySelector('option[value="markdown"]').disabled = all;
  if (all && format.value === 'markdown') format.value = 'jsonl';
}

async function downloadAgentReplay() {
  if (rustExportBusy || !online || previewSession || !S.active?.agentReplayNotMerged) return;
  const active = S.active,
    identity = sessionIdentity(active),
    epoch = active.epoch,
    credential = token;
  const current = () =>
    online &&
    token === credential &&
    !previewSession &&
    !!S.active?.agentReplayNotMerged &&
    S.active.epoch === epoch &&
    sessionIdentity(S.active) === identity;
  const check = () => {
    if (!current()) throw new Error('会話または認証が変わったため、書き出しを中止しました。');
  };
  if (
    !confirm(
      'エージェントが今回の再開時に返した通知を JSONL で保存します。ローカル履歴との照合や統合は行っていません。会話本文、画像、ツール出力などの機密情報を含む場合があります。会話の切替・終了後はこの一時データを再取得できません。続けますか?'
    )
  )
    return;
  check();
  rustExportBusy = true;
  try {
    const filename = 'acp-local-ide-agent-replay.jsonl';
    const handle = window.showSaveFilePicker ? await window.showSaveFilePicker({ suggestedName: filename }) : null;
    check();
    const blob = await fetchAgentReplay({ credential, target: { sessionId: active.sessionId, epoch }, current });
    check();
    if (handle) {
      const writable = await handle.createWritable();
      try {
        check();
        await writable.write(blob);
        check();
        await writable.close();
      } catch (error) {
        try {
          await writable.abort();
        } catch (abortError) {
          throw new AggregateError([error, abortError], '書き出しの中止を確認できません。');
        }
        throw error;
      }
    } else {
      const uri = URL.createObjectURL(blob),
        link = el('a');
      link.href = uri;
      link.download = filename;
      document.body.append(link);
      link.click();
      link.remove();
      setTimeout(() => URL.revokeObjectURL(uri), 10_000);
    }
    toast(T.saved);
  } finally {
    rustExportBusy = false;
  }
}

async function storeAgentReplay() {
  if (rustReplayStoreBusy || !online || previewSession || !S.active?.agentReplayNotMerged) return;
  const active = S.active,
    identity = sessionIdentity(active),
    epoch = active.epoch,
    credential = token;
  const current = () =>
    online &&
    token === credential &&
    !previewSession &&
    !!S.active?.agentReplayNotMerged &&
    S.active.epoch === epoch &&
    sessionIdentity(S.active) === identity;
  rustReplayStoreBusy = true;
  renderHeader();
  try {
    const result = await saveReplayCapture({
      target: { sessionId: active.sessionId, epoch },
      credential,
      current,
      confirm: (message) => rustReplayConfirmation.ask(message),
      request: (path, body, secret) =>
        api(path, body, { headers: { 'X-Copilot-Local-Token': secret, 'Content-Type': 'application/json' } })
    });
    if (!result.cancelled)
      toast(result.alreadySaved ? '同じ再生は既に SQLite に保存されています。' : '再生を SQLite に保存しました。');
  } finally {
    rustReplayStoreBusy = false;
    renderHeader();
  }
}

function restoreReplayManagement() {
  const management = rustManageReplay;
  if (!management || rustReplayLibrary.dialog.open) return;
  rustManageReplay = null;
  if (!online || token !== management.credential || rustManageEdit !== management.edit) {
    if (rustManageEdit === management.edit) rustManageEdit = null;
    return;
  }
  showModal($('manage-dialog'), management.restore);
  updateRustManageDelete();
  if ($('manage-saved-replays').disabled) $('session-alias').focus({ preventScroll: true });
  else $('manage-saved-replays').focus({ preventScroll: true });
}

function openManagedReplayLibrary() {
  const edit = rustManageEdit;
  const row = rustManagedRow(edit);
  if (!online || !token || !row || !rustSavedHistoryCurrent(row) || rustManageReplay) return;
  const dialog = $('manage-dialog');
  const credential = token;
  const management = { edit, credential, restore: dialogRestores.get(dialog) };
  const current = () =>
    online &&
    token === credential &&
    rustManageEdit === edit &&
    rustManageReplay === management &&
    rustSavedHistoryCurrent(row);
  rustManageReplay = management;
  dialogRestores.set(dialog, null);
  dialog.close();
  rustReplayLibrary.open({
    identity: historyIdentity(row),
    credential,
    current,
    sessionTitle: row.alias || row.title || T.newChat
  });
  if (!rustReplayLibrary.dialog.open) restoreReplayManagement();
}

async function compareAgentReplay() {
  if (rustReplayCompareBusy || !online || previewSession || !S.active?.agentReplayNotMerged) return;
  const active = S.active,
    identity = sessionIdentity(active),
    epoch = active.epoch,
    credential = token;
  const current = () =>
    online &&
    token === credential &&
    !previewSession &&
    !!S.active?.agentReplayNotMerged &&
    S.active.epoch === epoch &&
    sessionIdentity(S.active) === identity;
  rustReplayCompareBusy = true;
  rustReplayCompareStatus.textContent = '比較中…';
  renderHeader();
  try {
    const message = await compareReplayText({
      request: (body) => api('/api/history/compare-agent-replay', body),
      target: { sessionId: active.sessionId, epoch },
      current
    });
    if (current()) rustReplayCompareStatus.textContent = message;
  } catch (error) {
    if (current()) rustReplayCompareStatus.textContent = error?.message || '履歴を比較できませんでした。';
  } finally {
    if (rustReplayCompareStatus.textContent === '比較中…') rustReplayCompareStatus.textContent = '';
    rustReplayCompareBusy = false;
    renderHeader();
  }
}

async function recoverAgentReplay() {
  if (rustReplayRecoverBusy || !online || previewSession || S.phase !== 'idle' || !S.active?.agentReplayNotMerged)
    return;
  const active = S.active,
    identity = sessionIdentity(active),
    epoch = active.epoch,
    credential = token;
  const current = () =>
    online &&
    token === credential &&
    !previewSession &&
    S.phase === 'idle' &&
    !!S.active?.agentReplayNotMerged &&
    S.active.epoch === epoch &&
    sessionIdentity(S.active) === identity;
  rustReplayRecoverBusy = true;
  rustReplayCompareStatus.textContent = '復旧可能か確認中…';
  renderHeader();
  try {
    const result = await recoverReplaySuffix({
      target: { sessionId: active.sessionId, epoch },
      credential,
      current,
      confirm: (message) => rustReplayConfirmation.ask(message),
      request: (path, body, authorization) =>
        api(path, body, { headers: { 'X-Copilot-Local-Token': authorization, 'Content-Type': 'application/json' } })
    });
    if (current())
      rustReplayCompareStatus.textContent = result.cancelled
        ? '復旧を取り消しました。'
        : result.added
          ? `${result.added} 件の通知を履歴に追加しました。`
          : '今回の再生に追加できる通知はありません。';
  } catch (error) {
    if (current()) rustReplayCompareStatus.textContent = error?.message || '復旧できませんでした。';
  } finally {
    if (rustReplayCompareStatus.textContent === '復旧可能か確認中…') rustReplayCompareStatus.textContent = '';
    rustReplayRecoverBusy = false;
    renderHeader();
  }
}

function viewAgentReplay() {
  if (!online || previewSession || !S.active?.agentReplayNotMerged) return;
  const active = S.active,
    identity = sessionIdentity(active),
    epoch = active.epoch,
    credential = token;
  const current = () =>
    online &&
    token === credential &&
    !previewSession &&
    !!S.active?.agentReplayNotMerged &&
    S.active.epoch === epoch &&
    sessionIdentity(S.active) === identity;
  closeFloating(false);
  rustReplayViewer.open({ target: { sessionId: active.sessionId, epoch }, credential, current });
}

async function downloadRustExport() {
  if (rustExportBusy) return;
  const scope = $('export-scope').value,
    all = scope === 'all',
    format = $('export-format').value;
  if (
    !['current', 'all'].includes(scope) ||
    !['jsonl', 'legacy-jsonl', 'markdown'].includes(format) ||
    (all && format === 'markdown') ||
    $('export-cli').checked
  ) {
    throw new Error('この書き出し形式はまだ利用できません。');
  }
  const row = all ? null : viewed();
  if (!all && (!row || !rustSavedHistoryCurrent(row))) throw new Error('会話の対象を確認できません。');
  const destination = all ? {} : historyIdentity(row),
    identity = sessionIdentity(row),
    request = viewRequest;
  const liveEpoch = all || previewSession ? null : row.epoch,
    intent = exportIntentGeneration,
    credential = token;
  const check = () => {
    if (
      !online ||
      token !== credential ||
      !$('export-dialog').open ||
      intent !== exportIntentGeneration ||
      $('export-scope').value !== scope ||
      $('export-format').value !== format ||
      $('export-cli').checked ||
      (!all &&
        (request !== viewRequest ||
          sessionIdentity(viewed()) !== identity ||
          !rustSavedHistoryCurrent(row) ||
          (liveEpoch !== null && (previewSession || S.active?.epoch !== liveEpoch))))
    ) {
      throw new Error('会話または書き出し画面が変わったため、書き出しを中止しました。');
    }
  };
  const description =
    format === 'markdown'
      ? '表示用 Markdown（画像は説明のみ）'
      : format === 'legacy-jsonl'
        ? '旧 Node 版に近い JSONL（対応画像を記録内に展開）'
        : '確認済み画像を含む JSONL';
  if (
    !confirm(
      `${all ? '全会話と会話に紐づかない' : 'この会話の'}アプリ側履歴を${description}で書き出します。機密情報が含まれる場合があります。下書き・目標・通知、Copilot CLI 側のデータやバックアップは含まれません。続けますか?`
    )
  )
    return;
  check();
  rustExportBusy = true;
  try {
    const filename = `acp-local-ide-history${format === 'legacy-jsonl' ? '-node-compatible' : ''}.${format === 'markdown' ? 'md' : 'jsonl'}`;
    const handle = window.showSaveFilePicker ? await window.showSaveFilePicker({ suggestedName: filename }) : null;
    check();
    const response = await requestApi(all ? '/api/history/export-all' : '/api/history/export', {
      method: 'POST',
      cache: 'no-store',
      headers: { 'X-Copilot-Local-Token': credential, 'Content-Type': 'application/json' },
      body: JSON.stringify(destination)
    });
    if (!response.ok) {
      const data = await response.json().catch(() => ({}));
      throw new Error(data.error || `HTTP ${response.status}`);
    }
    if (!/^application\/x-ndjson(?:\s*;|$)/i.test(response.headers.get('content-type') ?? '') || !response.body) {
      await response.body?.cancel().catch(() => {});
      throw new Error('書き出しの形式を確認できません。');
    }
    const rawLength = response.headers.get('content-length');
    const expected = rawLength && /^\d+$/.test(rawLength) ? Number(rawLength) : NaN;
    const smallLimit = 32 * 1024 * 1024,
      stagedLimit = 512 * 1024 * 1024;
    if (
      !Number.isSafeInteger(expected) ||
      expected < 1 ||
      expected > stagedLimit ||
      ((!handle || format !== 'jsonl') && expected > smallLimit)
    ) {
      await response.body.cancel().catch(() => {});
      throw new Error(
        '書き出しの容量または形式を確認できません。大きな履歴は Chrome の通常 JSONL 形式で保存してください。'
      );
    }
    const reader = response.body.getReader(),
      chunks = [];
    let total = 0,
      lastByte = null,
      writable = null,
      closed = false;
    try {
      // Chrome writes to a temporary replacement until close(). Keeping the
      // stream open lets us abort rather than publish a partial download.
      if (handle && format === 'jsonl') {
        writable = await handle.createWritable();
        check();
      }
      while (true) {
        const { value, done } = await reader.read();
        check();
        if (done) break;
        total += value.length;
        if (total > expected) throw new Error('書き出しの容量が一致しません。');
        if (value.length) lastByte = value[value.length - 1];
        if (writable) {
          await writable.write(value);
          check();
        } else chunks.push(value);
      }
      if (total !== expected || lastByte !== 10) throw new Error('書き出しが途中で終了しました。');
      if (writable) {
        check();
        await writable.close();
        closed = true;
      } else {
        let blob = new Blob(chunks, { type: 'application/x-ndjson' });
        if (format === 'markdown') {
          const markdown = markdownFromRustExport(await blob.text(), destination);
          check();
          blob = new Blob([markdown], { type: 'text/markdown;charset=utf-8' });
          if (blob.size > smallLimit) throw new Error('書き出しの容量上限を超えました。');
        } else if (format === 'legacy-jsonl') {
          const converted = legacyJsonlFromRustExport(await blob.text(), all ? null : destination);
          check();
          blob = new Blob([converted], { type: 'application/x-ndjson;charset=utf-8' });
        }
        if (handle) {
          writable = await handle.createWritable();
          check();
          await writable.write(blob);
          check();
          await writable.close();
          closed = true;
        } else {
          const uri = URL.createObjectURL(blob),
            link = el('a');
          link.href = uri;
          link.download = filename;
          document.body.append(link);
          link.click();
          link.remove();
          setTimeout(() => URL.revokeObjectURL(uri), 10_000);
        }
      }
    } catch (error) {
      await reader.cancel().catch(() => {});
      if (writable && !closed) {
        try {
          await writable.abort();
        } catch (abortError) {
          throw new AggregateError([error, abortError], '書き出しの中止を確認できません。');
        }
      }
      throw error;
    }
    if (intent === exportIntentGeneration && $('export-dialog').open) {
      $('export-dialog').close();
      toast(T.saved);
    }
  } finally {
    rustExportBusy = false;
  }
}

async function downloadExport() {
  return downloadRustExport();
}

// Floating UI is separate from the grid and never remounts messages or the composer.
function openFloating(kind, trigger = null) {
  if (document.querySelector('dialog[open]') && floating !== 'palette') return;
  if (floating === kind) return;
  const origin = trigger ?? document.activeElement;
  closeFloating(false);
  floating = kind;
  paletteGeneration++;
  floatingReturn = origin?.getClientRects().length ? origin : $(floatingTriggers[kind]);
  const panel = $(floatingIds[kind]);
  closeCommandMenu();
  $(floatingTriggers[kind]).setAttribute('aria-expanded', 'true');
  if (kind === 'palette') {
    panel.inert = false;
    paletteCategory = 'all';
    $('palette-search').value = '';
    paletteCursor = 0;
    panel.showModal();
    renderPalette(false);
    $('palette-search').focus({ preventScroll: true });
  } else {
    panel.hidden = false;
    panel.inert = false;
    panel.classList.add('open');
    if (kind === 'history') {
      scheduleHistory();
      $('search').focus({ preventScroll: true });
    }
    if (kind === 'goals') {
      renderGoals();
      if (rustGoalScope && !rustGoalReady) void refreshRustGoals().catch(showError);
      $('goal-close').focus({ preventScroll: true });
    }
    if (kind === 'notifications') {
      renderNotifications(true);
      $('notification-close').focus({ preventScroll: true });
    }
    if (kind === 'usage') {
      renderUsage();
      $('usage-close').focus({ preventScroll: true });
    }
  }
  syncPanels();
}
function closeFloating(restoreFocus = true) {
  if (!floating) return;
  const kind = floating,
    panel = $(floatingIds[kind]),
    origin = floatingReturn;
  floating = null;
  floatingReturn = null;
  paletteGeneration++;
  if (kind === 'history') clearRustDiscovery();
  $(floatingTriggers[kind]).setAttribute('aria-expanded', 'false');
  if (kind === 'palette') {
    panel.inert = true;
    if (panel.open) panel.close();
  } else {
    panel.hidden = true;
    panel.inert = true;
    panel.classList.remove('open');
  }
  syncPanels();
  if (restoreFocus) {
    const target =
      origin?.isConnected && origin.getClientRects().length && !origin.closest('[inert]')
        ? origin
        : $(floatingTriggers[kind]);
    target?.focus({ preventScroll: true });
  }
}
function toggleFloating(kind) {
  if (floating === kind) closeFloating();
  else openFloating(kind);
}

const statusText = (state) =>
  ({
    running: '\u5b9f\u884c\u4e2d',
    complete: '\u5b8c\u4e86',
    approval: '\u627f\u8a8d\u5f85\u3061',
    question: '回答待ち',
    failed: '\u5931\u6557',
    attention: '\u8981\u78ba\u8a8d',
    cancelled: '\u505c\u6b62',
    interrupted: '\u4e2d\u65ad',
    unknown: '\u672a\u78ba\u8a8d'
  })[state] ?? '\u672a\u78ba\u8a8d';
const statusIcon = (state) =>
  ({
    running: 'activity',
    complete: 'check',
    approval: 'shield',
    question: 'alert',
    failed: 'alert',
    attention: 'alert',
    cancelled: 'stop',
    interrupted: 'stop',
    unknown: 'terminal'
  })[state] ?? 'terminal';
function renderLiveStatus() {
  const row = findSessionForReference(S.sessions, viewed()) ?? viewed();
  const status = sessionStatus(row, S);
  const liveStatus = $('active-session-state');
  liveStatus.hidden = !row;
  if (row) {
    const idle = status === 'unknown' && !S.active?.lastOutcome && S.phase === 'idle';
    liveStatus.replaceChildren(
      icon(previewSession ? 'file' : statusIcon(status)),
      el('span', 'status-label', previewSession ? '履歴' : !online ? T.offline : idle ? T.idle : statusText(status))
    );
  }
  const unread = (S.notifications ?? []).filter((n) => !n.read).length;
  const unknown = !rustNotificationsReady;
  const partial = rustNotificationCursor !== null;
  $('notification-count').hidden = !unread && !unknown && !partial;
  $('notification-count').textContent = unknown ? '–' : unread > 99 ? '99+' : `${unread}${partial ? '+' : ''}`;
  $('notification-bell').setAttribute(
    'aria-label',
    unknown ? '通知 / 未読数は未確認' : `通知 / 未読 ${unread}${partial ? ' 件以上' : ' 件'}`
  );
}
function filterHistory(status) {
  historyStatus = status;
  for (const button of $('history-status').querySelectorAll('button'))
    button.setAttribute('aria-pressed', String(button.dataset.status === status));
  scheduleHistory();
}
function renderNotifications(force = false) {
  renderLiveStatus();
  const signature = JSON.stringify([
    S.notifications,
    notificationFilter,
    S.sessions.map((r) => [r.sessionId, r.agentProfileId, r.rowId, r.title, r.alias, r.deleted]),
    [rustNotificationsReady, rustNotificationCursor, rustNotificationBusy, [...rustNotificationDeletes]]
  ]);
  if (!force && signature === notificationSignature) return;
  notificationSignature = signature;
  const list = $('notification-list'),
    scroll = list.scrollTop;
  const focused = list.contains(document.activeElement)
    ? [document.activeElement.dataset.noticeId, document.activeElement.dataset.noticeAction]
    : null;
  list.replaceChildren();
  const notices = [...(S.notifications ?? [])];
  for (const notice of notices) {
    if (notificationFilter === 'unread' && notice.read) continue;
    if (
      notificationFilter === 'approval' &&
      !(['approval', 'question'].includes(notice.kind) && !notice.resolved) &&
      notice.kind !== 'error'
    )
      continue;
    const row = findSessionForReference(S.sessions, notice);
    const label =
      notice.kind === 'approval'
        ? notice.resolved
          ? '\u78ba\u8a8d\u6e08\u307f'
          : T.notificationApproval
        : notice.kind === 'question'
          ? notice.resolved
            ? '質問への対応終了'
            : T.notificationQuestion
          : notice.kind === 'error'
            ? T.notificationError
            : notice.kind === 'complete'
              ? T.notificationComplete
              : '通知';
    const button = el('button', `notification-row${notice.read ? '' : ' unread'}`);
    button.dataset.noticeId = notice.id;
    button.dataset.noticeAction = 'open';
    button.disabled = !row || row.deleted || !online || !rustNotificationsReady;
    const mark = el('span', 'notification-symbol');
    mark.dataset.kind = notice.kind;
    mark.append(
      icon(notice.kind === 'approval' ? 'shield' : ['question', 'error'].includes(notice.kind) ? 'alert' : 'check')
    );
    const text = el('span', 'notification-copy');
    text.append(
      el('strong', '', label),
      el('span', '', row?.alias || row?.title || notice.sessionId || '対象不明'),
      el('span', '', `${shortPath(row?.cwd)} / ${row?.branch ?? '-'}`)
    );
    const time = el('time', '', date(notice.at, true));
    if (notice.at) time.dateTime = notice.at;
    time.title = date(notice.at);
    button.append(mark, text, time);
    button.addEventListener(
      'click',
      guard(() => openNotification(notice))
    );
    const entry = el('div', 'notification-entry');
    const remove = el('button', 'icon notification-remove');
    remove.type = 'button';
    remove.dataset.noticeId = notice.id;
    remove.dataset.noticeAction = 'delete';
    remove.title = '通知を削除';
    remove.setAttribute('aria-label', `${label}の通知を削除`);
    remove.disabled = !online || !rustNotificationsReady || rustNotificationDeletes.has(notice.id);
    remove.append(icon('x'));
    remove.addEventListener(
      'click',
      guard(() => deleteRustNotification(notice))
    );
    entry.append(button, remove);
    list.append(entry);
  }
  if (!list.childNodes.length) list.append(el('p', 'empty-list', '\u901a\u77e5\u306f\u3042\u308a\u307e\u305b\u3093'));
  $('notification-read-all').disabled =
    !online || !rustNotificationsReady || !(S.notifications ?? []).some((n) => !n.read);
  $('notification-read-all').title = '読み込み済みの通知を最大100件既読にする';
  $('notification-read-all').setAttribute('aria-label', $('notification-read-all').title);
  rustNotificationMore.textContent = rustNotificationsReady ? '以前の通知を読み込む' : '通知を再取得';
  rustNotificationMore.hidden = rustNotificationsReady && rustNotificationCursor === null;
  rustNotificationMore.disabled = !online || rustNotificationBusy;
  list.scrollTop = scroll;
  if (focused)
    [...list.querySelectorAll('button')]
      .find((n) => n.dataset.noticeId === focused[0] && n.dataset.noticeAction === focused[1])
      ?.focus({ preventScroll: true });
}
async function deleteRustNotification(notice) {
  const view = rustNotificationView;
  const current = () =>
    online &&
    rustNotificationsReady &&
    view === rustNotificationView &&
    S.notifications.includes(notice) &&
    !rustNotificationDeletes.has(notice.id);
  if (!current()) return;
  if (!confirm(`この通知を削除しますか？\n通知 ID: ${notice.id}\n会話記録とバックアップは残ります。`)) return;
  if (!current()) throw new Error('通知一覧が変わったため削除を中止しました。');
  rustNotificationDeletes.add(notice.id);
  renderNotifications();
  const credential = token;
  let confirmed = false;
  try {
    const result = await api('/api/notifications/delete', { id: notice.id, confirmId: notice.id });
    if (result?.deleted !== true) throw new Error('削除結果を確認できません。');
    confirmed = true;
    await refreshRustNotifications(credential, () => online && token === credential);
  } catch (error) {
    if (confirmed) throw new Error(`通知は削除されましたが、一覧を更新できません: ${error.message}`);
    if (online && token === credential) {
      try {
        await refreshRustNotifications(credential, () => online && token === credential);
      } catch (refreshError) {
        throw new Error(`通知の削除結果と一覧を確認できません: ${refreshError.message}`);
      }
    }
    throw new Error(`通知の削除結果を確認してください。自動再試行しません: ${error.message}`);
  } finally {
    rustNotificationDeletes.delete(notice.id);
    renderNotifications();
  }
}
async function openNotification(notice) {
  const view = rustNotificationView;
  if (!rustNotificationsReady || !S.notifications.includes(notice)) return;
  const row = findSessionForReference(S.sessions, notice);
  if (!row || row.deleted) return;
  if (findSessionForReference(S.active ? [S.active] : [], row)) returnToLive();
  else await previewHistory(row); // Navigation is read-only; never change the execution target.
  if (
    view !== rustNotificationView ||
    !rustNotificationsReady ||
    !rustSavedHistoryCurrent(row) ||
    sessionIdentity(viewed()) !== sessionIdentity(row)
  )
    return;
  closeFloating(false);
  if (notice.id && !notice.read) await api('/api/notifications/read', { ids: [notice.id] });
  if (
    notice.kind === 'approval' &&
    findSessionForReference(S.active ? [S.active] : [], notice) &&
    S.permissions.length
  ) {
    $('permission-tray').scrollIntoView({ block: 'nearest' });
    $('permission-tray').querySelector('button')?.focus({ preventScroll: true });
  } else if (
    notice.kind === 'question' &&
    findSessionForReference(S.active ? [S.active] : [], notice) &&
    S.elicitations?.length
  ) {
    $('elicitation-tray').scrollIntoView({ block: 'nearest' });
    $('elicitation-tray').querySelector('textarea, input, select, button')?.focus({ preventScroll: true });
  } else (previewSession ? $('chat-scroll') : $('prompt')).focus({ preventScroll: true });
}

function paletteEntries() {
  const ready = online && !pending && ['idle', 'offline'].includes(S.phase);
  const actions = [
    {
      name: '\u65b0\u3057\u3044\u30c1\u30e3\u30c3\u30c8',
      icon: 'plus',
      shortcut: '\u2318N',
      action: newChat,
      available: ready
    },
    { name: '\u4f1a\u8a71\u5c65\u6b74', icon: 'panels', action: () => openSidebar() },
    { name: 'Git の差分', icon: 'diff', action: () => showInspector('diff'), available: !!S.active },
    { name: 'Task Focus', icon: 'target', action: () => openFloating('goals') },
    { name: '\u5229\u7528\u91cf / AIC / Context', icon: 'gauge', action: () => openFloating('usage') },
    { name: '\u901a\u77e5', icon: 'bell', action: () => openFloating('notifications') },
    {
      name: '\u30ef\u30fc\u30af\u30b9\u30da\u30fc\u30b9\u3092\u8ffd\u52a0',
      icon: 'folder',
      action: () => openDialog('workspace-dialog'),
      available: ready
    },
    {
      name: '\u3059\u3079\u3066\u306e\u30ed\u30b0\u3092\u66f8\u304d\u51fa\u3059',
      icon: 'download',
      action: () => exportDialog(true)
    },
    {
      name: '\u4f1a\u8a71\u306e\u540d\u524d\u30fb\u4fdd\u7ba1',
      icon: 'archive',
      action: () => openManage(viewed()),
      available: !!viewed()
    },
    {
      name: '\u5b9f\u884c\u4e2d\u306e\u4f1a\u8a71\u306b\u623b\u308b',
      icon: 'arrow-down',
      action: returnToLive,
      available: !!previewSession
    }
  ]
    .filter((a) => a.available !== false)
    .map((a) => ({ ...a, key: `action:${a.name}`, category: 'actions' }));
  if (
    S.active &&
    !previewSession &&
    !pending &&
    S.phase === 'idle' &&
    !$('prompt').value.trim() &&
    !attachments.length &&
    !rustReferences.length
  ) {
    for (const command of S.active.commands ?? []) {
      if (!command || typeof command.name !== 'string' || !rustCommandAllowed(command.name)) continue;
      actions.push({
        key: `command:${command.name}`,
        name: `/${rustCommandLabel(command.name)}`,
        icon: 'terminal',
        category: 'actions',
        action: () => {
          $('prompt').value = rustCommandInsertion(command.name, !!command.input || command.name === 'rename');
          $('prompt').dispatchEvent(new Event('input', { bubbles: true }));
          $('prompt').focus({ preventScroll: true });
        }
      });
    }
  }
  const sessions = S.sessions
    .filter((r) => !r.deleted && !r.archived)
    .map((row) => ({
      key: `session:${sessionIdentity(row)}`,
      name: row.alias || row.title || row.sessionId,
      detail: `${row.cwd} / ${row.branch ?? '-'}`,
      category: 'sessions',
      icon: statusIcon(sessionStatus(row, S)),
      action: () => previewHistory(row)
    }));
  const files = diffFiles.map(({ name, untracked }) => ({
    key: `file:${S.active?.epoch}:${$('diff-scope').value}:${!!untracked}:${name}`,
    name,
    category: 'files',
    icon: 'file',
    action: async () => {
      await showInspector('diff');
      const entry = diffFiles.find((f) => f.name === name && !!f.untracked === !!untracked);
      if (!entry) return;
      if (entry.untracked) {
        $('untracked-section').open = true;
        entry.node.click();
      }
      entry.node.scrollIntoView({ block: 'start' });
      entry.node.tabIndex = -1;
      entry.node.focus({ preventScroll: true });
    }
  }));
  return [...actions, ...sessions, ...files];
}
function renderPalette(preserveSelection = true) {
  if (floating !== 'palette') return;
  const previousKey = preserveSelection ? paletteItems[paletteCursor]?.key : null;
  const query = $('palette-search').value.trim().toLocaleLowerCase();
  paletteItems = paletteEntries()
    .filter(
      (entry) =>
        (paletteCategory === 'all' || entry.category === paletteCategory) &&
        `${entry.name} ${entry.detail ?? ''}`.toLocaleLowerCase().includes(query)
    )
    .slice(0, 60);
  // A removed selection becomes unselected; Enter must not run its replacement.
  paletteCursor = preserveSelection
    ? previousKey
      ? paletteItems.findIndex((entry) => entry.key === previousKey)
      : -1
    : paletteItems.length
      ? 0
      : -1;
  const results = $('palette-results');
  results.replaceChildren();
  for (const [index, entry] of paletteItems.entries()) {
    const node = el('button', 'palette-item');
    node.id = `palette-option-${index}`;
    node.tabIndex = -1;
    node.setAttribute('role', 'option');
    node.setAttribute('aria-selected', String(index === paletteCursor));
    const text = el('span', 'palette-text');
    text.append(el('span', 'palette-title', entry.name));
    if (entry.detail) text.append(el('small', '', entry.detail));
    node.append(icon(entry.icon), text);
    if (entry.shortcut) node.append(el('kbd', '', entry.shortcut));
    node.addEventListener(
      'click',
      guard(() => runPalette(index))
    );
    results.append(node);
  }
  if (!paletteItems.length)
    results.append(el('p', 'empty-list', '\u8a72\u5f53\u3059\u308b\u9805\u76ee\u306f\u3042\u308a\u307e\u305b\u3093'));
  updatePaletteCursor(false);
  for (const button of $('palette-filters').querySelectorAll('button'))
    button.setAttribute('aria-pressed', String(button.dataset.category === paletteCategory));
}
function updatePaletteCursor(scroll = true) {
  const nodes = [...$('palette-results').querySelectorAll('[role="option"]')];
  nodes.forEach((node, index) => node.setAttribute('aria-selected', String(index === paletteCursor)));
  const selected = nodes[paletteCursor];
  if (selected) {
    $('palette-search').setAttribute('aria-activedescendant', selected.id);
    if (scroll) selected.scrollIntoView({ block: 'nearest' });
  } else $('palette-search').removeAttribute('aria-activedescendant');
}
async function runPalette(index) {
  const selected = paletteItems[index];
  if (!selected) return;
  closeFloating();
  await selected.action();
}

function modalPanel() {
  if (floating) return $(floatingIds[floating]);
  if (inspector && (matchMedia('(max-width: 1000px)').matches || $('shell').classList.contains('inspector-expanded')))
    return $('inspector');
  return null;
}
function syncSplit() {
  const divider = $('workbench-divider');
  const available = innerWidth - $('rail').getBoundingClientRect().width;
  divider.hidden = !inspector || innerWidth <= 1000 || $('shell').classList.contains('inspector-expanded');
  if (available <= 0) return;
  const minimum = Math.max(0.25, 380 / available);
  const maximum = Math.min(0.65, 1 - 360 / available);
  const effective = Math.max(minimum, Math.min(maximum, splitRatio));
  document.documentElement.style.setProperty('--inspector-size', `${available * effective}px`);
  divider.setAttribute('aria-valuemin', String(Math.round(minimum * 100)));
  divider.setAttribute('aria-valuemax', String(Math.round(maximum * 100)));
  divider.setAttribute('aria-valuenow', String(Math.round(effective * 100)));
  divider.setAttribute('aria-valuetext', `Diff ${Math.round(effective * 100)}%`);
}
function saveSplit() {
  try {
    localStorage.setItem('copilot-local-diff-ratio', String(splitRatio));
  } catch {
    /* Session-only preference. */
  }
}
$('workbench-divider').addEventListener('pointerdown', (event) => {
  if (event.button !== 0 || floating) return;
  event.preventDefault();
  splitPointer = { id: event.pointerId, ratio: splitRatio };
  event.currentTarget.setPointerCapture(event.pointerId);
  event.currentTarget.focus({ preventScroll: true });
  event.currentTarget.classList.add('dragging');
  $('shell').classList.add('resizing');
});
$('workbench-divider').addEventListener('pointermove', (event) => {
  if (splitPointer?.id !== event.pointerId) return;
  const available = innerWidth - $('rail').getBoundingClientRect().width;
  const minimum = Math.max(0.25, 380 / available),
    maximum = Math.min(0.65, 1 - 360 / available);
  splitRatio = Math.max(minimum, Math.min(maximum, (innerWidth - event.clientX) / available));
  syncSplit();
});
for (const eventName of ['pointerup', 'pointercancel', 'lostpointercapture'])
  $('workbench-divider').addEventListener(eventName, (event) => {
    if (splitPointer?.id !== event.pointerId) return;
    if (eventName === 'pointercancel') splitRatio = splitPointer.ratio;
    splitPointer = null;
    event.currentTarget.classList.remove('dragging');
    $('shell').classList.remove('resizing');
    syncSplit();
    saveSplit();
  });
$('workbench-divider').addEventListener('keydown', (event) => {
  if (!['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(event.key)) return;
  event.preventDefault();
  const available = innerWidth - $('rail').getBoundingClientRect().width;
  const minimum = Math.max(0.25, 380 / available),
    maximum = Math.min(0.65, 1 - 360 / available);
  const current = $('inspector').getBoundingClientRect().width / available;
  splitRatio =
    event.key === 'Home'
      ? minimum
      : event.key === 'End'
        ? maximum
        : current + (event.key === 'ArrowLeft' ? 0.02 : -0.02);
  splitRatio = Math.max(0.25, Math.min(0.65, Math.max(minimum, Math.min(maximum, splitRatio))));
  syncSplit();
  saveSplit();
});
$('workbench-divider').addEventListener('dblclick', () => {
  splitRatio = 0.36;
  syncSplit();
  saveSplit();
});

function syncPanels() {
  syncSplit();
  const fullscreenDiff =
    inspector && (matchMedia('(max-width: 1000px)').matches || $('shell').classList.contains('inspector-expanded'));
  document.querySelector('main').inert = !!fullscreenDiff;
  $('sidebar').inert = floating !== 'history';
  $('inspector').inert = !inspector;
  $('panel-backdrop').hidden = true;
  if (fullscreenDiff) {
    $('inspector').setAttribute('role', 'region');
  } else $('inspector').removeAttribute('role');
  if (!floating && fullscreenDiff && document.querySelector('main').contains(document.activeElement))
    $('inspector-close').focus({ preventScroll: true });
}
function openSidebar() {
  if (floating !== 'history') openFloating('history');
}
function closeSidebar() {
  if (floating === 'history') closeFloating();
}
function closeInspector(focus = true) {
  const old = inspector;
  inspector = null;
  $('inspector').hidden = true;
  invalidateDiff();
  invalidateRustFiles();
  $('shell').classList.remove('with-inspector', 'inspector-expanded');
  $('inspector-expand').setAttribute('aria-pressed', 'false');
  $('diff-toggle').classList.remove('is-active');
  $('diff-toggle').setAttribute('aria-expanded', 'false');
  $('rust-files-toggle').classList.remove('is-active');
  $('rust-files-toggle').setAttribute('aria-expanded', 'false');
  syncPanels();
  if (focus && old) $(old === 'files' ? 'rust-files-toggle' : 'diff-toggle').focus({ preventScroll: true });
}
window.addEventListener('resize', syncPanels);
new ResizeObserver(() =>
  document.documentElement.style.setProperty('--header-height', `${$('app-header').getBoundingClientRect().height}px`)
).observe($('app-header'));
$('inspector-expand').addEventListener('click', () => {
  const expanded = $('shell').classList.toggle('inspector-expanded');
  $('inspector-expand').setAttribute('aria-pressed', String(expanded));
  syncPanels();
});
$('return-live').addEventListener('click', returnToLive);
$('resume-view').addEventListener(
  'click',
  guard(() => previewSession && resumeSession(previewSession))
);
$('load-older').addEventListener('click', guard(loadOlder));

for (const button of document.querySelectorAll('[data-close]'))
  button.addEventListener('click', () => $(button.dataset.close).close());
$('new-chat').addEventListener('click', () => newChat());
$('welcome-new').addEventListener('click', () => newChat());
$('new-dialog').addEventListener('close', () => {
  if (!$('new-dialog').open) viewIntentGeneration++;
});
$('export-dialog').addEventListener('close', () => {
  if (!$('export-dialog').open) exportIntentGeneration++;
});
$('manage-dialog').addEventListener('close', () => {
  if (!$('manage-dialog').open && !rustManageReplay) rustManageEdit = null;
});
rustReplayLibrary.dialog.addEventListener('close', restoreReplayManagement);
$('workspace-dialog').addEventListener('close', () => {
  if (!$('workspace-dialog').open) workspaceIntentGeneration++;
});
$('workspace-path').addEventListener('input', () => {
  workspaceIntentGeneration++;
});
$('workspace-picker').hidden = false;
$('workspace-picker').addEventListener(
  'click',
  guard(async () => {
    if (workspaceBusy) return;
    if (!online) throw new Error('接続後にフォルダーを選択してください。');
    workspaceBusy = true;
    $('workspace-picker').disabled = true;
    try {
      await chooseWorkspaceFolder({
        getContext: () => ({
          online,
          open: $('workspace-dialog').open,
          credential: token,
          intent: workspaceIntentGeneration,
          path: $('workspace-path').value
        }),
        request: async () => {
          try {
            return await api('/api/workspaces/pick', {});
          } catch (error) {
            if (error.status === 501 || error.status === 503)
              throw new Error('フォルダー選択を使用できません。絶対パスを入力してください。');
            throw error;
          }
        },
        apply: (path) => {
          $('workspace-path').value = path;
          workspaceIntentGeneration++;
          $('workspace-path').focus();
        }
      });
    } finally {
      workspaceBusy = false;
      $('workspace-picker').disabled = false;
    }
  })
);
$('add-workspace').addEventListener('click', () => openDialog('workspace-dialog'));
$('new-form').addEventListener(
  'submit',
  guard(async (event) => {
    event.preventDefault();
    if (pending) return;
    const dialog = $('new-dialog');
    const startedWithDialogFocus = dialog.contains(document.activeElement);
    pending = true;
    updateConfigControls();
    try {
      const cwd = $('new-cwd').value,
        context = $('new-context').value;
      const requestedModel = requestedStartupModel($('rust-new-model').value);
      const yoloRequested = $('rust-request-yolo').checked;
      $('rust-request-yolo').checked = false;
      if (!['inherit', 'default', 'long_context'].includes(context))
        throw new Error('コンテキスト設定を確認できません。');
      const result = await openRustSession({ cwd }, context, yoloRequested, null, requestedModel);
      if (result?.followed && dialog.open) {
        const focused = document.activeElement;
        const prompt = $('prompt');
        const focusInDialog = dialog.contains(focused);
        const dialogOwnsFocus = focusInDialog || (startedWithDialogFocus && focused === document.body);
        const focusPrompt =
          dialogOwnsFocus &&
          !previewSession &&
          !prompt.disabled &&
          prompt.getClientRects().length &&
          !prompt.closest('[inert]');
        // A successful handoff or a separate focus target takes precedence over the opener.
        if (focusPrompt || (!focusInDialog && focused !== document.body)) dialogRestores.set(dialog, null);
        dialog.close();
        closeSidebar();
        if (focusPrompt) prompt.focus({ preventScroll: true });
      }
    } finally {
      pending = false;
      updateConfigControls();
    }
  })
);
$('workspace-form').addEventListener(
  'submit',
  guard(async (event) => {
    event.preventDefault();
    if (workspaceBusy) return;
    workspaceBusy = true;
    const path = $('workspace-path').value,
      intent = workspaceIntentGeneration;
    const current = () =>
      online &&
      $('workspace-dialog').open &&
      workspaceIntentGeneration === intent &&
      $('workspace-path').value === path;
    try {
      const preview = await api('/api/workspaces/preview', { path });
      if (!current()) throw new Error('入力または接続が変わったため、作業場所の追加を中止しました。');
      if (
        preview?.displayPath !== path ||
        typeof preview.canonicalPath !== 'string' ||
        !preview.canonicalPath ||
        typeof preview.dev !== 'string' ||
        !/^\d{1,20}$/.test(preview.dev) ||
        typeof preview.ino !== 'string' ||
        !/^\d{1,20}$/.test(preview.ino)
      ) {
        throw new Error('作業場所の実体を確認できません。');
      }
      if (!confirm(`指定した作業場所: ${path}\n実際の場所: ${preview.canonicalPath}\n\nこの作業場所を追加しますか?`))
        return;
      if (!current()) throw new Error('入力または接続が変わったため、作業場所の追加を中止しました。');
      try {
        await api('/api/workspaces', { path, confirmation: preview });
      } catch (error) {
        if (!error.status) throw new Error('作業場所の追加結果を確認できません。一覧を確認してください。');
        throw error;
      }
      const credential = token;
      await refreshRustLists(credential, () => online && token === credential);
      if (current()) {
        $('workspace-dialog').close();
        toast(T.saved);
      }
    } finally {
      workspaceBusy = false;
    }
  })
);
$('connect').addEventListener(
  'click',
  guard(() => {
    if (S.active) return resumeSession(S.active);
    newChat();
  })
);
$('send').addEventListener('click', guard(sendPrompt));
$('prompt-queue-resume').addEventListener('click', guard(resumePromptQueue));
$('stop').addEventListener('blur', () => {
  stopFocusRequest = null;
});
$('stop').addEventListener(
  'click',
  guard(async () => {
    if (previewSession || !online || S.phase !== 'running' || !S.active) return;
    const queue = activePromptQueue();
    if (queue && !queue.pause) pausePromptQueue(queue, '停止が選ばれたため、送信を一時停止しました。');
    const target = rustActiveTarget(S.active);
    const focusRequest = document.activeElement === $('stop') ? { view: viewRequest, stream: rustActiveStream } : null;
    stopFocusRequest = focusRequest;
    try {
      await api('/api/cancel', { target });
    } catch (error) {
      if (stopFocusRequest === focusRequest) stopFocusRequest = null;
      throw error;
    }
  })
);
$('prompt').addEventListener('input', () => {
  draftRevision++;
  $('prompt').rows = Math.min(7, Math.max(3, $('prompt').value.split('\n').length));
  updateConfigControls();
  commandMenu();
  scheduleRustMentions();
});
$('prompt').addEventListener('compositionstart', () => {
  rustMentionComposing = true;
  clearRustMentions();
});
$('prompt').addEventListener('compositionend', () => {
  rustMentionComposing = false;
  scheduleRustMentions();
});
$('prompt').addEventListener('click', () => {
  scheduleRustMentions();
});
$('prompt').addEventListener('keyup', (event) => {
  if (['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(event.key)) scheduleRustMentions();
});
$('attach-image').addEventListener('click', () => $('attachment-input').click());
$('import-goal').addEventListener(
  'click',
  guard(() => {
    if (!rustGoalReady || !sameRustGoalScope(rustGoalScope)) throw new Error('Goal 一覧を確認してください。');
    const goal = selectedGoal();
    if (!goal) {
      openFloating('goals');
      return;
    }
    importGoal(goal);
  })
);
$('goal-toggle').addEventListener('click', () => toggleFloating('goals'));
$('goal-close').addEventListener('click', () => closeFloating());
$('goal-new').addEventListener('click', () => {
  if (rustGoalBlocked) {
    if (!confirm('読み取れないこのタブの Goal 下書きを破棄しますか? 保存済み Goal は削除しません。')) return;
    try {
      sessionStorage.removeItem(rustGoalScope.key);
    } catch {
      rustGoalNotice.textContent = 'Goal 下書きを破棄できません。';
      return;
    }
    rustGoalBlocked = false;
    rustGoalCreate = null;
    rustGoalRevision++;
    loadGoal(null);
    void refreshRustGoals().catch(showError);
    return;
  }
  if (
    (goalChanged() || rustGoalCreate) &&
    !confirm(
      rustGoalCreate
        ? '保存結果が未確認の作成は完了している場合があります。下書きを破棄して新しいGoalを作成しますか?'
        : '未保存の変更を破棄して新しいGoalを作成しますか?'
    )
  )
    return;
  rustGoalCreate = null;
  rustGoalRevision++;
  loadGoal(null);
  $('goal-title').focus({ preventScroll: true });
});
$('goal-form').addEventListener('submit', guard(saveGoal));
$('goal-delete').addEventListener('click', guard(deleteGoal));
$('goal-import').addEventListener(
  'click',
  guard(() => importGoal(goalFields()))
);
for (const id of ['goal-title', 'goal-now', 'goal-blocker', 'goal-next'])
  $(id).addEventListener('input', () => {
    rustGoalRevision++;
    saveRustGoalDraft();
    $('goal-import').disabled =
      !goalFields().title || !S.active || !!previewSession || !rustGoalReady || rustGoalBlocked || !!rustGoalBusy;
  });
$('acp-plan-toggle').addEventListener('click', () => {
  const collapsed = $('acp-plan').classList.toggle('collapsed');
  $('acp-plan-toggle').setAttribute('aria-expanded', String(!collapsed));
});
$('attachment-input').addEventListener(
  'change',
  guard(async (event) => {
    try {
      await attachFiles([...event.target.files]);
    } finally {
      event.target.value = '';
    }
  })
);
$('prompt').addEventListener(
  'paste',
  guard(async (event) => {
    const files = [...(event.clipboardData?.items ?? [])]
      .filter((item) => item.kind === 'file' && item.type.startsWith('image/'))
      .map((item) => item.getAsFile())
      .filter(Boolean);
    if (!files.length) return;
    event.preventDefault();
    const text = event.clipboardData.getData('text/plain');
    if (text) {
      $('prompt').setRangeText(text, $('prompt').selectionStart, $('prompt').selectionEnd, 'end');
      $('prompt').dispatchEvent(new Event('input', { bubbles: true }));
    }
    await attachFiles(files);
  })
);
const composer = document.querySelector('.composer');
composer.addEventListener('dragover', (event) => {
  if (![...(event.dataTransfer?.types ?? [])].includes('Files')) return;
  event.preventDefault();
  composer.classList.add('drag-over');
});
composer.addEventListener('dragleave', (event) => {
  if (!composer.contains(event.relatedTarget)) composer.classList.remove('drag-over');
});
composer.addEventListener(
  'drop',
  guard(async (event) => {
    composer.classList.remove('drag-over');
    if (!event.dataTransfer?.files.length) return;
    event.preventDefault();
    await attachFiles([...event.dataTransfer.files]);
  })
);
$('prompt').addEventListener('keydown', (event) => {
  if (rustMentionComposing) return;
  if (!$('rust-mentions').hidden && !event.isComposing && event.keyCode !== 229) {
    if (event.key === 'Escape') {
      event.preventDefault();
      event.stopPropagation();
      clearRustMentions();
      return;
    }
    if (['ArrowDown', 'ArrowUp', 'Tab'].includes(event.key)) {
      const buttons = [...$('rust-mention-results').querySelectorAll('button')];
      if (buttons.length) {
        event.preventDefault();
        let index = buttons.findIndex((button) => button.getAttribute('aria-selected') === 'true');
        if (event.key === 'Tab') {
          buttons[Math.max(0, index)].click();
          return;
        }
        index = (index + (event.key === 'ArrowDown' ? 1 : -1) + buttons.length) % buttons.length;
        buttons.forEach((button, i) => button.setAttribute('aria-selected', String(i === index)));
        $('prompt').setAttribute('aria-activedescendant', buttons[index].id);
        buttons[index].scrollIntoView({ block: 'nearest' });
        return;
      }
    }
  }
  const action = composerKeyAction(event, !$('commands').hidden);
  if (action === 'dismiss') {
    event.preventDefault();
    event.stopPropagation();
    closeCommandMenu();
    return;
  }
  if (['next', 'previous', 'select'].includes(action)) {
    const buttons = [...$('commands').querySelectorAll('button')];
    if (buttons.length) {
      event.preventDefault();
      let index = buttons.findIndex((b) => b.getAttribute('aria-selected') === 'true');
      if (action === 'select') {
        buttons[Math.max(0, index)].click();
        return;
      }
      index = (index + (action === 'next' ? 1 : -1) + buttons.length) % buttons.length;
      buttons.forEach((b, i) => b.setAttribute('aria-selected', String(i === index)));
      $('prompt').setAttribute('aria-activedescendant', buttons[index].id);
      buttons[index].scrollIntoView({ block: 'nearest' });
      return;
    }
  }
  if (action === 'send') {
    event.preventDefault();
    sendPrompt().catch(showError);
  }
});

$('commands').addEventListener('keydown', (event) => {
  if (event.isComposing || event.keyCode === 229) return;
  if (event.key === 'Escape') {
    event.preventDefault();
    event.stopPropagation();
    closeCommandMenu();
    $('prompt').focus();
  }
  if (['ArrowDown', 'ArrowUp'].includes(event.key)) {
    const buttons = [...$('commands').querySelectorAll('button')];
    const index = buttons.indexOf(document.activeElement);
    event.preventDefault();
    buttons[(index + (event.key === 'ArrowDown' ? 1 : -1) + buttons.length) % buttons.length]?.focus();
  }
});

for (const id of ['model-select', 'effort-select', 'context-select', 'rust-mode-select'])
  $(id).addEventListener('change', guard(setConfig));
for (const id of ['search', 'path-filter', 'branch-filter', 'search-body', 'show-archived'])
  $(id).addEventListener(id === 'search' ? 'input' : 'change', scheduleHistory);
$('refresh-sessions').addEventListener(
  'click',
  guard(() => {
    const credential = token,
      stream = rustActiveStream;
    return refreshRustLists(credential, () => online && token === credential && rustActiveStream === stream);
  })
);
$('usage-toggle').addEventListener('click', toggleUsagePopover);
$('usage-close').addEventListener('click', () => closeUsagePopover(true));

$('diff-toggle').addEventListener('click', () => {
  try {
    localStorage.setItem('copilot-local-diff-open', String(inspector !== 'diff'));
  } catch {}
  if (inspector === 'diff') closeInspector();
  else showInspector('diff');
});
$('inspector-close').addEventListener('click', () => closeInspector());
for (const id of ['refresh-diff', 'diff-scope', 'diff-base'])
  $(id).addEventListener(id === 'refresh-diff' ? 'click' : 'change', guard(loadDiff));
$('diff-base').addEventListener('input', () => {
  if ($('diff-scope').value === 'branch') invalidateDiff();
});
$('copy-diff').addEventListener(
  'click',
  guard(() => copy(currentDiff))
);

$('manage-form').addEventListener(
  'submit',
  guard(async (event) => {
    event.preventDefault();
    return saveRustSessionLabels(false);
  })
);
$('archive-session').addEventListener(
  'click',
  guard(async () => {
    return saveRustSessionLabels(true);
  })
);
$('delete-session').addEventListener(
  'click',
  guard(async () => {
    return deleteRustAgentSession();
  })
);
$('all-logs').addEventListener('click', () => exportDialog(true));
$('export-current').addEventListener('click', () => exportDialog(false));
$('export-scope').addEventListener('change', updateExport);
$('export-form').addEventListener('submit', (event) => {
  event.preventDefault();
  downloadExport().catch((error) => {
    if (error.name !== 'AbortError') showError(error);
  });
});
if (rustReplayButton) rustReplayButton.addEventListener('click', guard(downloadAgentReplay));
if (rustReplayStore) rustReplayStore.addEventListener('click', guard(storeAgentReplay));
$('manage-saved-replays').addEventListener('click', guard(openManagedReplayLibrary));
if (rustReplayCompare) rustReplayCompare.addEventListener('click', guard(compareAgentReplay));
if (rustReplayRecover) rustReplayRecover.addEventListener('click', guard(recoverAgentReplay));
if (rustReplayView) rustReplayView.addEventListener('click', guard(viewAgentReplay));
$('dismiss-error').addEventListener('click', () => errorDialog.close());
errorDialog.addEventListener('close', () => {
  if (!errorDialog.open) displayedError = null;
});
$('reopen-workspace').addEventListener('click', () => {
  const workspace = savedSessionRecoveryWorkspace();
  if (!workspace) {
    $('reopen-workspace').hidden = true;
    return;
  }
  errorDialog.close();
  newChat(workspace);
});
const diagnosticsDialog = $('diagnostics-dialog');
const saveDiagnosticsButton = $('save-diagnostics');
let diagnosticsRequest = null;
$('open-diagnostics').addEventListener('click', () => showModal(diagnosticsDialog, document.activeElement));
diagnosticsDialog.addEventListener('close', () => {
  if (!diagnosticsDialog.open) diagnosticsRequest?.abort();
});
saveDiagnosticsButton.addEventListener(
  'click',
  guard(async () => {
    const controller = new AbortController();
    const credential = token;
    diagnosticsRequest?.abort();
    diagnosticsRequest = controller;
    saveDiagnosticsButton.disabled = true;
    try {
      const response = await requestApi('/api/diagnostics/export', {
        headers: { 'X-Copilot-Local-Token': credential },
        signal: controller.signal,
        cache: 'no-store'
      });
      if (!response.ok) {
        throw apiResponseError(response, { error: '診断ログを取得できません。アプリとの接続を確認してください。' });
      }
      const blob = await response.blob();
      if (controller.signal.aborted || !diagnosticsDialog.open) return;
      if (credential !== token) throw new Error('接続が変わりました。診断ログの書き出しをやり直してください。');
      const url = URL.createObjectURL(blob);
      const link = el('a');
      link.download = 'acp-local-ide-diagnostics.jsonl';
      link.href = url;
      link.click();
      setTimeout(() => URL.revokeObjectURL(url), 1000);
      diagnosticsDialog.close();
    } catch (error) {
      if (!controller.signal.aborted) throw error;
    } finally {
      if (diagnosticsRequest === controller) {
        diagnosticsRequest = null;
        saveDiagnosticsButton.disabled = false;
      }
    }
  })
);
$('notification-bell').addEventListener('click', () => toggleFloating('notifications'));
$('notification-permission').addEventListener(
  'click',
  guard(async () => {
    if (!notificationSupported()) {
      toast(T.notificationUnsupported);
      return;
    }
    if ((await Notification.requestPermission()) !== 'granted') toast(T.notificationDenied);
    renderNotificationSettings();
  })
);
for (const key of ['enabled', 'complete', 'approval', 'error', 'sound']) {
  $(`notification-${key}`).addEventListener(
    'click',
    guard(async () => {
      if (key !== 'enabled') return setRustNotificationPreference(key);
      if (!online || !rustNotificationsReady || rustDesktopBusy) return;
      const enabled = !(rustDesktopEnabled && notificationSettings.enabled);
      const view = rustNotificationView,
        credential = token,
        stream = rustActiveStream;
      if (!confirm(`デスクトップ通知をアプリ全体で${enabled ? '有効' : '無効'}にしますか？`)) return;
      if (
        !online ||
        !rustNotificationsReady ||
        view !== rustNotificationView ||
        token !== credential ||
        stream !== rustActiveStream
      ) {
        throw new Error('通知の設定が変わったため、操作を中止しました。');
      }
      rustDesktopBusy = true;
      renderNotificationSettings();
      try {
        let result;
        try {
          result = await api('/api/notifications/desktop', { enabled });
        } catch {
          throw new Error('通知設定の変更結果を確認できません。最新の設定を確認してください。');
        }
        if (result?.enabled !== enabled)
          throw new Error('通知設定の変更結果を確認できません。最新の設定を確認してください。');
        if (stream !== rustActiveStream || token !== credential) return;
        notificationSettings.enabled = enabled;
        saveNotificationSettings();
      } finally {
        rustDesktopBusy = false;
        renderNotificationSettings();
      }
    })
  );
}

$('sidebar-toggle').addEventListener('click', () => toggleFloating('history'));
$('sidebar-close').addEventListener('click', closeSidebar);
$('jump-bottom').addEventListener('click', () => {
  $('chat-scroll').scrollTop = $('chat-scroll').scrollHeight;
  $('jump-bottom').hidden = true;
});
$('chat-scroll').addEventListener('scroll', () => {
  const n = $('chat-scroll');
  $('jump-bottom').hidden = n.scrollHeight - n.scrollTop - n.clientHeight < 100;
});
let transcriptSelected = false;
document.addEventListener('selectionchange', () => {
  const selection = window.getSelection();
  const selecting = !!selection && !selection.isCollapsed && $('messages').contains(selection.anchorNode);
  // Flush a deferred stream update only after transcript selection ends, not on input focus.
  if (transcriptSelected && !selecting) scheduleMessages();
  transcriptSelected = selecting;
});
document.addEventListener('keydown', (event) => {
  if (event.defaultPrevented || event.isComposing || event.keyCode === 229) return;
  if (event.key === 'Escape' && !document.querySelector('dialog[open]')) {
    if (floating) {
      event.preventDefault();
      closeFloating();
    } else if (modalPanel()) closeInspector();
  }
  if (event.key === 'Tab' && modalPanel() && !document.querySelector('dialog[open]')) {
    const panel = modalPanel();
    const nodes = [...panel.querySelectorAll('button, input, select, textarea, summary, [tabindex]')].filter(
      (n) => !n.disabled && n.tabIndex >= 0 && n.getClientRects().length
    );
    if (
      nodes.length &&
      (!panel.contains(document.activeElement) ||
        (!event.shiftKey && document.activeElement === nodes.at(-1)) ||
        (event.shiftKey && document.activeElement === nodes[0]))
    ) {
      event.preventDefault();
      (event.shiftKey ? nodes.at(-1) : nodes[0]).focus({ preventScroll: true });
    }
  }
  if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'k') {
    if (document.querySelector('dialog[open]') && floating !== 'palette') return;
    event.preventDefault();
    toggleFloating('palette');
  }
  if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'n' && !document.querySelector('dialog[open]')) {
    event.preventDefault();
    newChat();
  }
});

$('search').addEventListener('keydown', (event) => {
  if (event.isComposing || event.keyCode === 229 || !['ArrowDown', 'ArrowUp'].includes(event.key)) return;
  const rows = [...$('history').querySelectorAll('.session-row')].filter(
    (n) => !n.disabled && n.getClientRects().length
  );
  if (!rows.length) return;
  event.preventDefault();
  (event.key === 'ArrowDown' ? rows[0] : rows.at(-1)).focus();
});
$('history').addEventListener('keydown', (event) => {
  if (
    event.isComposing ||
    event.keyCode === 229 ||
    !event.target.matches('.session-row') ||
    !['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(event.key)
  )
    return;
  const rows = [...$('history').querySelectorAll('.session-row')].filter(
    (n) => !n.disabled && n.getClientRects().length
  );
  const index = rows.indexOf(event.target);
  if (index < 0) return;
  event.preventDefault();
  const next =
    event.key === 'Home'
      ? 0
      : event.key === 'End'
        ? rows.length - 1
        : (index + (event.key === 'ArrowDown' ? 1 : -1) + rows.length) % rows.length;
  rows[next].focus();
});
$('history-new').addEventListener('click', newChat);
$('rail-export').addEventListener('click', () => exportDialog(true));
$('rail-workspace').addEventListener('click', () => openDialog('workspace-dialog'));
$('palette-toggle').addEventListener('click', () => toggleFloating('palette'));
$('notification-close').addEventListener('click', () => closeFloating());
$('notification-settings-toggle').addEventListener('click', () => {
  $('notification-preferences').hidden = !$('notification-preferences').hidden;
  $('notification-settings-toggle').setAttribute('aria-expanded', String(!$('notification-preferences').hidden));
});
$('notification-read-all').addEventListener(
  'click',
  guard(() => {
    if (!rustNotificationsReady) return;
    const ids = (S.notifications ?? []).filter((n) => !n.read).map((n) => n.id);
    return api('/api/notifications/read', { ids: ids.slice(0, 100) });
  })
);
if (rustNotificationMore)
  rustNotificationMore.addEventListener(
    'click',
    guard(() => {
      const stream = rustActiveStream,
        credential = token;
      return refreshRustNotifications(
        credential,
        () => online && rustActiveStream === stream && token === credential,
        rustNotificationsReady
      );
    })
  );
for (const button of $('history-status').querySelectorAll('button'))
  button.addEventListener('click', () => filterHistory(button.dataset.status));
for (const button of $('notification-filters').querySelectorAll('button'))
  button.addEventListener('click', () => {
    notificationFilter = button.dataset.filter;
    for (const b of $('notification-filters').querySelectorAll('button'))
      b.setAttribute('aria-pressed', String(b === button));
    renderNotifications();
  });
$('palette-search').addEventListener('input', () => {
  renderPalette(false);
});
$('palette-search').addEventListener(
  'keydown',
  guard(async (event) => {
    if (event.isComposing || event.keyCode === 229) return;
    if (['ArrowDown', 'ArrowUp'].includes(event.key) && paletteItems.length) {
      event.preventDefault();
      paletteCursor =
        paletteCursor < 0
          ? event.key === 'ArrowDown'
            ? 0
            : paletteItems.length - 1
          : (paletteCursor + (event.key === 'ArrowDown' ? 1 : -1) + paletteItems.length) % paletteItems.length;
      updatePaletteCursor();
    } else if (event.key === 'Enter') {
      event.preventDefault();
      await runPalette(paletteCursor);
    }
  })
);
for (const button of $('palette-filters').querySelectorAll('button'))
  button.addEventListener(
    'click',
    guard(async () => {
      paletteCategory = button.dataset.category;
      const generation = ++paletteGeneration,
        category = paletteCategory;
      renderPalette(false);
      if (category === 'files' && !diffFiles.length && S.active && !previewSession) await loadDiff();
      if (floating !== 'palette' || generation !== paletteGeneration || category !== paletteCategory) return;
      renderPalette(false);
      $('palette-search').focus({ preventScroll: true });
    })
  );
$('palette').addEventListener('cancel', (event) => {
  event.preventDefault();
  closeFloating();
});
$('palette').addEventListener('close', () => {
  if (!$('palette').open && floating === 'palette') closeFloating();
});
$('palette').addEventListener('click', (event) => {
  const r = $('palette').getBoundingClientRect();
  if (
    event.target === $('palette') &&
    (event.clientX < r.left || event.clientX > r.right || event.clientY < r.top || event.clientY > r.bottom)
  )
    closeFloating();
});
document.addEventListener('pointerdown', (event) => {
  if (!floating || floating === 'palette') return;
  if ($(floatingIds[floating]).contains(event.target)) return;
  if (Object.values(floatingTriggers).some((id) => $(id).contains(event.target))) return;
  // Preserve the outside click's intended focus; an empty-area click restores the opener.
  closeFloating(!event.target.closest('button, input, select, textarea, a, summary'));
});

const login = mountLogin({
  document,
  onLogin: async (next) => {
    token = next;
    await init();
  },
  onLogout: async () => {
    try {
      await api('/api/auth/logout', {}, { signal: AbortSignal.timeout(10000) });
    } catch (error) {
      if (error.status !== 401) throw error;
    }
    token = '';
    location.reload();
  },
  onError: showError
});

async function init() {
  const generation = ++initializationGeneration,
    credential = token;
  online = false;
  updateConfigControls();
  renderHeader();
  renderPermissions();
  try {
    if (readPendingSubmission(sessionStorage))
      showError(
        new Error(
          '前の送信結果は未確認です。会話と作業先を確認してください。同じ会話・内容・画像で再送すると同じ操作 ID で確認します。内容を変えて送信する場合は確認が必要です。'
        )
      );
  } catch {
    showError(new Error('未確認の送信を保存できません。ブラウザのストレージを確認してください。'));
  }
  if (!/^[a-f0-9]{64}$/.test(token)) {
    login.show();
    return;
  }
  try {
    const initial = await api('/api/state');
    if (generation !== initializationGeneration || token !== credential) return;
    await refreshRustLists(credential, () => generation === initializationGeneration && token === credential, initial);
    if (generation !== initializationGeneration || token !== credential) return;
    await rustConnection.start(credential);
    if (token === credential) rustConnection.scheduleRenewal();
  } catch (error) {
    if (generation !== initializationGeneration || token !== credential) return;
    if (error.status === 401 || error.status === 403) {
      token = '';
      login.show();
    } else showError(error);
  }
}
renderNotificationSettings();
syncPanels();
window.addEventListener('pageshow', (event) => {
  if (event.persisted) location.reload();
});
login.show();
